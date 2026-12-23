//! Read a revision-consistent tracker snapshot. Only the local producer can inspect a checkout.
use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use daruma_domain::audit_finding::CritiquePolicy;
use daruma_domain::{ActorRef, FindingEntity, FindingSeverity, FindingSource, NewFinding};
use hmac::{Hmac, Mac};

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "mode", deny_unknown_fields)]
enum Code {
    #[default]
    Unknown,
    NotApplicable,
    Observed {
        commit: String,
        tracked_dotenv: bool,
        npm_without_lock: bool,
        #[serde(default)]
        repeated_source_blob: bool,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    client_command_id: Option<uuid::Uuid>,
    #[serde(default)]
    code: Code,
    plan_revision: Option<String>,
    #[serde(default)]
    preflight: bool,
}

pub(super) async fn run(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<Input>,
) -> Result<Json<Value>, ApiError> {
    for cap in [
        Capability::PlanRead,
        Capability::TaskRead,
        Capability::ProjectRead,
        Capability::ProjectWrite,
    ] {
        auth.require(cap).map_err(ApiError::from_missing_cap)?;
    }
    let id = parse_plan_ref(&id)?;
    let mut endpoint = std::env::var("MEISEI_CRITIQUE_URL")
        .ok()
        .zip(std::env::var("MEISEI_CRITIQUE_PLATFORM_SECRET").ok())
        .filter(|(url, secret)| !url.trim().is_empty() && !secret.trim().is_empty());
    if endpoint
        .as_ref()
        .is_some_and(|(url, _)| !critique_url_allowed(url))
    {
        tracing::warn!("MEISEI_CRITIQUE_URL must be https or loopback http; evaluating locally");
        endpoint = None;
    }
    let mut evaluated = None;
    // Never hold a SQLite writer across HTTP. Recheck scope, policy, revision and receipt on return.
    let (mut tx, plan, policy, revision, code_revision, coverage) = loop {
        let mut tx = state
            .projects
            .pool()
            .begin_with(if input.preflight || endpoint.is_some() {
                "BEGIN"
            } else {
                "BEGIN IMMEDIATE"
            })
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        let plan = daruma_storage::PlanRepo::get_on(&mut *tx, id)
            .await?
            .ok_or_else(|| CoreError::not_found("plan"))?;
        require_project_scope(&auth, Some(plan.project_id))?;
        let raw: Option<String> = sqlx::query_scalar(
            "SELECT value FROM project_settings WHERE project_id=? AND key='audit'",
        )
        .bind(plan.project_id.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
        let audit: Option<Value> = raw
            .map(|v| serde_json::from_str(&v))
            .transpose()
            .map_err(|e| CoreError::storage(e.to_string()))?;
        if audit.as_ref().is_some_and(|v| !v.is_object()) {
            return Err(CoreError::validation("invalid audit policy").into());
        }
        let policy = audit
            .as_ref()
            .and_then(|v| v.get("critique"))
            .cloned()
            .map(CritiquePolicy::parse)
            .transpose()
            .map_err(CoreError::validation)?
            .unwrap_or_default();
        let code_allowed = !policy.no_code
            && policy.lenses.as_ref().map_or(true, |lenses| {
                lenses
                    .iter()
                    .any(|s| matches!(s.as_str(), "env" | "security" | "reuse"))
            });
        if !code_allowed && matches!(input.code, Code::Observed { .. }) {
            return Err(CoreError::forbidden("code observations disabled for this project").into());
        }
        let revision = daruma_storage::finding_dispute::plan_revision(&mut tx, id).await?;
        if input.plan_revision.as_ref().is_some_and(|r| r != &revision) {
            return Err(CoreError::conflict("stale plan revision").into());
        }
        if input.preflight {
            return Ok(Json(
                json!({"code_allowed":code_allowed,"plan_revision":revision}),
            ));
        }
        if let Some(key) = input.client_command_id {
            let prior: Option<(String, String)> = sqlx::query_as(
                "SELECT plan_id, report FROM critique_receipts
                 WHERE project_id=? AND client_command_id=? AND expires_at > unixepoch()",
            )
            .bind(plan.project_id.to_string())
            .bind(key.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
            if let Some((plan_id, report)) = prior {
                if plan_id != id.to_string() {
                    return Err(CoreError::conflict("client_command_id_payload_mismatch").into());
                }
                return Ok(Json(
                    serde_json::from_str(&report).map_err(|e| CoreError::storage(e.to_string()))?,
                ));
            }
        }
        let (code_revision, coverage) = match &input.code {
            Code::Observed { commit, .. } => {
                if input.plan_revision.is_none()
                    || !matches!(commit.len(), 40 | 64)
                    || !commit.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(CoreError::validation(
                        "observations require plan revision and full commit hash",
                    )
                    .into());
                }
                (Some(commit.to_ascii_lowercase()), "self_reported")
            }
            Code::NotApplicable => (None, "not_applicable"),
            Code::Unknown if policy.no_code => (None, "not_applicable"),
            Code::Unknown => (None, "unknown"),
        };
        let Some((url, secret)) = endpoint.take() else {
            break (tx, plan, policy, revision, code_revision, coverage);
        };
        let snapshot = plan_snapshot_json(&mut tx, &plan, &revision, &policy, &input.code).await;
        tx.rollback()
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        let workspace = auth.tenant_id.as_deref().unwrap_or("self-hosted");
        let result = match snapshot {
            Ok(snapshot) => remote_evaluate(&url, &secret, workspace, &snapshot, coverage)
                .await
                .map(|items| (snapshot, items)),
            Err(e) => Err(e),
        };
        match result {
            Ok(result) => evaluated = Some(result),
            Err(reason) => tracing::warn!(reason, "critique unavailable, evaluating locally"),
        }
    };

    let mut remote = None;
    if let Some((sent, items)) = evaluated {
        // The revision alone does not cover policy or cancelled prerequisites outside the plan.
        if plan_snapshot_json(&mut tx, &plan, &revision, &policy, &input.code)
            .await
            .as_ref()
            == Ok(&sent)
        {
            remote = Some(items);
        } else {
            tracing::warn!("critique snapshot changed, evaluating locally");
        }
    }
    // v1 omits subplans and task acceptance, and caps its report before receipt deduplication.
    let check_local = remote.as_ref().map_or(true, |items| {
        items.len() == 3
            || items
                .iter()
                .any(|f| matches!(f.key.as_str(), "empty_plan" | "criteria"))
    });
    let local = if check_local {
        local_signals(&mut tx, &plan, &input.code).await?
    } else {
        vec![]
    };
    let signals = if let Some(items) = &remote {
        let mut signals: Vec<_> = items
            .iter()
            .filter(|f| {
                !matches!(f.key.as_str(), "empty_plan" | "criteria")
                    || local.iter().any(|(_, key, _)| *key == f.key)
            })
            .map(|f| (f.lens.as_str(), f.key.as_str(), f.title.as_str()))
            .collect();
        if items.len() == 3 {
            signals.extend(
                local
                    .into_iter()
                    .filter(|(_, key, _)| !items.iter().any(|f| f.key == *key)),
            );
        }
        signals
    } else {
        local
    };
    let actor = ActorRef::from_actor(&auth.actor());
    let mut visible = Vec::new();
    for (lens, key, title) in signals {
        if policy
            .lenses
            .as_ref()
            .is_some_and(|allowed| !allowed.iter().any(|s| s == lens))
        {
            continue;
        }
        let mut check_key = format!("critique.{key}");
        if matches!(key, "tracked_dotenv" | "node_lock" | "source_copy") {
            if let Some(commit) = &code_revision {
                check_key = format!("{check_key}.{commit}");
            }
        }
        let finding = NewFinding {
            project_id: Some(plan.project_id),
            entity: FindingEntity {
                plan_id: Some(id),
                ..Default::default()
            },
            category: "critique".into(),
            severity: FindingSeverity::Info,
            source: FindingSource::Script,
            check_key,
            title: title.into(),
            detail: title.into(),
            remediation: String::new(),
        };
        let (finding_id, created) = daruma_storage::AuditFindingRepo::raise_critique_on(
            &mut tx,
            &finding,
            &revision,
            lens,
            &actor,
            auth.principal_id.unwrap_or(auth.agent_id),
        )
        .await?;
        if created && visible.len() < 3 {
            visible.push(json!({"id":finding_id,"lens":lens,"title":title}));
        }
    }
    let report = json!({"findings":visible, "plan_revision":revision, "code":coverage,"test_execution":"unknown"});
    if let Some(key) = input.client_command_id {
        sqlx::query("DELETE FROM critique_receipts WHERE expires_at <= unixepoch()")
            .execute(&mut *tx)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        sqlx::query("INSERT INTO critique_receipts(project_id,client_command_id,plan_id,report,expires_at) VALUES(?,?,?,?,unixepoch()+604800)")
            .bind(plan.project_id.to_string()).bind(key.to_string()).bind(id.to_string()).bind(report.to_string())
            .execute(&mut *tx).await.map_err(|e| CoreError::storage(e.to_string()))?;
    }
    tx.commit()
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
    Ok(Json(report))
}

async fn local_signals(
    tx: &mut sqlx::SqliteConnection,
    plan: &Plan,
    code: &Code,
) -> Result<Vec<(&'static str, &'static str, &'static str)>, ApiError> {
    let id = plan.id;
    // Restrict even malformed legacy memberships to this project. Never return task prose.
    let sql = format!(
        "SELECT COUNT(*) = 0 AND NOT EXISTS (
                    SELECT 1 FROM plans sub WHERE sub.parent_plan_id=? AND sub.project_id=?
                ),
                COUNT(DISTINCT lower(trim(t.title))) FILTER (WHERE t.status!='cancelled')
                    < COUNT(*) FILTER (WHERE t.status!='cancelled'),
                COALESCE(MAX(t.status NOT IN ('done','cancelled') AND EXISTS (
                    SELECT 1 FROM json_each(pt.depends_on_json) dep
                    JOIN tasks parent ON parent.id=dep.value OR parent.id='tsk_'||dep.value
                    WHERE parent.project_id=t.project_id AND parent.status='cancelled'
                )), 0),
                COALESCE(MAX(t.status IN ('todo','in_progress') AND ({})), 0)
         FROM plan_tasks pt JOIN tasks t ON t.id=pt.task_id
         WHERE pt.plan_id=? AND t.project_id=?",
        daruma_storage::audit_finding_repo::TASK_WITHOUT_ACCEPTANCE
    );
    let (empty_plan, duplicate_titles, blocked, missing_criteria): (bool, bool, bool, bool) =
        sqlx::query_as(&sql)
            .bind(id.to_string())
            .bind(plan.project_id.to_string())
            .bind(id.to_string())
            .bind(plan.project_id.to_string())
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;

    let mut signals = Vec::new();
    let mut repeated_source = false;
    if let Code::Observed {
        tracked_dotenv,
        npm_without_lock,
        repeated_source_blob,
        ..
    } = code
    {
        repeated_source = *repeated_source_blob;
        if *tracked_dotenv {
            signals.push(("security", "tracked_dotenv", "Local observer reports a tracked .env entry. Check whether it is intended for publication."));
        }
        if *npm_without_lock {
            signals.push(("env", "node_lock", "Local observer found a root package.json without a recognised root lockfile. Check the install environment."));
        }
    }
    if blocked {
        signals.push((
            "resilience",
            "blocked_task",
            "An unfinished task depends on a cancelled task. Check the fallback.",
        ));
    }
    if (empty_plan || missing_criteria) && plan.success_criteria.iter().all(|s| s.trim().is_empty())
    {
        signals.push((
            "verification",
            "criteria",
            "The plan has no structured success criteria. Check how completion will be verified.",
        ));
    }
    if repeated_source {
        signals.push(("reuse","source_copy","Local observer reports identical source files directly under src/. Compare their callers and ownership before sharing an implementation."));
    }
    if duplicate_titles {
        signals.push((
            "reuse",
            "repeated_title",
            "Plan tasks share a title. Check whether they cover different work.",
        ));
    }
    if empty_plan {
        signals.push((
            "decomposition",
            "empty_plan",
            "The plan has no tasks or subplans. Check whether it needs work items.",
        ));
    }
    Ok(signals)
}

const CONTRACT: &str = "critique.v1";

/// Snapshot prose must not leave the machine over plain http unless to loopback.
fn critique_url_allowed(url: &str) -> bool {
    reqwest::Url::parse(url.trim()).is_ok_and(|url| match url.scheme() {
        "https" => true,
        "http" => matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")),
        _ => false,
    })
}

/// Lens and title are fixed per key; never trust prose from a remote service.
fn canonical_signal(key: &str) -> Option<(&'static str, &'static str)> {
    Some(match key {
        "tracked_dotenv" => ("security", "Local observer reports a tracked .env entry. Check whether it is intended for publication."),
        "node_lock" => ("env", "Local observer found a root package.json without a recognised root lockfile. Check the install environment."),
        "blocked_task" => ("resilience", "An unfinished task depends on a cancelled task. Check the fallback."),
        "criteria" => ("verification", "The plan has no structured success criteria. Check how completion will be verified."),
        "source_copy" => ("reuse", "Local observer reports identical source files directly under src/. Compare their callers and ownership before sharing an implementation."),
        "repeated_title" => ("reuse", "Plan tasks share a title. Check whether they cover different work."),
        "empty_plan" => ("decomposition", "The plan has no tasks or subplans. Check whether it needs work items."),
        _ => return None,
    })
}

async fn plan_snapshot_json(
    conn: &mut sqlx::SqliteConnection,
    plan: &Plan,
    revision: &str,
    policy: &CritiquePolicy,
    code: &Code,
) -> Result<Value, &'static str> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT t.title, t.status, pt.depends_on_json FROM plan_tasks pt
         JOIN tasks t ON t.id=pt.task_id WHERE pt.plan_id=? AND t.project_id=?
         ORDER BY pt.position, pt.task_id LIMIT 501",
    )
    .bind(plan.id.to_string())
    .bind(plan.project_id.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(|_| "invalid task rows")?;
    if rows.len() > 500 {
        return Err("task limit");
    }
    let mut tasks = Vec::with_capacity(rows.len());
    for (title, status, depends_on) in rows {
        let depends_on: Vec<String> =
            serde_json::from_str(&depends_on).map_err(|_| "invalid dependencies")?;
        if title.trim().is_empty()
            || status.trim().is_empty()
            || depends_on.iter().any(|id| id.trim().is_empty())
        {
            return Err("invalid task fields");
        }
        tasks.push(json!({"title":title,"status":status,"depends_on":depends_on}));
    }
    let cancelled: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM tasks WHERE project_id=? AND status='cancelled' ORDER BY id",
    )
    .bind(plan.project_id.to_string())
    .fetch_all(conn)
    .await
    .map_err(|_| "cancelled tasks unavailable")?;
    Ok(json!({
        "contract_version":CONTRACT,"plan_id":plan.id.to_string(),
        "project_id":plan.project_id.to_string(),"plan_revision":revision,
        "success_criteria":plan.success_criteria,"tasks":tasks,"cancelled_task_ids":cancelled,
        "policy":{"no_code":policy.no_code,"lenses":policy.lenses},"code":code
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Signal {
    lens: String,
    key: String,
    title: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    contract_version: String,
    plan_revision: String,
    coverage: String,
    test_execution: String,
    findings: Vec<Signal>,
}

async fn remote_evaluate(
    url: &str,
    secret: &str,
    workspace: &str,
    snapshot: &Value,
    coverage: &str,
) -> Result<Vec<Signal>, &'static str> {
    // Same wire format as layer_kit::auth, without a cross-repository dependency.
    let claims = URL_SAFE_NO_PAD.encode(
        json!({
            "workspace":workspace, "project":snapshot["project_id"], "tool":"critique",
            "exp":chrono::Utc::now().timestamp()+60
        })
        .to_string(),
    );
    let mut mac =
        Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| "signing failed")?;
    mac.update(claims.as_bytes());
    let token = format!(
        "{claims}.{}",
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|_| "client unavailable")?;
    let mut response = client
        .post(format!("{}/v1/mcp", url.trim_end_matches('/')))
        .bearer_auth(token)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"critique_evaluate","arguments":{"snapshot":snapshot}}}))
        .send()
        .await
        .map_err(|_| "request failed")?;
    if response.status() != reqwest::StatusCode::OK {
        return Err("HTTP error");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "response interrupted")? {
        if body.len() + chunk.len() > 64 * 1024 {
            return Err("oversized response");
        }
        body.extend_from_slice(&chunk);
    }
    let mut rpc: Value = serde_json::from_slice(&body).map_err(|_| "invalid JSON")?;
    if rpc["jsonrpc"] != "2.0"
        || rpc["id"] != 1
        || rpc.get("error").is_some()
        || rpc["result"]["isError"] != false
    {
        return Err("invalid MCP result");
    }
    let report: Report = serde_json::from_value(rpc["result"]["structuredContent"].take())
        .map_err(|_| "invalid report")?;
    if report.contract_version != CONTRACT
        || report.plan_revision != snapshot["plan_revision"]
        || report.test_execution != "unknown"
        || report.coverage != coverage
        || report.findings.len() > 3
    {
        return Err("report mismatch");
    }
    let code = &snapshot["code"];
    let mut seen = std::collections::HashSet::new();
    let mut findings = Vec::with_capacity(report.findings.len());
    for f in &report.findings {
        let Some((lens, title)) = canonical_signal(&f.key) else {
            return Err("invalid finding");
        };
        let valid = match (lens, f.key.as_str()) {
            ("security", "tracked_dotenv") => code["tracked_dotenv"] == true,
            ("env", "node_lock") => code["npm_without_lock"] == true,
            ("reuse", "source_copy") => code["repeated_source_blob"] == true,
            ("resilience", "blocked_task")
            | ("verification", "criteria")
            | ("reuse", "repeated_title")
            | ("decomposition", "empty_plan") => true,
            _ => false,
        };
        if !valid
            || f.lens != lens
            || !seen.insert(&f.key)
            || snapshot["policy"]["lenses"]
                .as_array()
                .is_some_and(|l| !l.iter().any(|l| l == lens))
        {
            return Err("invalid finding");
        }
        findings.push(Signal {
            lens: lens.to_string(),
            key: f.key.clone(),
            title: title.to_string(),
        });
    }
    Ok(findings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Connection;

    #[tokio::test]
    async fn snapshot_scopes_members_and_rejects_malformed_dependencies() {
        let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
            .await
            .unwrap();
        let plan = NewPlan::new(
            "private",
            ProjectId::new(),
            Actor::user_with_id(AgentId::new()),
        )
        .into_plan(PlanId::new(), chrono::Utc::now());
        sqlx::raw_sql(
            "CREATE TABLE tasks(id,title,status,project_id,description);
            CREATE TABLE plan_tasks(task_id,plan_id,position,depends_on_json);
            INSERT INTO tasks VALUES ('one','Review','todo',NULL,'secret'),
                ('tsk_a','Hidden','cancelled',NULL,'other'),
                ('two','Foreign','cancelled','foreign','foreign');",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query("UPDATE tasks SET project_id=? WHERE project_id IS NULL")
            .bind(plan.project_id.to_string())
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query(r#"INSERT INTO plan_tasks VALUES ('one',?1,0,'["a"]'),('two',?1,1,'[]')"#)
            .bind(plan.id.to_string())
            .execute(&mut conn)
            .await
            .unwrap();
        let policy = CritiquePolicy::default();
        let snapshot = plan_snapshot_json(&mut conn, &plan, "r", &policy, &Code::Unknown)
            .await
            .unwrap();
        assert_eq!(
            snapshot,
            json!({
                "contract_version":"critique.v1","project_id":plan.project_id.to_string(),
                "plan_id":plan.id.to_string(),"plan_revision":"r","success_criteria":[],
                "tasks":[{"title":"Review","status":"todo","depends_on":["a"]}],
                "cancelled_task_ids":["tsk_a"],"policy":{"no_code":false,"lenses":null},
                "code":{"mode":"unknown"}
            })
        );
        sqlx::query("UPDATE plan_tasks SET depends_on_json='[42]'")
            .execute(&mut conn)
            .await
            .unwrap();
        assert!(
            plan_snapshot_json(&mut conn, &plan, "r", &policy, &Code::Unknown)
                .await
                .is_err()
        );
    }

    #[test]
    fn critique_url_and_canonical_titles_are_restricted() {
        for ok in [
            "http://127.0.0.1:8095",
            "http://localhost:8095/",
            "http://[::1]:8095",
            "https://critique.example",
        ] {
            assert!(critique_url_allowed(ok), "{ok}");
        }
        for bad in [
            "http://critique.example",
            "http://127.0.0.1.evil.example",
            "http://user@evil.example:8095",
            "ftp://127.0.0.1",
            "https://",
            "",
        ] {
            assert!(!critique_url_allowed(bad), "{bad}");
        }
        assert_eq!(canonical_signal("empty_plan").unwrap().0, "decomposition");
        assert_eq!(canonical_signal("criteria").unwrap().0, "verification");
        assert!(canonical_signal("other").is_none());
    }
}
