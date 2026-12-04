//! Attestation credentials are private project settings, never event payloads.
use super::*;
use daruma_domain::{ActorRef, Evidence, EvidenceKind, RuleScope};
use daruma_shared::EvidenceId;
use daruma_storage::{EvidenceRepo, SqliteEventStore};
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{Sqlite, SqliteConnection, Transaction};
use subtle::ConstantTimeEq;

const CHALLENGE_TTL_SECS: i64 = 300;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    #[serde(default)]
    producers: Vec<Producer>,
    git_verify: Option<GitVerify>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Producer {
    id: String,
    kind: Kind,
    hmac_secret: String,
    #[serde(default)]
    revoked: bool,
    allowed_recipes: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    LocalRunner,
    ServerRunner,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct GitVerify {
    #[serde(default)]
    enabled: bool,
    provider: Provider,
    api_base: String,
    repo: String,
    token: Option<String>,
}
#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Provider {
    Github,
    Gitlab,
}

fn db(e: sqlx::Error) -> ApiError {
    CoreError::storage(e.to_string()).into()
}
fn denied() -> ApiError {
    CoreError::forbidden("attestation not authorized").into()
}
fn conflict() -> ApiError {
    CoreError::conflict("invalid or stale attestation").into()
}

async fn policy(
    conn: &mut SqliteConnection,
    project: ProjectId,
) -> Result<Option<Policy>, ApiError> {
    let raw: Option<String> = sqlx::query_scalar(
        "SELECT value FROM project_settings WHERE project_id=? AND key='attestation'",
    )
    .bind(project.to_string())
    .fetch_optional(conn)
    .await
    .map_err(db)?;
    serde_json::from_str(raw.as_deref().unwrap_or("null"))
        .map_err(|_| CoreError::storage("invalid stored attestation policy").into())
}

pub(super) async fn public_policy(state: &AppState, project: ProjectId) -> Result<Value, ApiError> {
    let mut conn = state.projects.pool().acquire().await.map_err(db)?;
    let Some(p) = policy(&mut conn, project).await? else {
        return Ok(Value::Null);
    };
    let mut public = json!(p);
    for producer in public["producers"].as_array_mut().unwrap() {
        producer.as_object_mut().unwrap().remove("hmac_secret");
    }
    if let Some(git) = public["git_verify"].as_object_mut() {
        git.remove("token");
    }
    Ok(public)
}
pub(super) async fn set_policy(
    state: &AppState,
    project: ProjectId,
    p: Option<Policy>,
) -> Result<(), ApiError> {
    let pool = state.projects.pool();
    state
        .projects
        .get(project)
        .await?
        .ok_or_else(|| CoreError::not_found("project"))?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
    if let Some(p) = p {
        let mut ids = std::collections::HashSet::new();
        let mut keys = std::collections::HashSet::new();
        for runner in &p.producers {
            if runner.id.trim().is_empty()
                || !ids.insert(&runner.id)
                || !keys.insert(&runner.hmac_secret)
                || runner.hmac_secret.len() < 32
                || runner.allowed_recipes.iter().any(|r| r.trim().is_empty())
            {
                return Err(CoreError::validation("invalid producer registration").into());
            }
        }
        if let Some(git) = &p.git_verify {
            git.url("validation")?;
        }
        sqlx::query("INSERT OR REPLACE INTO project_settings(project_id,key,value,updated_at) VALUES (?,'attestation',?,?)")
            .bind(project.to_string()).bind(json!(p).to_string()).bind(chrono::Utc::now().to_rfc3339()).execute(&mut *tx).await.map_err(db)?;
    } else {
        sqlx::query("DELETE FROM project_settings WHERE project_id=? AND key='attestation'")
            .bind(project.to_string())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    // A replacement key or promotion to server_runner cannot reclassify an old receipt.
    sqlx::query("DELETE FROM evidence_attestations WHERE json_extract(binding,'$.request.scope.project_id')=?")
        .bind(project.as_uuid().to_string()).execute(&mut *tx).await.map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(())
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    project_id: ProjectId,
    plan_id: PlanId,
    plan_revision: String,
    task_id: TaskId,
    session_or_run_id: uuid::Uuid,
    commit_oid: String,
}
impl Scope {
    fn authorize(&self, auth: &AuthContext) -> Result<(), ApiError> {
        auth.require(Capability::ProjectWrite)
            .map_err(ApiError::from_missing_cap)?;
        require_project_scope(auth, Some(self.project_id))?;
        if !matches!(self.commit_oid.len(), 40 | 64) || !is_hex(&self.commit_oid) {
            return Err(conflict());
        }
        Ok(())
    }
    async fn validate(
        &self,
        conn: &mut SqliteConnection,
        auth: &AuthContext,
    ) -> Result<(), ApiError> {
        let member: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM plan_tasks pt JOIN plans p ON p.id=pt.plan_id JOIN tasks t ON t.id=pt.task_id WHERE p.id=?1 AND t.id=?2 AND p.project_id=?3 AND t.project_id=?3)
            AND (EXISTS(SELECT 1 FROM runs WHERE id=?4 AND plan_id=?1 AND agent_id IN (?5,?7))
            OR EXISTS(SELECT 1 FROM agent_sessions WHERE id=?6 AND agent_id IN (?5,?7)))")
            .bind(self.plan_id.to_string()).bind(self.task_id.to_string()).bind(self.project_id.to_string())
            .bind(RunId::from_uuid(self.session_or_run_id).to_string()).bind(auth.agent_id.to_string()).bind(AgentSessionId::from_uuid(self.session_or_run_id).to_string()).bind(auth.principal_id.unwrap_or(auth.agent_id).to_string()).fetch_one(&mut *conn).await.map_err(db)?;
        if !member {
            return Err(denied());
        }
        if daruma_storage::finding_dispute::plan_revision(conn, self.plan_id).await?
            != self.plan_revision
        {
            return Err(conflict());
        }
        Ok(())
    }
}
fn is_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct RequestBinding {
    scope: Scope,
    producer_id: String,
    recipe_id: String,
}
#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Challenge {
    challenge_id: uuid::Uuid,
    request: RequestBinding,
    actor_id: AgentId,
    #[serde(skip_serializing_if = "Option::is_none")]
    principal_id: Option<AgentId>,
    expires_at: i64,
}
impl RequestBinding {
    fn producer<'a>(&self, p: &'a Policy) -> Result<&'a Producer, ApiError> {
        p.producers
            .iter()
            .find(|r| {
                !r.revoked
                    && r.id == self.producer_id
                    && r.allowed_recipes.contains(&self.recipe_id)
            })
            .ok_or_else(denied)
    }
}
pub(super) async fn challenge(
    axum::Extension(auth): axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(request): Json<RequestBinding>,
) -> Result<Json<Value>, ApiError> {
    request.scope.authorize(&auth)?;
    let mut tx = state
        .projects
        .pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(db)?;
    request.scope.validate(&mut tx, &auth).await?;
    request.producer(
        &policy(&mut tx, request.scope.project_id)
            .await?
            .unwrap_or_default(),
    )?;
    let now = chrono::Utc::now().timestamp();
    sqlx::query("DELETE FROM evidence_attestations WHERE expires_at <= ?")
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let c = Challenge {
        challenge_id: uuid::Uuid::new_v4(),
        request,
        actor_id: auth.agent_id,
        principal_id: auth.principal_id,
        expires_at: now + CHALLENGE_TTL_SECS,
    };
    sqlx::query("INSERT INTO evidence_attestations(challenge_id,binding,expires_at) VALUES(?,?,?)")
        .bind(c.challenge_id.to_string())
        .bind(json!(c).to_string())
        .bind(c.expires_at)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(Json(json!(c)))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    challenge: Challenge,
    observed_commit_oid: String,
    recipe_id: String,
    command: String,
    args: Vec<String>,
    exit_code: i32,
    passed: bool,
    report_digest: String,
    started_at: i64,
    finished_at: i64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Signed {
    receipt: Receipt,
    signature: String,
}

pub(super) async fn attest(
    axum::Extension(auth): axum::Extension<AuthContext>,
    State(state): State<AppState>,
    raw: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let Signed { receipt, signature } = serde_json::from_slice(&raw).map_err(|_| conflict())?;
    let c = &receipt.challenge;
    let scope = &c.request.scope;
    scope.authorize(&auth)?;
    let mut tx = state
        .projects
        .pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(db)?;
    scope.validate(&mut tx, &auth).await?;
    let p = policy(&mut tx, scope.project_id).await?.unwrap_or_default();
    let runner = c.request.producer(&p)?;
    let row = sqlx::query("SELECT binding,expires_at,receipt_digest,evidence_id FROM evidence_attestations WHERE challenge_id=?")
        .bind(c.challenge_id.to_string()).fetch_optional(&mut *tx).await.map_err(db)?.ok_or_else(conflict)?;
    let now = chrono::Utc::now().timestamp();
    if auth.agent_id != c.actor_id
        || auth.principal_id != c.principal_id
        || serde_json::from_str::<Challenge>(row.get("binding")).map_err(|_| conflict())? != *c
        || row.get::<i64, _>("expires_at") <= now
        || receipt.observed_commit_oid != scope.commit_oid
        || receipt.recipe_id != c.request.recipe_id
        || receipt.command.trim().is_empty()
        || receipt.report_digest.len() != 64
        || !is_hex(&receipt.report_digest)
        || receipt.started_at < c.expires_at - CHALLENGE_TTL_SECS
        || receipt.started_at > receipt.finished_at
        || receipt.finished_at > now
    {
        return Err(conflict());
    }
    let mut mac =
        Hmac::<Sha256>::new_from_slice(runner.hmac_secret.as_bytes()).map_err(|_| denied())?;
    mac.update(b"daruma:evidence-receipt:v1\0");
    let mut canonical = json!(receipt);
    canonical.sort_all_objects();
    mac.update(canonical.to_string().as_bytes());
    let supplied = hex::decode(signature).map_err(|_| denied())?;
    if !bool::from(mac.finalize().into_bytes().as_slice().ct_eq(&supplied)) {
        return Err(denied());
    }
    let digest = hex::encode(Sha256::digest(raw));
    if let Some(prior) = row.get::<Option<String>, _>("receipt_digest") {
        if prior != digest {
            return Err(conflict());
        }
        return Ok(Json(
            json!({"evidence_id": row.get::<String,_>("evidence_id")}),
        ));
    }
    let level = match runner.kind {
        Kind::LocalRunner => "locally_attested",
        Kind::ServerRunner => "server_verified",
    };
    let passed = receipt.passed && receipt.exit_code == 0;
    let (id, event) = record(
        &mut tx,
        &auth,
        scope,
        level,
        format!("test-verification:{}", scope.commit_oid),
        json!({"passed":passed,"receipt":receipt,"receipt_digest":digest}),
    )
    .await?;
    sqlx::query(
        "UPDATE evidence_attestations SET evidence_id=?,receipt_digest=? WHERE challenge_id=?",
    )
    .bind(id.as_uuid().to_string())
    .bind(digest)
    .bind(c.challenge_id.to_string())
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    state.hub.bus.publish(event);
    Ok(Json(json!({"evidence_id":id})))
}

async fn record(
    tx: &mut Transaction<'_, Sqlite>,
    auth: &AuthContext,
    scope: &Scope,
    level: &str,
    target: String,
    payload: Value,
) -> Result<(EvidenceId, EventEnvelope), ApiError> {
    let principal = auth.principal_id.unwrap_or(auth.agent_id);
    let id = EvidenceId::new();
    let evidence = Evidence {
        id,
        trust_level: level.into(),
        kind: EvidenceKind::ArtifactCreated,
        scope: RuleScope::Task { id: scope.task_id },
        target: Some(target),
        doc_version: None,
        actor: ActorRef {
            id: Some(principal),
            ..ActorRef::from_actor(&auth.actor())
        },
        authenticated_actor_id: Some(principal),
        reason: String::new(),
        payload,
        project_id: Some(scope.project_id),
        plan_id: Some(scope.plan_id),
        task_id: Some(scope.task_id),
        run_id: None,
        artifact_id: None,
        rule_id: None,
        recorded_at: chrono::Utc::now(),
        superseded_by: None,
    };
    EvidenceRepo::insert_on(&mut **tx, &evidence).await?;
    let event = SqliteEventStore::append_tx(
        tx,
        EventEnvelope::new(auth.actor(), Event::EvidenceRecorded { evidence }),
    )
    .await?;
    Ok((id, event))
}
impl GitVerify {
    fn url(&self, oid: &str) -> Result<reqwest::Url, ApiError> {
        let mut url = reqwest::Url::parse(&self.api_base).map_err(|_| denied())?;
        let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(denied());
        }
        let parts: Vec<_> = self.repo.split('/').collect();
        if parts.len() < 2
            || parts.iter().any(|p| {
                p.is_empty()
                    || matches!(*p, "." | "..")
                    || !p
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
            })
        {
            return Err(denied());
        }
        let mut path = url.path_segments_mut().map_err(|_| denied())?;
        path.pop_if_empty();
        match self.provider {
            Provider::Github if parts.len() == 2 => {
                path.extend(["repos", parts[0], parts[1], "commits", oid]);
            }
            Provider::Gitlab => {
                path.extend(["projects", &self.repo, "repository", "commits", oid]);
            }
            _ => return Err(denied()),
        }
        drop(path);
        Ok(url)
    }
}
pub(super) async fn verify_commit(
    axum::Extension(auth): axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(scope): Json<Scope>,
) -> Result<Json<Value>, ApiError> {
    scope.authorize(&auth)?;
    let pool = state.projects.pool();
    let git = {
        let mut conn = pool.acquire().await.map_err(db)?;
        scope.validate(&mut conn, &auth).await?;
        policy(&mut conn, scope.project_id)
            .await?
            .and_then(|p| p.git_verify)
            .filter(|g| g.enabled)
            .ok_or_else(denied)?
    };
    let url = git.url(&scope.commit_oid)?;
    let mut builder = reqwest::Client::builder();
    if matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) {
        builder = builder.no_proxy();
    }
    let client = builder
        .user_agent("daruma-commit-verifier")
        .timeout(std::time::Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| denied())?;
    let mut req = client.get(url);
    if let Some(token) = &git.token {
        req = req.bearer_auth(token);
    }
    let mut res = req.send().await.map_err(|_| denied())?;
    if res.status() != reqwest::StatusCode::OK {
        return Err(denied());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|_| denied())? {
        if bytes.len() + chunk.len() > 2 << 20 {
            return Err(denied());
        }
        bytes.extend_from_slice(&chunk);
    }
    let obj: Value = serde_json::from_slice(&bytes).map_err(|_| denied())?;
    let key = match git.provider {
        Provider::Github => "sha",
        Provider::Gitlab => "id",
    };
    if obj[key].as_str() != Some(&scope.commit_oid) {
        return Err(denied());
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
    scope.validate(&mut tx, &auth).await?;
    if policy(&mut tx, scope.project_id)
        .await?
        .and_then(|p| p.git_verify)
        .as_ref()
        != Some(&git)
    {
        return Err(denied());
    }
    let (id, event) = record(
        &mut tx,
        &auth,
        &scope,
        "server_verified",
        format!("commit-reachable:{}", scope.commit_oid),
        json!({"scope":scope}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    state.hub.bus.publish(event);
    Ok(Json(json!({"evidence_id":id})))
}
