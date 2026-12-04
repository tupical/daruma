//! Read a revision-consistent tracker snapshot. Only the local producer can inspect a checkout.
use super::*;
use daruma_domain::{ActorRef, FindingEntity, FindingSeverity, FindingSource, NewFinding};

#[derive(Default, Deserialize)]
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
    let mut tx = state
        .projects
        .pool()
        .begin_with(if input.preflight {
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
    let raw: Option<String> =
        sqlx::query_scalar("SELECT value FROM project_settings WHERE project_id=? AND key='audit'")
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
        .map(daruma_domain::audit_finding::CritiquePolicy::parse)
        .transpose()
        .map_err(CoreError::validation)?
        .unwrap_or_default();
    let code_allowed = !policy.no_code
        && policy.lenses.as_ref().is_none_or(|lenses| {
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
            "SELECT plan_id, report FROM critique_receipts WHERE project_id=? AND client_command_id=? AND expires_at > unixepoch()",
        )
        .bind(plan.project_id.to_string()).bind(key.to_string()).fetch_optional(&mut *tx)
        .await.map_err(|e| CoreError::storage(e.to_string()))?;
        if let Some((plan_id, report)) = prior {
            if plan_id != id.to_string() {
                return Err(CoreError::conflict("client_command_id_payload_mismatch").into());
            }
            return Ok(Json(
                serde_json::from_str(&report).map_err(|e| CoreError::storage(e.to_string()))?,
            ));
        }
    }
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
    let mut code_revision = None;
    let mut repeated_source = false;
    let coverage = match input.code {
        Code::Observed {
            commit,
            tracked_dotenv,
            npm_without_lock,
            repeated_source_blob,
        } => {
            if input.plan_revision.is_none()
                || !matches!(commit.len(), 40 | 64)
                || !commit.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(CoreError::validation(
                    "observations require plan revision and full commit hash",
                )
                .into());
            }
            repeated_source = repeated_source_blob;
            code_revision = Some(commit.to_ascii_lowercase());
            if tracked_dotenv {
                signals.push(("security", "tracked_dotenv", "Local observer reports a tracked .env entry. Check whether it is intended for publication."));
            }
            if npm_without_lock {
                signals.push(("env", "node_lock", "Local observer found a root package.json without a recognised root lockfile. Check the install environment."));
            }
            "self_reported"
        }
        Code::NotApplicable => "not_applicable",
        Code::Unknown if policy.no_code => "not_applicable",
        Code::Unknown => "unknown",
    };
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
