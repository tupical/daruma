//! Axum router wiring all HTTP + WS endpoints.
//!
//! ## URL layout
//!
//! | Prefix   | Paths                                                            | Auth          |
//! |----------|------------------------------------------------------------------|---------------|
//! | (root)   | `/healthz`                                                       | none          |
//! | `/v1`    | `/healthz`, `/ws`                                                | none / subproto |
//! | `/v1`    | `/tokens`, `/downloads/daruma/{platform}`, `/ai/analyze-complexity`, …   | bearer        |
//! | (legacy) | same paths without `/v1` prefix                                  | bearer        |
//! |          | (also carry `Deprecation: true` + `Sunset` headers)              |               |
//!
//! The bearer middleware lives in `middleware/auth.rs`. WS auth uses the
//! `Sec-WebSocket-Protocol` subprotocol — implemented in W2.3.

mod attestation;
mod content;
mod critique;
pub mod downloads;
pub mod pairing;
mod project_scope;
mod query;
pub mod relations;
pub mod shell;
pub mod workspacegraph;

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use axum::{
    extract::{Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::IntoResponse,
    routing::{delete, get, patch, post},
    Json, Router,
};
use daruma_auth::{
    generate, AuthContext, Capabilities, Capability, NewTokenSpec, ProjectFilter, TokenKind,
    TokenScope, TokenStore,
};
use daruma_core::{
    plan_concurrency::{selection_changed, DrainCandidate, ExpectedTask, NextTaskResolver},
    plan_readiness, plan_ready_to_close,
    repos::{ExternalRefRepository, PlanRepository},
    search::{FtsSearchProvider, SearchProvider, SearchQuery as CoreSearchQuery, SearchScope},
    Command,
};
use daruma_domain::{
    slugify_title, Actor, AgentSession, AgentSessionPlanStep, AnchorMismatch, ArtifactRelationKind,
    ArtifactStatus, CommentKind, CommentPatch, ComplexityHint, Document, DocumentKind, DraftPatch,
    NewArtifact, NewComment, NewDocument, NewPlan, Plan, PlanPatch, PlanStatus, RoleArtifactStatus,
    RunOutcome, SessionArtifactKind, SignalKind, Status, Task, TaskPatch, TriageState, Verb,
    WorkUnitStatus, DRAFT_PATCH_KIND,
};
use daruma_events::{Event, EventEnvelope};
use daruma_mcp::{
    dispatch_request_with_profile as dispatch_mcp_request, ApiClient, JsonRpcRequest,
};
use daruma_shared::{
    AgentId, AgentSessionId, ArtifactId, CommentId, CoreError, DeviceId, PlanId, ProjectId, RuleId,
    RunId, TaskId,
};
use daruma_storage::{ActiveClaim, RecordedClaimOutcome, ReserveOutcome};
use daruma_webhooks::{NewWebhook, WebhookPatch, WebhookStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::Row;

use daruma_api_dto::query::{LinkDirection, LinkResolution, OwnerLink};
use daruma_api_dto::{MutationResponse, MutationWarning};

use crate::{
    error::ApiError,
    middleware::{
        auth::require_auth, auth::AuthLayer, rate_limit::enforce_pairing_rate_limit,
        rate_limit::enforce_rate_limit, request_id::request_id_middleware,
    },
    state::AppState,
    ws::ws_handler,
};

// ── Sunset header computation ──────────────────────────────────────────────────

/// Compute today (UTC) + 30 days as an RFC 7231 IMF-fixdate [`HeaderValue`].
fn compute_sunset() -> HeaderValue {
    let s = (chrono::Utc::now() + chrono::TimeDelta::days(30))
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    HeaderValue::from_str(&s).expect("sunset value is valid ASCII")
}

// ── Router ─────────────────────────────────────────────────────────────────────

/// Inspect policy keys before deserialization can discard an explicit null.
pub fn changes_project_policy(path: &str, body: &serde_json::Value, key: &str) -> bool {
    let has_key = |value: Option<&serde_json::Value>| {
        value
            .and_then(serde_json::Value::as_object)
            .is_some_and(|object| object.contains_key(key))
    };
    if path.ends_with("/settings") {
        return has_key(Some(body));
    }
    if matches!(path, "/v1/commands" | "/commands") {
        let command = body.get("command");
        return command.and_then(|c| c.get("type")).and_then(|t| t.as_str())
            == Some("update_project_settings")
            && has_key(command);
    }
    if matches!(path, "/v1/events/replica" | "/events/replica") {
        return body
            .get("events")
            .and_then(|events| events.as_array())
            .into_iter()
            .flatten()
            .any(|envelope| {
                let payload = envelope.get("payload").unwrap_or(envelope);
                payload.get("type").and_then(|t| t.as_str()) == Some("project_settings_changed")
                    && has_key(Some(payload))
            });
    }
    // MCP: одиночный JSON-RPC запрос или batch.
    let calls = body
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(body));
    calls.iter().any(|call| {
        call.get("method").and_then(|m| m.as_str()) == Some("tools/call")
            && call.pointer("/params/name").and_then(|n| n.as_str())
                == Some("daruma_project_settings_update")
            && has_key(call.pointer("/params/arguments"))
    })
}

// Credentials must never enter replicated events, command receipts or MCP telemetry.
async fn private_settings_boundary(req: Request, next: Next) -> axum::response::Response {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path();
    let raw = match axum::body::to_bytes(body, 2 << 20).await {
        Ok(raw) => raw,
        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
    };
    if serde_json::from_slice(&raw)
        .is_ok_and(|value| changes_project_policy(path, &value, "attestation"))
    {
        return ApiError::from(CoreError::forbidden(
            "write attestation through project settings",
        ))
        .into_response();
    }
    next.run(Request::from_parts(parts, axum::body::Body::from(raw)))
        .await
}

/// Build the complete Axum [`Router`].
pub fn router(state: AppState) -> Router {
    let sunset: Arc<HeaderValue> = Arc::new(compute_sunset());
    let auth_layer = AuthLayer::new(state.auth_store.clone(), state.hub.clone());

    let sv = Arc::clone(&sunset);
    let deprecation_layer = axum::middleware::from_fn(move |req: Request, next: Next| {
        let sv = Arc::clone(&sv);
        async move {
            let mut res = next.run(req).await;
            let h = res.headers_mut();
            h.insert("deprecation", HeaderValue::from_static("true"));
            h.insert("sunset", (*sv).clone());
            res
        }
    });

    // /v1 mount — /healthz + /ws stay public, the rest is gated by auth.
    let v1 = Router::new()
        .route("/healthz", get(healthz))
        .merge(public_routes(state.clone()))
        .merge(authed_routes(state.clone(), auth_layer.clone()));

    // Legacy aliases (root-mounted) — /ws + every authed endpoint.
    // `/healthz` is **not** aliased; it lives at root only.
    let legacy = public_routes(state.clone())
        .merge(authed_routes(state.clone(), auth_layer))
        .layer(deprecation_layer);

    // The browser UI was extracted to the standalone `daruma-web` repo
    // (Leptos CSR → WASM). This server is a bare API + MCP backend and no
    // longer bundles/serves static web assets — deploy the UI separately and
    // point it at `/v1/*` + `/v1/ws`.
    let shell = Router::new()
        .route(
            "/.well-known/daruma-shell.json",
            get(shell::host_shell_config),
        )
        .route("/workspaces", get(shell::workspace_switcher))
        .with_state(state.clone());

    Router::new()
        .route("/healthz", get(healthz))
        .merge(shell)
        .nest("/v1", v1)
        .merge(legacy)
        .layer(axum::middleware::from_fn(request_id_middleware))
}

/// Endpoints that do not require bearer authentication. Currently only
/// `/ws` — the WS connection is authenticated through
/// `Sec-WebSocket-Protocol` (W2.3).
fn public_routes(state: AppState) -> Router {
    // Pairing route gets its own IP-keyed rate limiter (5 req/min) because it
    // is unauthenticated — the single-use token is the credential — and must
    // not be brute-forced.  The WS route has no such concern.
    let pairing_route = Router::new()
        .route("/devices/pair", post(pairing::pair_device))
        .layer(axum::middleware::from_fn_with_state(
            state.rate_limiter.clone(),
            enforce_pairing_rate_limit,
        ))
        .with_state(state.clone());

    Router::new()
        .route("/ws", get(ws_handler))
        .merge(pairing_route)
        .with_state(state)
}

/// Endpoints behind the bearer-token middleware. All require an
/// [`AuthContext`]; each handler additionally calls `ctx.require(...)` for
/// the capability it needs.
fn authed_routes(state: AppState, auth_layer: AuthLayer) -> Router {
    Router::new()
        .route(
            "/query",
            post(query::execute).layer(axum::extract::DefaultBodyLimit::max(32 * 1024)),
        )
        .route("/tasks", get(list_tasks))
        .route("/tasks/{id}", get(get_task))
        .route("/tasks/{id}/submit-review", post(submit_review))
        .route("/search", get(search))
        .route("/projects", get(list_projects))
        .route("/projects/{id}", axum::routing::delete(delete_project))
        .route("/projects/{id}/workspace", patch(move_project_to_workspace))
        .route(
            "/projects/{id}/settings",
            get(get_project_settings).patch(patch_project_settings),
        )
        .route(
            "/projects/{id}/triage",
            get(list_project_triage).patch(patch_project_triage),
        )
        .route("/repo-scopes", get(list_repo_scopes).put(put_repo_scope))
        .route("/repo-scopes/provision", post(provision_repo_scope))
        .route("/rules", get(list_rules).post(create_rule))
        .route(
            "/rules/{id}",
            get(get_rule).patch(patch_rule).delete(delete_rule),
        )
        .route("/evidence/challenge", post(attestation::challenge))
        .route("/evidence/attest", post(attestation::attest))
        .route("/evidence/verify-commit", post(attestation::verify_commit))
        .route("/evidence", get(list_evidence).post(record_evidence))
        .route("/evidence/{id}", get(get_evidence))
        // ── Artifact Registry (P4) ─────────────────────────────────────────
        .route("/artifacts", get(list_artifacts).post(register_artifact))
        .route("/artifacts/{id}/update", post(update_artifact))
        .route("/artifacts/{id}/commit-write", post(commit_artifact_write))
        .route("/artifacts/{id}/deprecate", post(deprecate_artifact))
        .route("/artifacts/{id}/status", post(set_artifact_status))
        .route("/artifacts/{id}/impact", get(artifact_impact))
        .route("/artifact-relations", post(add_artifact_relation))
        .route("/artifact-relations/remove", post(remove_artifact_relation))
        .route(
            "/role-artifacts",
            get(list_role_artifacts).post(propose_role_artifact),
        )
        .route(
            "/artifacts/{id}/role-status",
            post(set_role_artifact_status),
        )
        .route("/artifacts/{id}/apply-patch", post(apply_draft_patch))
        // ── Audit primitives ────────────────────────────────────────────────
        .route(
            "/audit/findings",
            get(list_audit_findings).post(record_audit_finding),
        )
        .route("/audit/findings/{id}", get(get_audit_finding))
        .route(
            "/audit/findings/{id}/status",
            post(set_audit_finding_status),
        )
        .route(
            "/audit/findings/resolve-missing",
            post(resolve_missing_findings),
        )
        .route("/audit/heuristics/stuck-tasks", get(audit_stuck_tasks))
        .route(
            "/audit/heuristics/duplicate-tasks",
            get(audit_duplicate_tasks),
        )
        .route(
            "/audit/heuristics/unread-documents",
            get(audit_unread_documents),
        )
        .route(
            "/workspace-registry",
            get(list_logical_workspaces).post(create_logical_workspace),
        )
        .route(
            "/workspace-registry/resolve",
            post(resolve_workspace_context),
        )
        .route(
            "/mcp",
            post(mcp_http).route_layer(axum::middleware::from_fn(private_settings_boundary)),
        )
        .route(
            "/commands",
            post(dispatch_command)
                .route_layer(axum::middleware::from_fn(private_settings_boundary)),
        )
        .route("/events", get(list_events))
        .route("/events/origin", get(event_log_origin))
        .route("/events/snapshot", get(latest_bootstrap_snapshot))
        .route(
            "/events/replica",
            post(append_replica_events)
                .route_layer(axum::middleware::from_fn(private_settings_boundary)),
        )
        .route("/history", get(list_entity_history))
        .route("/history/latest", get(latest_history))
        .route("/history/summary", get(history_summary))
        .route("/history/compare", get(compare_history_versions))
        .route("/history/{id}", get(get_history_version))
        .route("/history/{id}/rollback", post(rollback_history_version))
        .route(
            "/ai/analyze-complexity/{plan_id}",
            post(ai_analyze_complexity),
        )
        .route("/complexity-hints", post(upsert_complexity_hints))
        .route("/tasks/{task_id}/activity", get(list_task_activity))
        .route(
            "/tasks/{task_id}/comments",
            post(add_comment).get(list_task_comments),
        )
        .route("/tasks/{id}/can_start", get(get_can_start))
        .route("/comments/{id}", patch(edit_comment).delete(delete_comment))
        .route("/tasks/{id}/triage", patch(patch_task_triage))
        .route("/tokens", post(create_token).get(list_tokens))
        .route("/tokens/{id}", delete(revoke_token))
        .route("/admin/documents/sweep", post(sweep_orphan_documents))
        .route("/devices", get(list_devices))
        .route("/devices/{id}/revoke", post(revoke_device))
        // Pairing: issue a QR ticket (requires TokenWrite capability).
        .route("/devices/pair/ticket", get(pairing::issue_pairing_ticket))
        .route(
            "/downloads/daruma/{platform}",
            get(downloads::download_daruma_mcp),
        )
        .route("/downloads/daruma", get(downloads::mcp_download_info))
        .route("/agents/{agent_id}/inbox", get(agent_inbox))
        .route("/agents/{agent_id}/inbox/ack", post(agent_inbox_ack))
        .route("/webhooks", post(create_webhook).get(list_webhooks))
        .route(
            "/webhooks/{id}",
            patch(patch_webhook).delete(delete_webhook),
        )
        // ── Plan routes (W3.1) ──────────────────────────────────────────────
        .route("/plans", post(create_plan).get(list_plans))
        .route(
            "/plans/{id}",
            patch(update_plan).get(get_plan).delete(delete_plan),
        )
        .route("/plans/{id}/tasks", post(add_plan_task))
        .route(
            "/plans/{id}/tasks/{task_id}",
            patch(amend_plan_task).delete(remove_plan_task),
        )
        .route("/plans/{id}/reorder", post(reorder_plan))
        .route("/plans/{id}/archive", post(archive_plan))
        .route("/plans/{id}/status", post(set_plan_status))
        .route("/plans/{id}/next-task", get(get_next_task))
        .route("/plans/{id}/drain-next", post(drain_next_task))
        .route("/plans/{id}/progress", get(get_plan_progress))
        .route("/plans/{id}/critique", post(critique::run))
        .route("/plans/{id}/graph", get(get_plan_graph))
        .route("/plans/{id}/fanout", get(get_plan_fanout))
        .route("/plans/{id}/runs", get(list_plan_runs))
        .route("/sources/extend", post(extend_source))
        // ── Run routes (W3.1) ───────────────────────────────────────────────
        .route("/runs", post(start_run))
        .route("/runs/{id}", get(get_run))
        .route("/runs/{id}/timeline", get(get_run_timeline))
        .route("/runs/{id}/step/start", post(run_start_step))
        .route("/runs/{id}/step/finish", post(run_finish_step))
        .route("/runs/{id}/complete", post(complete_run))
        .route("/runs/{id}/fail", post(fail_run))
        .route("/runs/{id}/abort", post(abort_run))
        .route("/runs/{id}/signal", post(send_run_signal))
        .route("/runs/{id}/signal/respond", post(respond_run_signal))
        .route(
            "/runs/{id}/notes",
            post(append_run_note).get(list_run_notes),
        )
        // ── Session routes (W3.1) ───────────────────────────────────────────
        .route("/sessions", post(start_session).get(list_sessions))
        .route("/sessions/active", get(list_active_sessions))
        .route("/sessions/{id}", get(get_session))
        .route("/sessions/{id}/end", post(end_session))
        .route(
            "/sessions/{id}/plan-steps",
            patch(update_session_plan_steps),
        )
        .route(
            "/sessions/{id}/artifacts",
            post(attach_session_artifact).get(list_session_artifacts),
        )
        // ── Claim routes (W3.1) ─────────────────────────────────────────────
        .route("/claims", post(acquire_claim).get(list_active_claims))
        .route("/claims/{agent_id}/{task_id}", delete(release_claim))
        .route(
            "/claims/{agent_id}/{task_id}/{claim_id}",
            delete(release_claim),
        )
        // ── Work-lease routes (parallel-agent file coordination) ────────────
        .route("/leases", post(reserve_files).get(active_work))
        .route(
            "/work-units",
            post(create_work_unit).get(list_project_work_units),
        )
        .route("/work-units/drain-next", post(work_unit_drain_next))
        .route("/work-units/{id}/complete", post(complete_work_unit))
        .route("/work-units/{id}/release", post(release_work_unit))
        .route("/work-units/{id}/handoffs", get(list_work_unit_handoffs))
        .route("/tasks/{id}/work-units", get(list_task_work_units))
        .route(
            "/agents/{agent_id}/capabilities",
            get(list_agent_capabilities).put(put_agent_capability),
        )
        .route(
            "/agents/{agent_id}/capabilities/{capability}",
            delete(delete_agent_capability),
        )
        .route("/handoffs", post(request_handoff))
        .route("/handoffs/{id}/accept", post(accept_handoff))
        .route("/handoffs/{id}/reject", post(reject_handoff))
        .route("/leases/{agent_id}/{task_id}", delete(release_files))
        .route("/leases/suggest", get(suggest_files))
        // ── Project-wide ready pool (drain across all active plans) ──────────
        .route("/ready", get(project_ready))
        .route("/ready/drain", post(project_ready_drain))
        // ── Doctor: reconcile stale parallel-agent state ────────────────────
        .route("/doctor", get(project_doctor))
        // ── Relation routes (§3.2 W3.1) ─────────────────────────────────────
        .route(
            "/relations",
            post(relations::link).get(relations::list_for_tasks),
        )
        .route("/relations/query", post(relations::query_for_tasks))
        .route("/relations/{id}", axum::routing::delete(relations::unlink))
        .route("/tasks/{id}/relations", get(relations::list_for_task))
        .route("/tasks/{id}/plans", get(list_task_plans))
        // ── Document routes (PR1 §8) ────────────────────────────────────────
        .route(
            "/projects/{project_id}/owner-link",
            post(content::set_owner),
        )
        .route(
            "/projects/{project_id}/archive/{key}",
            post(content::maintain).get(content::read),
        )
        .route("/documents", post(create_document))
        .route("/documents/{id}", patch(patch_document).get(get_document))
        .route("/documents/{id}/append", post(append_document))
        .route("/documents/{id}/archive", post(archive_document))
        .route(
            "/projects/{project_id}/documents",
            get(list_project_documents),
        )
        // ── WorkspaceGraph routes (P3) ────────────────────────────────────────
        .route("/workspacegraph/status", get(workspacegraph::status))
        .route("/workspacegraph/context", get(workspacegraph::context))
        .route("/workspacegraph/related", get(workspacegraph::related))
        .route("/workspacegraph/search", get(workspacegraph::search))
        .route("/workspacegraph/impact", get(workspacegraph::impact))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            project_scope::guard,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.rate_limiter.clone(),
            enforce_rate_limit,
        ))
        .layer(axum::middleware::from_fn_with_state(
            auth_layer,
            require_auth,
        ))
        .with_state(state)
}

// ── Public handlers ───────────────────────────────────────────────────────────

/// Public REST API version advertised to clients. Bumped only on a /v2 cut.
pub const API_VERSION: &str = "v1";

async fn healthz() -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "git_sha": option_env!("GIT_SHA").unwrap_or("dev"),
        "core_version": daruma_core::VERSION,
        "api_version": API_VERSION,
    }))
}

#[derive(Serialize)]
struct DevicesResponse {
    current_device_id: Option<DeviceId>,
    devices: Vec<daruma_storage::Device>,
}

async fn list_devices(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;

    let connected = state.hub.connected_devices();
    let mut devices = state.devices.list().await.map_err(ApiError::from)?;
    for device in &mut devices {
        device.connected = connected.contains(&device.id);
    }
    Ok(Json(DevicesResponse {
        current_device_id: auth.device_id,
        devices,
    }))
}

async fn revoke_device(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TokenWrite)
        .map_err(ApiError::from_missing_cap)?;
    let device_id = parse_id(id, "device id")?;

    if !state
        .devices
        .revoke(device_id)
        .await
        .map_err(ApiError::from)?
    {
        return Err(ApiError::status(StatusCode::NOT_FOUND, "device not found"));
    }
    state.hub.notify_device_revoked(device_id);
    Ok(Json(json!({ "ok": true, "device_id": device_id })))
}

// ── Token project scope (`ProjectFilter`) ─────────────────────────────────────

/// Gate a project-bound resource by the token's `ProjectFilter`. A `None`
/// project (inbox task) is workspace-wide and requires an unrestricted token.
fn project_visible(auth: &AuthContext, project_id: Option<ProjectId>) -> bool {
    matches!(auth.scope.projects, ProjectFilter::All)
        || project_id.is_some_and(|id| auth.scope.projects.allows(Some(id)))
}

fn require_project_scope(
    auth: &AuthContext,
    project_id: Option<ProjectId>,
) -> Result<(), ApiError> {
    if project_visible(auth, project_id) {
        Ok(())
    } else {
        Err(project_access_denied())
    }
}

fn project_access_denied() -> ApiError {
    ApiError::from(CoreError::forbidden("project access denied"))
}

/// [`require_project_scope`] by plan id. An unknown plan passes: the handler
/// answers its own 404.
async fn require_plan_scope(
    state: &AppState,
    auth: &AuthContext,
    plan_id: PlanId,
) -> Result<(), ApiError> {
    if matches!(auth.scope.projects, ProjectFilter::All) {
        return Ok(());
    }
    match state.plans.get(plan_id).await.map_err(ApiError::from)? {
        Some(plan) => require_project_scope(auth, Some(plan.project_id)),
        None => Ok(()),
    }
}

/// [`require_project_scope`] by task id. An unknown task passes: the handler
/// answers its own 404.
async fn require_task_scope(
    state: &AppState,
    auth: &AuthContext,
    task_id: TaskId,
) -> Result<(), ApiError> {
    if matches!(auth.scope.projects, ProjectFilter::All) {
        return Ok(());
    }
    match state.tasks.get(task_id).await.map_err(ApiError::from)? {
        Some(task) => require_project_scope(auth, task.project_id),
        None => Ok(()),
    }
}

// ── Task / project / event handlers ───────────────────────────────────────────

#[derive(Deserialize, Default)]
struct ListTasksQuery {
    /// `<uuid>` filters to that project; `inbox` filters to tasks with no
    /// project; absent returns every task.
    project_id: Option<String>,
    /// **Required.** Comma-separated statuses (`todo,in_progress`), the
    /// shortcut `active` (all non-terminal), or `all` (every status).
    status: Option<String>,
    /// Max rows to return. Omitted returns every matching row.
    limit: Option<usize>,
    /// Opaque cursor from a previous paged response.
    cursor: Option<String>,
    /// Return `{items,next_cursor,has_more}` instead of the legacy array.
    page: Option<bool>,
}

async fn list_tasks(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ListTasksQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;

    let status_filter = parse_status_filter(q.status.as_deref())?;
    let filter = status_filter.as_deref().unwrap_or(&[]);

    let mut tasks = match q.project_id.as_deref() {
        None => state.tasks.list_all_filtered(filter).await,
        Some("inbox") => state.tasks.list_by_project_filtered(None, filter).await,
        Some(raw) => {
            let pid = parse_id(raw, "project id")?;
            require_project_scope(&auth, Some(pid))?;
            state
                .tasks
                .list_by_project_filtered(Some(pid), filter)
                .await
        }
    }
    .map_err(ApiError::from)?;
    tasks.retain(|task| project_visible(&auth, task.project_id));
    tasks.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.to_string().cmp(&b.id.to_string()))
    });
    if wants_page(q.page, q.cursor.as_deref()) {
        let limit = page_collection_limit(q.limit, tasks.len());
        Ok(Json(page_by_id(
            tasks,
            q.cursor.as_deref(),
            limit,
            |task| task.id.to_string(),
        )))
    } else {
        if let Some(limit) = collection_limit(q.limit) {
            tasks.truncate(limit);
        }
        Ok(Json(json!(tasks)))
    }
}

#[derive(Deserialize, Default)]
struct SearchHttpQuery {
    #[serde(default, deserialize_with = "optional_root_task")]
    root_task_id: Option<TaskId>,
    query: String,
    /// Comma-separated subset of `tasks`, `comments`, `plans`.
    scope: Option<String>,
    project_id: Option<String>,
    limit: Option<usize>,
    /// Numeric offset cursor from a previous paged search response.
    cursor: Option<String>,
    /// Return `{items,next_cursor,has_more}` instead of the legacy array.
    page: Option<bool>,
}

async fn search(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<SearchHttpQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let query = q.query.trim();
    if query.is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "query must not be empty",
        )));
    }

    let scopes = parse_search_scopes(q.scope.as_deref())?;
    if q.root_task_id.is_some() && scopes.contains(&SearchScope::Comments) {
        auth.require(Capability::CommentRead).map_err(ApiError::from_missing_cap)?;
    }
    if scopes.contains(&SearchScope::Tasks) || scopes.contains(&SearchScope::Comments) {
        auth.require(Capability::TaskRead)
            .map_err(ApiError::from_missing_cap)?;
    }
    if scopes.contains(&SearchScope::Plans) {
        auth.require(Capability::PlanRead)
            .map_err(ApiError::from_missing_cap)?;
    }

    let page = wants_page(q.page, q.cursor.as_deref());
    let offset = q
        .cursor
        .as_deref()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let requested_limit = collection_limit(q.limit);
    // A project-scoped token drops foreign hits after the search: fetch them
    // all so the page is not short of the hits it may see.
    let scoped = !matches!(auth.scope.projects, ProjectFilter::All);
    let fetch_limit = if scoped || q.root_task_id.is_some() {
        usize::MAX
    } else if page {
        requested_limit
            .map(|limit| offset.saturating_add(limit).saturating_add(1))
            .unwrap_or(usize::MAX)
    } else {
        requested_limit.unwrap_or(usize::MAX)
    };
    let project_id = parse_search_project(q.project_id.as_deref())?;
    if project_id.is_some() && q.root_task_id.is_none() {
        require_project_scope(&auth, project_id)?;
    }
    let provider = FtsSearchProvider::new(
        state.tasks.clone(),
        state.comments.clone(),
        state.plans.clone(),
    );
    let hits = provider
        .search(CoreSearchQuery {
            query: query.to_string(),
            scopes,
            project_id,
            limit: fetch_limit,
        })
        .await
        .map_err(ApiError::from)?;
    let mut hits = hits;
    if let Some(root) = q.root_task_id {
        auth.require(Capability::TaskRead)
            .map_err(ApiError::from_missing_cap)?;
        let mut tx = state.plans.begin_read().await?;
        readable_root_task(&mut tx, &auth, root, &root.to_string()).await?;
        let sql = format!(
            "{} SELECT id FROM reachable",
            daruma_storage::plan_repo::READ_CONTEXT_NODES
        );
        let ids: std::collections::HashSet<String> = sqlx::query_scalar(&sql)
            .bind(root.to_string())
            .bind(daruma_storage::PlanRepo::root_projects_json(
                &auth.scope.projects,
            ))
            .bind(auth.require(Capability::PlanRead).is_ok())
            .bind(auth.require(Capability::TaskRelationRead).is_ok())
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?
            .into_iter()
            .collect();
        hits.retain(|hit| {
            hit.task_id.is_some_and(|id| ids.contains(&id.to_string()))
                || hit.plan_id.is_some_and(|id| ids.contains(&id.to_string()))
        });
    } else {
        hits.retain(|hit| project_visible(&auth, hit.project_id));
    }

    if page {
        let limit = requested_limit.unwrap_or_else(|| hits.len().saturating_sub(offset).max(1));
        Ok(Json(page_by_offset(hits, offset, limit)))
    } else {
        if let Some(limit) = requested_limit {
            hits.truncate(limit);
        }
        Ok(Json(json!(hits)))
    }
}

fn collection_limit(limit: Option<usize>) -> Option<usize> {
    limit.map(|limit| limit.max(1))
}

fn page_collection_limit(limit: Option<usize>, total: usize) -> usize {
    collection_limit(limit).unwrap_or_else(|| total.max(1))
}

fn wants_page(page: Option<bool>, cursor: Option<&str>) -> bool {
    page.unwrap_or(false) || cursor.is_some()
}

/// Take up to `limit` items starting at `start`, returning the page and
/// whether more items remain beyond it.
fn take_page<T>(items: Vec<T>, start: usize, limit: usize) -> (Vec<T>, bool) {
    let mut page = items
        .into_iter()
        .skip(start)
        .take(limit + 1)
        .collect::<Vec<_>>();
    let has_more = page.len() > limit;
    if has_more {
        page.truncate(limit);
    }
    (page, has_more)
}

fn page_by_id<T, F>(items: Vec<T>, cursor: Option<&str>, limit: usize, id_of: F) -> Value
where
    T: Serialize,
    F: Fn(&T) -> String,
{
    let start = match cursor {
        Some(cursor) => items
            .iter()
            .position(|item| id_of(item) == cursor)
            .map(|idx| idx + 1)
            .unwrap_or(items.len()),
        None => 0,
    };
    let (page, has_more) = take_page(items, start, limit);
    let next_cursor = if has_more {
        page.last().map(id_of)
    } else {
        None
    };
    json!({ "items": page, "next_cursor": next_cursor, "has_more": has_more })
}

fn page_by_offset<T>(items: Vec<T>, offset: usize, limit: usize) -> Value
where
    T: Serialize,
{
    let (page, has_more) = take_page(items, offset, limit);
    let next_cursor = if has_more {
        Some((offset + page.len()).to_string())
    } else {
        None
    };
    json!({ "items": page, "next_cursor": next_cursor, "has_more": has_more })
}

fn parse_search_scopes(raw: Option<&str>) -> Result<Vec<SearchScope>, ApiError> {
    let raw = raw.unwrap_or("tasks,comments,plans");
    let mut scopes = Vec::new();
    for token in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let scope = match token {
            "tasks" => SearchScope::Tasks,
            "comments" => SearchScope::Comments,
            "plans" => SearchScope::Plans,
            other => {
                return Err(ApiError::from(CoreError::validation(format!(
                    "unknown search scope: {other}"
                ))))
            }
        };
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    if scopes.is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "scope must include at least one value",
        )));
    }
    Ok(scopes)
}

fn parse_search_project(raw: Option<&str>) -> Result<Option<ProjectId>, ApiError> {
    match raw {
        None | Some("") | Some("all") => Ok(None),
        Some(pid) => parse_id(pid, "project id").map(Some),
    }
}

/// Parse the required `status` query parameter into a list of `Status` values.
///
/// Returns `Ok(None)` for `all` (no SQL status predicate), `Ok(Some(vec))`
/// for explicit filters, and `Err` (400) when absent, empty, or unknown.
/// The shortcut `active` expands to all non-terminal statuses.
fn parse_status_filter(raw: Option<&str>) -> Result<Option<Vec<daruma_domain::Status>>, ApiError> {
    use daruma_domain::Status;
    let Some(raw) = raw else {
        return Err(ApiError::from(CoreError::validation(
            "status is required (e.g. status=active, status=todo,in_progress, or status=all)",
        )));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "status is required (e.g. status=active, status=todo,in_progress, or status=all)",
        )));
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(None);
    }
    let mut out: Vec<Status> = Vec::new();
    for token in trimmed.split(',') {
        let t = token.trim();
        if t.is_empty() {
            continue;
        }
        if t.eq_ignore_ascii_case("active") {
            for s in [
                Status::Inbox,
                Status::Todo,
                Status::InProgress,
                Status::InReview,
            ] {
                if !out.contains(&s) {
                    out.push(s);
                }
            }
            continue;
        }
        let parsed = match t {
            "inbox" => Status::Inbox,
            "todo" => Status::Todo,
            "in_progress" => Status::InProgress,
            "in_review" => Status::InReview,
            "done" => Status::Done,
            "cancelled" => Status::Cancelled,
            other => {
                // `ready`/`blocked` are plan readiness, not task statuses —
                // name the call that answers the question instead.
                let hint = match other.to_ascii_lowercase().as_str() {
                    "ready" | "blocked" => {
                        " (readiness is per plan: use status=todo or status=active, \
                         and daruma_plan_progress / daruma_plan_drain_next for ready tasks)"
                    }
                    _ => "",
                };
                return Err(ApiError::from(CoreError::validation(format!(
                    "unknown task status: {other}; valid: inbox, todo, in_progress, \
                     in_review, done, cancelled, active, all{hint}"
                ))));
            }
        };
        if !out.contains(&parsed) {
            out.push(parsed);
        }
    }
    if out.is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "status filter is empty after trimming",
        )));
    }
    Ok(Some(out))
}

async fn readable_root_task(
    conn: &mut sqlx::SqliteConnection,
    auth: &AuthContext,
    task_id: TaskId,
    id: &str,
) -> Result<Task, ApiError> {
    let task = daruma_storage::TaskRepo::get_on(conn, task_id).await?;
    let t = task.ok_or_else(|| match auth.scope.projects {
        ProjectFilter::All => ApiError::from(CoreError::not_found(format!("task {id}"))),
        ProjectFilter::Only { .. } => project_access_denied(),
    })?;
    require_project_scope(auth, t.project_id)?;
    Ok(t)
}

async fn readable_task_in_context(
    conn: &mut sqlx::SqliteConnection, auth: &AuthContext, root: Option<TaskId>, target: TaskId, raw: &str,
) -> Result<Task, ApiError> {
    let Some(root) = root else { return readable_root_task(conn, auth, target, raw).await; };
    if !daruma_storage::PlanRepo::context_contains(&mut *conn, auth, &root.to_string(), &target.to_string()).await? {
        return Err(project_access_denied());
    }
    daruma_storage::TaskRepo::get_on(conn, target).await?.ok_or_else(project_access_denied)
}

async fn get_task(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(root): Query<ContextRootQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let task_id = parse_id(&id, "task id")?;
    let mut tx = state
        .projects
        .pool()
        .begin()
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let t = readable_task_in_context(&mut tx, &auth, root.root_task_id, task_id, &id).await?;
    let current_claim =
        daruma_storage::AgentClaimRepo::get_active_for_task_on(&mut *tx, task_id).await?;
    let mut response =
        serde_json::to_value(t).map_err(|err| ApiError::from(CoreError::serde(err.to_string())))?;
    if let Some(root) = root.root_task_id {
        use daruma_api_dto::query::{AccessVia, OwnerRef, ReadContext, RootRef};
        response["read_context"] = json!(ReadContext { root_ref: RootRef::Task(root), owner_ref: OwnerRef::Unknown,
            is_foreign: None, access_via: if root == task_id {AccessVia::Root} else {AccessVia::LinkedContext}, owner_link: None });
    }
    response["current_claim"] = requester_claim_projection(&mut *tx, current_claim, auth.agent_id)
        .await
        .map_err(ApiError::from)?;
    tx.commit()
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
    Ok(Json(response))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitReview {
    project_id: ProjectId,
    claim_id: daruma_shared::ClaimId,
    summary: String,
}

async fn submit_review(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<SubmitReview>,
) -> Result<impl IntoResponse, ApiError> {
    for cap in [
        Capability::TaskRead,
        Capability::TaskWrite,
        Capability::CommentWrite,
    ] {
        auth.require(cap).map_err(ApiError::from_missing_cap)?;
    }
    require_project_scope(&auth, Some(body.project_id))?;
    let task = parse_id(&id, "task id")?;
    let claim = daruma_core::handler::ReviewClaim {
        task,
        project: body.project_id,
        generation: body.claim_id,
        agent: auth.agent_id,
    };
    let outcome = state
        .commands
        .handler()
        .submit_claim_for_review(claim, actor_from(&auth, None), body.summary)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(
        json!({"task_id":task,"status":"in_review","warnings":outcome.warnings}),
    ))
}

/// What a viewer may learn about the chat holding a claim. Only the session
/// the claim itself names is resolved; `transcript_path` and `workspace_path`
/// are local to the client and stay out.
fn claim_session_projection(session: &AgentSession) -> Value {
    let git = session.metadata.get("git_work_context");
    let git_field = |key: &str| git.and_then(|context| context.get(key)).cloned();
    json!({
        "id": session.id,
        "client": session.metadata.get("client"),
        "chat_id": session.metadata.get("chat_id"),
        "ended_at": session.ended_at,
        "branch_ref": git_field("branch_ref"),
        "worktree_path": git_field("worktree_path"),
        "merge_request_id": git_field("merge_request_id"),
    })
}

async fn requester_claim_projection<'e>(
    executor: impl sqlx::SqliteExecutor<'e>,
    claim: Option<ActiveClaim>,
    requester: AgentId,
) -> Result<Value, CoreError> {
    let Some(claim) = claim else {
        return Ok(Value::Null);
    };
    let session = match claim.session_id {
        Some(session_id) => daruma_storage::SessionRepo::get_on(executor, session_id).await?,
        None => None,
    };
    Ok(json!({
        "agent_id": claim.agent_id,
        "task_id": claim.task_id,
        "acquired_at": claim.acquired_at,
        "expires_at": claim.expires_at,
        "run_id": claim.run_id,
        "claim_id": claim.claim_id,
        "is_mine": claim.agent_id == requester,
        "session_id": claim.session_id,
        "session": session.as_ref().map(claim_session_projection),
    }))
}

#[derive(Debug, Deserialize)]
struct HistoryEntityQuery {
    entity_type: String,
    entity_id: String,
    #[serde(default = "default_history_limit")]
    limit: u32,
}

#[derive(Debug, Deserialize)]
struct HistoryLatestQuery {
    #[serde(default = "default_history_limit")]
    limit: u32,
}

#[derive(Debug, Deserialize)]
struct HistoryCompareQuery {
    entity_type: String,
    entity_id: String,
    from: i64,
    to: i64,
}

fn default_history_limit() -> u32 {
    50
}

fn require_history_read(auth: &AuthContext, entity_type: &str) -> Result<(), ApiError> {
    let cap = match entity_type {
        "task" => Capability::TaskRead,
        "document" => Capability::DocumentRead,
        other => {
            return Err(ApiError::from(CoreError::validation(format!(
                "unknown version entity_type: {other}"
            ))))
        }
    };
    auth.require(cap).map_err(ApiError::from_missing_cap)
}

fn require_any_history_read(auth: &AuthContext) -> Result<(), ApiError> {
    let caps = auth.scope.capabilities;
    if caps.has(Capability::TaskRead) || caps.has(Capability::DocumentRead) {
        Ok(())
    } else {
        auth.require(Capability::TaskRead)
            .map_err(ApiError::from_missing_cap)
    }
}

/// `GET /v1/history?entity_type=task&entity_id=tsk_...` — immutable timeline
/// for one task or document, newest version first.
async fn list_entity_history(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<HistoryEntityQuery>,
) -> Result<impl IntoResponse, ApiError> {
    require_history_read(&auth, &q.entity_type)?;
    let versions = state
        .entity_versions
        .list_for_entity(&q.entity_type, &q.entity_id, q.limit)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(versions))
}

/// `GET /v1/history/{id}` — fetch one immutable version record.
async fn get_history_version(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    require_any_history_read(&auth)?;
    let version = state
        .entity_versions
        .get(&id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("version {id}"))))?;
    require_history_read(&auth, &version.entity_type)?;
    Ok(Json(version))
}

/// `GET /v1/history/compare?...&from=1&to=3` — compare two versions of the
/// same entity without mutating history.
async fn compare_history_versions(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<HistoryCompareQuery>,
) -> Result<impl IntoResponse, ApiError> {
    require_history_read(&auth, &q.entity_type)?;
    let from = state
        .entity_versions
        .get_by_number(&q.entity_type, &q.entity_id, q.from)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::from(CoreError::not_found(format!(
                "{} {} version {}",
                q.entity_type, q.entity_id, q.from
            )))
        })?;
    let to = state
        .entity_versions
        .get_by_number(&q.entity_type, &q.entity_id, q.to)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::from(CoreError::not_found(format!(
                "{} {} version {}",
                q.entity_type, q.entity_id, q.to
            )))
        })?;
    // The stored `to.diff` only covers `to`'s own adjacent step; a compare of
    // an arbitrary pair diffs the two selected snapshots directly.
    let (changed_fields, pair_diff) =
        daruma_storage::diff_snapshots(from.after.as_ref(), to.after.as_ref());
    let diff = json!({
        "kind": "version_compare",
        "from_version": from.version_number,
        "to_version": to.version_number,
        "before": from.after,
        "after": to.after,
        "changed_fields": changed_fields,
        "diff": pair_diff,
    });
    Ok(Json(json!({ "from": from, "to": to, "diff": diff })))
}

/// `GET /v1/history/latest` — latest task/document version records.
async fn latest_history(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<HistoryLatestQuery>,
) -> Result<impl IntoResponse, ApiError> {
    require_any_history_read(&auth)?;
    let versions = state
        .entity_versions
        .latest(q.limit)
        .await
        .map_err(ApiError::from)?;
    let caps = auth.scope.capabilities;
    let filtered: Vec<_> = versions
        .into_iter()
        .filter(|v| match v.entity_type.as_str() {
            "task" => caps.has(Capability::TaskRead),
            "document" => caps.has(Capability::DocumentRead),
            _ => false,
        })
        .collect();
    Ok(Json(filtered))
}

/// `GET /v1/history/summary` — compact agent-readable timeline.
async fn history_summary(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<HistoryEntityQuery>,
) -> Result<impl IntoResponse, ApiError> {
    require_history_read(&auth, &q.entity_type)?;
    let versions = state
        .entity_versions
        .list_for_entity(&q.entity_type, &q.entity_id, q.limit)
        .await
        .map_err(ApiError::from)?;
    let items: Vec<Value> = versions
        .into_iter()
        .map(|v| {
            json!({
                "version_id": v.id,
                "version_number": v.version_number,
                "event_type": v.event_type,
                "created_at": v.created_at,
                "summary": v.summary,
                "changed_fields": v.changed_fields,
            })
        })
        .collect();
    Ok(Json(json!({
        "entity_type": q.entity_type,
        "entity_id": q.entity_id,
        "items": items,
    })))
}

/// `POST /v1/history/{id}/rollback` — restore task/document state from an
/// existing version by creating normal new mutation events. Existing history is
/// never deleted or rewritten.
async fn rollback_history_version(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let version = state
        .entity_versions
        .get(&id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("version {id}"))))?;

    let after = version.after.clone().ok_or_else(|| {
        ApiError::from(CoreError::validation(format!(
            "version {id} has no after snapshot to roll back to"
        )))
    })?;

    let commands = match version.entity_type.as_str() {
        "task" => {
            auth.require(Capability::TaskWrite)
                .map_err(ApiError::from_missing_cap)?;
            rollback_task_commands(&state, &auth, after).await?
        }
        "document" => {
            auth.require(Capability::DocumentWrite)
                .map_err(ApiError::from_missing_cap)?;
            rollback_document_commands(&state, after).await?
        }
        other => {
            return Err(ApiError::from(CoreError::validation(format!(
                "unknown version entity_type: {other}"
            ))))
        }
    };

    let mut all_events = Vec::new();
    for command in commands {
        let envs = state
            .commands
            .dispatch(command, actor_from(&auth, None))
            .await
            .map_err(ApiError::from)?;
        for env in &envs {
            state
                .entity_versions
                .mark_rollback(&env.id.to_string(), &version.id)
                .await
                .map_err(ApiError::from)?;
        }
        all_events.extend(envs);
    }

    let last = all_events.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: json!({
            "rollback_of_version_id": version.id,
            "events": all_events,
        }),
        warnings: vec![],
        client_command_id: None,
    }))
}

/// Task rollback restores only the fields that differ from the current task,
/// so an execution-only rollback (status/priority/...) never touches the
/// plan-owned fields. Changed plan-owned fields (title/description/project_id)
/// of a plan member go through the owning plan's `AmendPlanTask`, the path
/// ADR-0007 Q1 leaves open under plan-only intake (needs `PlanWrite` too);
/// a plan-less task keeps the legacy `UpdateTask`, which plan-only intake
/// rejects with `plan_owned_immutable`.
async fn rollback_task_commands(
    state: &AppState,
    auth: &AuthContext,
    after: Value,
) -> Result<Vec<Command>, ApiError> {
    let target: Task = serde_json::from_value(after)
        .map_err(|e| ApiError::from(CoreError::serde(e.to_string())))?;
    let current = state
        .tasks
        .get(target.id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("task {}", target.id))))?;

    let plan_owned = TaskPatch {
        title: (current.title != target.title).then(|| target.title.clone()),
        description: (current.description != target.description)
            .then(|| target.description.clone()),
        project_id: (current.project_id != target.project_id).then_some(target.project_id),
        ..TaskPatch::default()
    };
    let execution = TaskPatch {
        status: (current.status != target.status).then_some(target.status),
        priority: (current.priority != target.priority).then_some(target.priority),
        triage_state: (current.triage_state != target.triage_state).then_some(target.triage_state),
        due_at: (current.due_at != target.due_at).then_some(target.due_at),
        git_context: (current.git_context != target.git_context)
            .then(|| target.git_context.clone()),
        ..TaskPatch::default()
    };

    let mut commands = Vec::new();
    if !plan_owned.is_empty() {
        let owning_plan = state
            .plans
            .list_plans_for_task(target.id)
            .await
            .map_err(ApiError::from)?
            .into_iter()
            .next();
        match owning_plan {
            Some(plan) => {
                auth.require(Capability::PlanWrite)
                    .map_err(ApiError::from_missing_cap)?;
                commands.push(Command::AmendPlanTask {
                    plan_id: plan.id,
                    task_id: target.id,
                    patch: plan_owned,
                });
            }
            None => commands.push(Command::UpdateTask {
                id: target.id,
                patch: plan_owned,
            }),
        }
    }
    if !execution.is_empty() {
        commands.push(Command::UpdateTask {
            id: target.id,
            patch: execution,
        });
    }
    Ok(commands)
}

async fn rollback_document_commands(
    state: &AppState,
    after: Value,
) -> Result<Vec<Command>, ApiError> {
    let document: Document = serde_json::from_value(after)
        .map_err(|e| ApiError::from(CoreError::serde(e.to_string())))?;
    let current = state
        .documents
        .get(document.id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("document {}", document.id))))?;

    let mut commands = Vec::new();
    if current.title != document.title {
        commands.push(Command::RenameDocument {
            document_id: document.id,
            title: document.title,
        });
    }
    if document.content_state == daruma_domain::ContentState::Unavailable
        && document.owner_link.is_some()
    {
        return Err(CoreError::conflict("historical body unavailable").into());
    }
    if current.content != document.content {
        commands.push(Command::ReplaceDocumentContent {
            document_id: document.id,
            content: document.content,
        });
    }
    Ok(commands)
}

async fn list_projects(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectRead)
        .map_err(ApiError::from_missing_cap)?;
    let mut projects = state.projects.list_all().await.map_err(ApiError::from)?;
    projects.retain(|project| auth.scope.projects.allows(Some(project.id)));
    Ok(Json(projects))
}

#[derive(Debug, Serialize)]
struct LogicalWorkspaceSummary {
    id: String,
    name: String,
    roots: Vec<String>,
    project_count: i64,
}

#[derive(Debug, Deserialize)]
struct CreateLogicalWorkspaceBody {
    id: Option<String>,
    name: String,
    root_path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MoveProjectWorkspaceBody {
    workspace_id: String,
    root_path: Option<String>,
}

async fn list_logical_workspaces(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectRead)
        .map_err(ApiError::from_missing_cap)?;
    let rows = sqlx::query(
        "SELECT t.id, t.name, COUNT(p.id) AS project_count \
         FROM tenants t \
         LEFT JOIN projects p ON p.tenant_id = t.id \
         GROUP BY t.id, t.name \
         ORDER BY t.created_at ASC",
    )
    .fetch_all(state.projects.pool())
    .await
    .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;

    let mut out = Vec::new();
    for row in rows {
        let id: String = row
            .try_get("id")
            .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
        let roots = sqlx::query_scalar(
            "SELECT root_path FROM workspace_roots WHERE tenant_id = ? ORDER BY root_path",
        )
        .bind(&id)
        .fetch_all(state.projects.pool())
        .await
        .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
        out.push(LogicalWorkspaceSummary {
            id,
            name: row
                .try_get("name")
                .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?,
            roots,
            project_count: row
                .try_get("project_count")
                .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?,
        });
    }

    Ok(Json(out))
}

async fn create_logical_workspace(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<CreateLogicalWorkspaceBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let name = validate_workspace_name(&body.name)?;
    let id = body
        .id
        .as_deref()
        .map(validate_workspace_id)
        .transpose()?
        .unwrap_or_else(|| daruma_domain::slugify_title(&name));
    let now = chrono::Utc::now().to_rfc3339();

    let mut tx = state
        .projects
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
    sqlx::query(
        "INSERT INTO tenants (id, name, status, created_at, updated_at) \
         VALUES (?, ?, 'active', ?, ?) \
         ON CONFLICT(id) DO UPDATE SET name = excluded.name, updated_at = excluded.updated_at",
    )
    .bind(&id)
    .bind(&name)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await
    .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
    if let Some(root_path) = clean_root_path(body.root_path.as_deref()) {
        upsert_workspace_root(&mut tx, &id, &root_path, &now).await?;
    }
    tx.commit()
        .await
        .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;

    Ok(Json(json!({ "id": id, "name": name })))
}

async fn move_project_to_workspace(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<MoveProjectWorkspaceBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let project_id: ProjectId = parse_id(id_str, "project id")?;
    let workspace_id = validate_workspace_id(&body.workspace_id)?;
    let now = chrono::Utc::now().to_rfc3339();

    let mut tx = state
        .projects
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
    let tenant_exists: Option<String> = sqlx::query_scalar("SELECT id FROM tenants WHERE id = ?")
        .bind(&workspace_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
    if tenant_exists.is_none() {
        return Err(ApiError::from(CoreError::not_found(format!(
            "workspace {workspace_id}"
        ))));
    }
    let changed = sqlx::query("UPDATE projects SET tenant_id = ?, updated_at = ? WHERE id = ?")
        .bind(&workspace_id)
        .bind(&now)
        .bind(project_id.to_string())
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?
        .rows_affected();
    if changed == 0 {
        return Err(ApiError::from(CoreError::not_found(format!(
            "project {project_id}"
        ))));
    }
    if let Some(root_path) = clean_root_path(body.root_path.as_deref()) {
        upsert_project_root(&mut tx, project_id, &root_path, &now).await?;
    }
    tx.commit()
        .await
        .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;

    let project = state
        .projects
        .get(project_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("project {project_id}"))))?;
    Ok(Json(project))
}

#[derive(Deserialize)]
struct CreateWorkUnitBody {
    work_unit: daruma_domain::NewWorkUnit,
}

/// `POST /v1/work-units` — create a work unit under a task (lazy
/// activation: only callers that opted into the work-unit layer use this;
/// plain tasks are untouched).
async fn create_work_unit(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<CreateWorkUnitBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskWrite)
        .map_err(ApiError::from_missing_cap)?;
    let envs = state
        .commands
        .dispatch(
            Command::CreateWorkUnit {
                work_unit: body.work_unit,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let unit = envs.iter().find_map(|e| match &e.payload {
        daruma_events::Event::WorkUnitCreated { work_unit } => Some(work_unit.clone()),
        _ => None,
    });
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "work_unit": unit }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct ListProjectWorkUnitsQuery {
    project_id: String,
    #[serde(default)]
    status: Option<String>,
}

/// `GET /v1/work-units?project_id=…[&status=…]` — the project-wide work-unit
/// queue: what's queued, who took what (Agent Operations / VIZ-5). Terminal
/// units are included unless narrowed with `status`.
async fn list_project_work_units(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ListProjectWorkUnitsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let project_id = parse_id(q.project_id, "project id")?;
    let status = q
        .status
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| {
            WorkUnitStatus::parse(s).ok_or_else(|| {
                ApiError::from(CoreError::validation(format!(
                    "invalid work unit status: {s}"
                )))
            })
        })
        .transpose()?;
    let units = state
        .work_units
        .list_by_project(project_id, status)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "work_units": units })))
}

/// `GET /v1/tasks/{id}/work-units` — full decomposition state of a task.
async fn list_task_work_units(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let task_id = parse_id(id_str, "task id")?;
    let units = state
        .work_units
        .list_by_task(task_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(units))
}

#[derive(Deserialize)]
struct WorkUnitDrainBody {
    task_id: TaskId,
    #[serde(default)]
    ttl_secs: Option<u32>,
}

/// `POST /v1/work-units/drain-next` — atomically claim the next
/// dispatchable work unit under a task and acquire its declared resource
/// leases (exclusive, P1). Concurrent callers each get a distinct unit.
///
/// Returns the dispatch briefing `{ work_unit, leases, acceptance }`, or
/// `{ work_unit: null }` when nothing is dispatchable, or
/// `{ work_unit: null, lease_conflict: {...} }` when the unit's declared
/// resources are held by another agent — the claim is reverted so the
/// lease holder (or anyone after release) can take the unit.
async fn work_unit_drain_next(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<WorkUnitDrainBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let agent_id = auth.agent_id;
    let ttl_secs = body.ttl_secs.unwrap_or(300);
    let ttl = chrono::Duration::seconds(ttl_secs as i64);

    let Some(unit) = state
        .work_units
        .try_claim_next(body.task_id, agent_id, ttl)
        .await
        .map_err(ApiError::from)?
    else {
        return Ok(Json(serde_json::json!({ "work_unit": null })));
    };

    // Atomically take the unit's declared exclusive resource leases. On
    // conflict the claim is reverted: the unit stays dispatchable for the
    // current lease holder.
    let mut leases = serde_json::Value::Null;
    if !unit.artifact_refs.is_empty() {
        let project_id = state
            .tasks
            .get(unit.task_id)
            .await
            .map_err(ApiError::from)?
            .and_then(|t| t.project_id);
        match state
            .work_leases
            .try_reserve_targets(
                agent_id,
                unit.task_id,
                project_id,
                unit.artifact_refs.clone(),
                daruma_domain::LeaseMode::Exclusive,
                ttl,
            )
            .await
            .map_err(ApiError::from)?
        {
            ReserveOutcome::Conflict {
                path,
                holder,
                holder_task,
            } => {
                state
                    .work_units
                    .revert_claim(unit.id, agent_id)
                    .await
                    .map_err(ApiError::from)?;
                return Ok(Json(serde_json::json!({
                    "work_unit": null,
                    "lease_conflict": {
                        "work_unit_id": unit.id,
                        "path": path,
                        "holder": holder,
                        "holder_task": holder_task,
                    },
                })));
            }
            ReserveOutcome::Reserved { leases: granted } => {
                leases = serde_json::json!(granted);
            }
        }
    }

    // Project the claim into the event log (audit + WS).
    let handler = state.commands.handler();
    let _ = handler
        .emit_system_event_as(
            actor_from(&auth, None),
            daruma_events::Event::WorkUnitClaimed {
                work_unit_id: unit.id,
                agent_id,
                expires_at: chrono::Utc::now() + ttl,
            },
        )
        .await;

    Ok(Json(serde_json::json!({
        "work_unit": unit,
        "leases": leases,
        "acceptance": unit.acceptance,
    })))
}

/// `GET /v1/agents/{agent_id}/capabilities` — the derived capability
/// profiles for an agent (P6). Advisory scheduling input, visible so the
/// preference is auditable.
async fn list_agent_capabilities(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(agent_id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let agent_id = parse_id(agent_id_str, "agent id")?;
    let profiles = state
        .capability_profiles
        .list_for_agent(agent_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(profiles))
}

#[derive(Deserialize)]
struct PutCapabilityBody {
    capability: String,
    score: f64,
}

/// `PUT /v1/agents/{agent_id}/capabilities` — explicit human override
/// (`source = user_set`): mining never overwrites it, the staleness cutoff
/// does not apply. User override always wins (P6 invariant).
async fn put_agent_capability(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(agent_id_str): Path<String>,
    Json(body): Json<PutCapabilityBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let agent_id = parse_id(agent_id_str, "agent id")?;
    if body.capability.trim().is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "capability must not be empty",
        )));
    }
    if !(0.0..=1.0).contains(&body.score) {
        return Err(ApiError::from(CoreError::validation(
            "score must be within 0.0..=1.0",
        )));
    }
    state
        .capability_profiles
        .upsert_user_set(
            agent_id,
            body.capability.trim(),
            body.score,
            &daruma_shared::time::now().to_rfc3339(),
        )
        .await
        .map_err(ApiError::from)?;
    Ok(Json(serde_json::json!({ "success": true })))
}

/// `DELETE /v1/agents/{agent_id}/capabilities/{capability}` — retract a
/// profile row (typically a user override; mining re-derives from future
/// evidence).
async fn delete_agent_capability(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path((agent_id_str, capability)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let agent_id = parse_id(agent_id_str, "agent id")?;
    let removed = state
        .capability_profiles
        .delete(agent_id, &capability)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(
        serde_json::json!({ "success": true, "removed": removed }),
    ))
}

#[derive(Deserialize)]
struct RequestHandoffBody {
    handoff: daruma_domain::NewHandoffContract,
}

/// `POST /v1/handoffs` — request a handoff between two work units (P5).
/// Re-requesting an existing non-accepted pair reopens the same contract.
async fn request_handoff(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<RequestHandoffBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let envs = state
        .commands
        .dispatch(
            Command::RequestHandoff {
                handoff: body.handoff,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let contract = envs.iter().find_map(|e| match &e.payload {
        daruma_events::Event::HandoffRequested { handoff } => Some(handoff.clone()),
        _ => None,
    });
    let last = envs.last();
    Ok((
        StatusCode::CREATED,
        Json(MutationResponse {
            success: true,
            event_id: last.map(|e| e.id),
            event_seq: last.map(|e| e.seq),
            data: serde_json::json!({ "handoff": contract }),
            warnings: vec![],
            client_command_id: None,
        }),
    ))
}

#[derive(Deserialize, Default)]
struct AcceptHandoffBody {
    #[serde(default)]
    notes: Option<String>,
}

/// `POST /v1/handoffs/{id}/accept` — accept an open handoff; the consuming
/// unit becomes dispatchable again.
async fn accept_handoff(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    body: Option<Json<AcceptHandoffBody>>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let handoff_id = parse_id(id_str, "handoff id")?;
    let notes = body.and_then(|Json(b)| b.notes);
    let envs = state
        .commands
        .dispatch(
            Command::AcceptHandoff { handoff_id, notes },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "handoff_id": handoff_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct RejectHandoffBody {
    reason: String,
    #[serde(default)]
    required_changes: Vec<String>,
}

/// `POST /v1/handoffs/{id}/reject` — reject an open handoff with a reason
/// and the changes required before a re-request.
async fn reject_handoff(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<RejectHandoffBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let handoff_id = parse_id(id_str, "handoff id")?;
    let envs = state
        .commands
        .dispatch(
            Command::RejectHandoff {
                handoff_id,
                reason: body.reason,
                required_changes: body.required_changes,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "handoff_id": handoff_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

/// `GET /v1/work-units/{id}/handoffs` — every handoff contract touching a
/// work unit (either side), newest first. The "handoff state visible"
/// surface: gate reasons stop being buried in comments.
async fn list_work_unit_handoffs(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(id_str, "work unit id")?;
    let contracts = state
        .handoffs
        .list_for_work_unit(id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(contracts))
}

#[derive(Deserialize, Default)]
struct CompleteWorkUnitBody {
    #[serde(default)]
    outcome: Option<String>,
    /// Follow-up units the completer suggests dispatching next (advisory).
    #[serde(default)]
    next_suggested_units: Vec<daruma_shared::WorkUnitId>,
    #[serde(default)]
    produced_artifacts: Vec<String>,
}

/// `POST /v1/work-units/{id}/complete`
async fn complete_work_unit(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    body: Option<Json<CompleteWorkUnitBody>>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_work_unit_id(&id_str)?;
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let envs = state
        .commands
        .dispatch(
            Command::CompleteWorkUnit {
                id,
                outcome: body.outcome,
                produced_artifacts: body.produced_artifacts,
                next_suggested_units: body.next_suggested_units,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "work_unit_id": id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

/// `POST /v1/work-units/{id}/release`
async fn release_work_unit(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_work_unit_id(&id_str)?;
    let envs = state
        .commands
        .dispatch(Command::ReleaseWorkUnit { id }, actor_from(&auth, None))
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "work_unit_id": id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

fn parse_work_unit_id(id_str: &str) -> Result<daruma_shared::WorkUnitId, ApiError> {
    parse_id(id_str, "work unit id")
}

#[derive(Deserialize)]
struct ResolveWorkspaceContextBody {
    /// Filesystem root the agent started in (absolute path).
    root_path: String,
    /// When true (default), an unknown root creates-or-binds a logical
    /// workspace and a default project; when false, resolve only.
    #[serde(default = "default_resolve_create")]
    create: bool,
    /// Bind the root into this existing workspace instead of deriving one.
    #[serde(default)]
    workspace_id: Option<String>,
}

fn default_resolve_create() -> bool {
    true
}

/// `POST /v1/workspace-registry/resolve` — map a filesystem root onto its
/// logical workspace + default project, creating both on first contact.
///
/// Resolution order: longest `project_roots` prefix → that project (+ its
/// workspace); else longest `workspace_roots` prefix → that workspace, with
/// a default project created and bound on demand; else (with `create`)
/// a new logical workspace named after the folder. Idempotent per root.
async fn resolve_workspace_context(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<ResolveWorkspaceContextBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let root = body.root_path.trim().trim_end_matches('/').to_string();
    if root.is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "root_path must not be empty",
        )));
    }
    let inside = |path: &str, base: &str| -> bool {
        path == base
            || path
                .strip_prefix(base)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    let pool = state.projects.pool();

    // 1. Longest project_roots prefix wins.
    let project_rows = sqlx::query("SELECT project_id, root_path FROM project_roots")
        .fetch_all(pool)
        .await
        .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
    let mut best: Option<(usize, String)> = None;
    for row in &project_rows {
        let pr: String = row
            .try_get("root_path")
            .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
        let base = pr.trim_end_matches('/');
        if inside(&root, base) && best.as_ref().is_none_or(|(len, _)| base.len() > *len) {
            let pid: String = row
                .try_get("project_id")
                .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
            best = Some((base.len(), pid));
        }
    }
    if let Some((_, project_id)) = best {
        let tenant: Option<String> =
            sqlx::query_scalar("SELECT tenant_id FROM projects WHERE id = ?")
                .bind(&project_id)
                .fetch_optional(pool)
                .await
                .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
        // DB stores display-prefixed ids; the JSON API serializes plain.
        let project_id = project_id.parse::<ProjectId>().map_err(|e| {
            ApiError::from(CoreError::storage(format!("bad project_roots id: {e}")))
        })?;
        return Ok(Json(json!({
            "resolved": true,
            "workspace_id": tenant,
            "project_id": project_id,
            "created_workspace": false,
            "created_project": false,
        })));
    }

    // 2. Longest workspace_roots prefix → existing logical workspace.
    let ws_rows = sqlx::query("SELECT tenant_id, root_path FROM workspace_roots")
        .fetch_all(pool)
        .await
        .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
    let mut ws_best: Option<(usize, String)> = None;
    for row in &ws_rows {
        let wr: String = row
            .try_get("root_path")
            .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
        let base = wr.trim_end_matches('/');
        if inside(&root, base) && ws_best.as_ref().is_none_or(|(len, _)| base.len() > *len) {
            let tid: String = row
                .try_get("tenant_id")
                .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
            ws_best = Some((base.len(), tid));
        }
    }
    let explicit_ws = body
        .workspace_id
        .as_deref()
        .map(validate_workspace_id)
        .transpose()?;
    let mut created_workspace = false;
    let had_explicit_ws = explicit_ws.is_some();
    let workspace_id = match explicit_ws.or(ws_best.map(|(_, t)| t)) {
        Some(t) => {
            let exists: Option<String> = sqlx::query_scalar("SELECT id FROM tenants WHERE id = ?")
                .bind(&t)
                .fetch_optional(pool)
                .await
                .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
            if exists.is_none() {
                return Err(ApiError::from(CoreError::not_found(format!(
                    "workspace {t}"
                ))));
            }
            t
        }
        None => {
            if !body.create {
                return Ok(Json(json!({ "resolved": false })));
            }
            let name = std::path::Path::new(&root)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("workspace")
                .to_string();
            let id = daruma_domain::slugify_title(&name);
            let id = validate_workspace_id(&id)?;
            let now = chrono::Utc::now().to_rfc3339();
            sqlx::query(
                "INSERT INTO tenants (id, name, status, created_at, updated_at) \
                 VALUES (?, ?, 'active', ?, ?) ON CONFLICT(id) DO NOTHING",
            )
            .bind(&id)
            .bind(&name)
            .bind(&now)
            .bind(&now)
            .execute(pool)
            .await
            .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
            created_workspace = true;
            id
        }
    };
    if !body.create {
        return Ok(Json(json!({
            "resolved": true,
            "workspace_id": workspace_id,
            "project_id": Value::Null,
            "created_workspace": false,
            "created_project": false,
        })));
    }

    // Bind the workspace root (idempotent) and create the default project.
    let now = chrono::Utc::now().to_rfc3339();
    {
        let mut tx = pool
            .begin()
            .await
            .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
        if created_workspace || had_explicit_ws {
            upsert_workspace_root(&mut tx, &workspace_id, &root, &now).await?;
        }
        tx.commit()
            .await
            .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
    }

    let title = std::path::Path::new(&root)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project")
        .to_string();
    let envs = state
        .commands
        .dispatch(
            Command::CreateProject {
                title: title.clone(),
                description: Some(format!("Auto-created for workspace root {root}")),
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let project_id = envs
        .iter()
        .find_map(|e| match &e.payload {
            daruma_events::Event::ProjectCreated { project } => Some(project.id),
            _ => None,
        })
        .ok_or_else(|| ApiError::from(CoreError::storage("project_created event missing")))?;

    let mut tx = pool
        .begin()
        .await
        .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
    sqlx::query("UPDATE projects SET tenant_id = ?, updated_at = ? WHERE id = ?")
        .bind(&workspace_id)
        .bind(&now)
        .bind(project_id.to_string())
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
    upsert_project_root(&mut tx, project_id, &root, &now).await?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;

    Ok(Json(json!({
        "resolved": true,
        "workspace_id": workspace_id,
        "project_id": project_id,
        "created_workspace": created_workspace,
        "created_project": true,
    })))
}

/// `GET /v1/projects/{id}/settings` — per-project settings (auto-append
/// toggles, ON by default including for pre-migration projects).
async fn get_project_settings(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectRead)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_project_id(&id_str)?;
    state
        .projects
        .get(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("project {id}"))))?;
    Ok(Json(project_settings_json(&state, id).await?))
}

/// Current settings body shared by GET and PATCH: `intake_source` is `null`
/// when the project has no plan-source policy (behaves as `warn`); `audit`
/// is `null` when the project has no audit thresholds (engine defaults).
async fn project_settings_json(state: &AppState, id: ProjectId) -> Result<Value, ApiError> {
    let auto_append = state
        .project_settings
        .auto_append(id)
        .await
        .map_err(ApiError::from)?;
    let mut body = json!({ "auto_append": auto_append });
    // A policy this server cannot read (e.g. written by a newer version) is
    // reported, not a 500: intake treats it as `warn` meanwhile.
    match state.project_settings.intake_source(id).await {
        Ok(intake_source) => body["intake_source"] = json!(intake_source),
        Err(CoreError::Serde(e)) => {
            body["intake_source"] = Value::Null;
            body["intake_source_error"] = json!(e);
        }
        Err(e) => return Err(ApiError::from(e)),
    }
    // Same for an audit value that is not JSON (written around the API).
    match state.project_settings.audit(id).await {
        Ok(audit) => body["audit"] = json!(audit),
        Err(CoreError::Serde(e)) => {
            body["audit"] = Value::Null;
            body["audit_error"] = json!(e);
        }
        Err(e) => return Err(ApiError::from(e)),
    }
    body["attestation"] = attestation::public_policy(state, id).await?;
    Ok(body)
}

#[derive(Deserialize)]
struct ProjectSettingsPatchBody {
    #[serde(default, deserialize_with = "daruma_domain::deserialize_double_option")]
    attestation: Option<Option<attestation::Policy>>,
    #[serde(default)]
    auto_append: daruma_domain::AutoAppendPatch,
    #[serde(default, deserialize_with = "daruma_domain::deserialize_double_option")]
    intake_source: Option<Option<daruma_domain::IntakeSourcePolicy>>,
    #[serde(default, deserialize_with = "daruma_domain::deserialize_double_option")]
    audit: Option<Option<Value>>,
}

/// In-process authorization for this one project's settings PATCH from a hosted admin session.
#[derive(Clone, Copy)]
pub struct HostedAttestationWrite {
    pub project: ProjectId,
}

/// `PATCH /v1/projects/{id}/settings` — partial update of the auto-append
/// toggles, the `intake_source` policy and/or the `audit` thresholds object
/// (`null` removes either; an object replaces it whole),
/// dispatched through the command bus (event-sourced).
async fn patch_project_settings(
    auth: axum::Extension<AuthContext>,
    hosted: Option<axum::Extension<HostedAttestationWrite>>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<ProjectSettingsPatchBody>,
) -> Result<impl IntoResponse, ApiError> {
    let id = parse_project_id(&id_str)?;
    if let Some(policy) = body.attestation {
        if !hosted.is_some_and(|grant| grant.project == id) {
            auth.require(Capability::TokenWrite)
                .map_err(ApiError::from_missing_cap)?;
        }
        if body.intake_source.is_some()
            || body.audit.is_some()
            || body.auto_append.interview.is_some()
            || body.auto_append.human_log.is_some()
        {
            return Err(
                CoreError::validation("write attestation policy in a separate PATCH").into(),
            );
        }
        attestation::set_policy(&state, id, policy).await?;
        return Ok(Json(MutationResponse {
            success: true,
            event_id: None,
            event_seq: None,
            data: project_settings_json(&state, id).await?,
            warnings: vec![],
            client_command_id: None,
        }));
    }
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let envs = state
        .commands
        .dispatch(
            Command::UpdateProjectSettings {
                project_id: id,
                auto_append: body.auto_append,
                intake_source: body.intake_source,
                audit: body.audit,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: project_settings_json(&state, id).await?,
        warnings: vec![],
        client_command_id: None,
    }))
}

fn parse_project_id(id_str: &str) -> Result<ProjectId, ApiError> {
    parse_id(id_str, "project id")
}

// ── Repo scope bindings (migration 0046) ────────────────────────────────────

/// `GET /v1/repo-scopes` — every configured `scope_path → project_id`
/// binding, used by MCP clients to resolve a repo's default project.
async fn list_repo_scopes(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectRead)
        .map_err(ApiError::from_missing_cap)?;
    let scopes = state
        .repo_scopes
        .list_with_remotes()
        .await
        .map_err(ApiError::from)?;
    let items = scopes
        .into_iter()
        .filter(|(_, id, _)| {
            id.parse()
                .is_ok_and(|id| auth.scope.projects.allows(Some(id)))
        })
        .map(|(scope_path, project_id, remote)| {
            let mut item = json!({ "scope_path": scope_path, "project_id": project_id });
            if let Some(key) = remote {
                item["remote_key"] = json!(key);
            }
            item
        })
        .collect::<Vec<_>>();
    Ok(Json(Value::Array(items)))
}

#[derive(Deserialize)]
struct RepoScopeBody {
    remote_url: Option<String>,
    scope_path: String,
    /// `null` (or empty) removes the binding.
    project_id: Option<String>,
}

/// `PUT /v1/repo-scopes` — upsert a binding, or remove it with
/// `project_id: null`. Paths are stored with the trailing slash trimmed to
/// match the MCP client's prefix matching.
async fn put_repo_scope(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<RepoScopeBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let scope_path = normalized_scope_path(&body.scope_path)?;
    let key = body
        .remote_url
        .as_deref()
        .map(|raw| {
            daruma_shared::scope_path::remote_key(raw)
                .ok_or_else(|| ApiError::from(CoreError::validation("unsupported Git remote URL")))
        })
        .transpose()?;
    match body.project_id.as_deref().filter(|p| !p.trim().is_empty()) {
        Some(project_id) => {
            let id = parse_project_id(project_id)?;
            state
                .projects
                .get(id)
                .await
                .map_err(ApiError::from)?
                .ok_or_else(|| ApiError::from(CoreError::not_found(format!("project {id}"))))?;
            state
                .repo_scopes
                .set_remote(&scope_path, project_id, key.as_deref())
                .await
                .map_err(ApiError::from)?;
            let mut reply = json!({ "scope_path": scope_path, "project_id": project_id });
            if let Some(key) = key {
                reply["remote_key"] = json!(key);
            }
            Ok(Json(reply))
        }
        None => {
            state
                .repo_scopes
                .remove(&scope_path)
                .await
                .map_err(ApiError::from)?;
            Ok(Json(
                json!({ "scope_path": scope_path, "project_id": Value::Null }),
            ))
        }
    }
}

/// Serializes concurrent auto-provisions so two first-touch calls for the same
/// new repo can't each create a project. ponytail: one global lock — provision
/// is a rare first-touch event; shard by scope_path only if it ever contends.
static PROVISION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Deserialize)]
struct ProvisionBody {
    scope_path: String,
}

/// Canonical storage key for a client-supplied repo path. Clients run on any
/// OS, so `c:\Repos\app`, `C:/Repos/app` and `C:/Repos/app/` must all land on
/// the same `repo_scopes` row instead of provisioning three projects.
fn normalized_scope_path(raw: &str) -> Result<String, ApiError> {
    let scope_path = daruma_shared::normalize_scope_path(raw);
    if raw.trim().is_empty() || scope_path == "/" {
        return Err(ApiError::from(CoreError::validation(
            "`scope_path` must be a non-empty path".to_string(),
        )));
    }
    Ok(scope_path)
}

/// `POST /v1/repo-scopes/provision` — resolve-or-provision the default project
/// for an exact `scope_path`. Called by the MCP client only after its own
/// longest-prefix resolution found no binding, so an existing exact binding
/// here means a concurrent provision already won.
///
/// * existing binding → `{ project_id, provisioned: false }`
/// * flag off (default) → `{ project_id: null, provisioned: false }` (the
///   client falls back to its usual "no scope configured" error)
/// * flag on + unbound → create a daruma project (title = basename(scope_path)),
///   bind it, return `{ project_id, provisioned: true }`
async fn provision_repo_scope(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<ProvisionBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let scope_path = normalized_scope_path(&body.scope_path)?;

    if let Some(project_id) = state
        .repo_scopes
        .get(&scope_path)
        .await
        .map_err(ApiError::from)?
    {
        return Ok(Json(
            json!({ "scope_path": scope_path, "project_id": project_id, "provisioned": false }),
        ));
    }
    if !state.auto_provision_repo_project {
        return Ok(Json(
            json!({ "scope_path": scope_path, "project_id": Value::Null, "provisioned": false }),
        ));
    }

    let _guard = PROVISION_LOCK.lock().await;
    // Re-check under the lock: a racing call may have provisioned already.
    if let Some(project_id) = state
        .repo_scopes
        .get(&scope_path)
        .await
        .map_err(ApiError::from)?
    {
        return Ok(Json(
            json!({ "scope_path": scope_path, "project_id": project_id, "provisioned": false }),
        ));
    }

    let title = std::path::Path::new(&scope_path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("project")
        .to_string();
    let envs = state
        .commands
        .dispatch(
            Command::CreateProject {
                title,
                description: Some(format!("Auto-provisioned for repo scope {scope_path}")),
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let project_id = envs
        .iter()
        .find_map(|e| match &e.payload {
            daruma_events::Event::ProjectCreated { project } => Some(project.id),
            _ => None,
        })
        .ok_or_else(|| ApiError::from(CoreError::storage("project_created event missing")))?;
    // Store the plain (JSON) id form — `repo_scopes` mirrors what the MCP
    // client sends via `PUT /v1/repo-scopes`, not the `prj_`-prefixed Display.
    let project_id = project_id.as_uuid().to_string();
    state
        .repo_scopes
        .set(&scope_path, &project_id)
        .await
        .map_err(ApiError::from)?;

    Ok(Json(json!({
        "scope_path": scope_path,
        "project_id": project_id,
        "provisioned": true,
    })))
}

// ── Lifecycle rules (docs/LIFECYCLE_RULES_SPEC.md §4) ───────────────────────────

/// Scope selector for listing rules. No params = tenant scope; otherwise the
/// most specific of project/plan/task wins. Mirrors the spec's nested-path
/// design as flat query params (Command-based, event-sourced under the hood).
#[derive(Deserialize)]
struct RuleScopeQuery {
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    plan_id: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
}

impl RuleScopeQuery {
    fn into_scope(self) -> Result<daruma_domain::RuleScope, ApiError> {
        use daruma_domain::RuleScope;
        if let Some(t) = self.task_id {
            Ok(RuleScope::Task {
                id: t
                    .parse()
                    .map_err(|_| ApiError::from(CoreError::validation("invalid task id")))?,
            })
        } else if let Some(p) = self.plan_id {
            Ok(RuleScope::Plan {
                id: p
                    .parse()
                    .map_err(|_| ApiError::from(CoreError::validation("invalid plan id")))?,
            })
        } else if let Some(p) = self.project_id {
            Ok(RuleScope::Project {
                id: parse_project_id(&p)?,
            })
        } else {
            Ok(RuleScope::Tenant)
        }
    }
}

/// `GET /v1/rules` — list rules defined at a scope (tenant by default; pass
/// `project_id` / `plan_id` / `task_id` for a narrower scope).
async fn list_rules(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<RuleScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectRead)
        .map_err(ApiError::from_missing_cap)?;
    let scope = q.into_scope()?;
    let rules = state
        .rules
        .list_for_scope(&scope)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "rules": rules })))
}

/// `GET /v1/rules/{id}` — fetch a single rule.
async fn get_rule(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectRead)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_rule_id(&id_str)?;
    let rule = state
        .rules
        .get(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("rule {id}"))))?;
    Ok(Json(json!({ "rule": rule })))
}

#[derive(Deserialize)]
struct CreateRuleBody {
    rule: daruma_domain::NewRule,
}

/// `POST /v1/rules` — create a rule (event-sourced via the command bus).
async fn create_rule(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<CreateRuleBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let envs = state
        .commands
        .dispatch(
            Command::CreateRule { rule: body.rule },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let rule = match envs.last().map(|e| &e.payload) {
        Some(Event::RuleCreated { rule }) => Some(rule.clone()),
        _ => None,
    };
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: json!({ "rule": rule }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct PatchRuleBody {
    #[serde(default, flatten)]
    patch: daruma_domain::RulePatch,
}

/// `PATCH /v1/rules/{id}` — partial update.
async fn patch_rule(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<PatchRuleBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_rule_id(&id_str)?;
    let envs = state
        .commands
        .dispatch(
            Command::UpdateRule {
                id,
                patch: body.patch,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let rule = state.rules.get(id).await.map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: json!({ "rule": rule }),
        warnings: vec![],
        client_command_id: None,
    }))
}

/// `DELETE /v1/rules/{id}` — permanently remove a rule from the active
/// projection. Its event history remains available for audit and replay.
async fn delete_rule(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_rule_id(&id_str)?;
    let envs = state
        .commands
        .dispatch(Command::DeleteRule { id }, actor_from(&auth, None))
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: json!({ "deleted": id.to_string() }),
        warnings: vec![],
        client_command_id: None,
    }))
}

fn parse_rule_id(id_str: &str) -> Result<RuleId, ApiError> {
    parse_id(id_str, "rule id")
}

// ── Evidence registry (OSS task 019eb65a-3185; spec §1.3) ───────────────────────

/// Query for listing evidence: scope selector plus `include_superseded`.
#[derive(Deserialize)]
struct EvidenceListQuery {
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    plan_id: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    include_superseded: bool,
}

/// `GET /v1/evidence` — list evidence at a scope (tenant by default).
async fn list_evidence(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<EvidenceListQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectRead)
        .map_err(ApiError::from_missing_cap)?;
    let scope = RuleScopeQuery {
        project_id: q.project_id,
        plan_id: q.plan_id,
        task_id: q.task_id,
    }
    .into_scope()?;
    let evidence = state
        .evidence
        .list_for_scope(&scope, q.include_superseded)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "evidence": evidence })))
}

/// `GET /v1/evidence/{id}` — fetch a single evidence record.
async fn get_evidence(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectRead)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(id_str, "evidence id")?;
    let evidence = state
        .evidence
        .get(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("evidence {id}"))))?;
    Ok(Json(json!({ "evidence": evidence })))
}

// ── Artifact Registry (P4) — read-only HTTP surface ─────────────────────────────
//
// Wraps the already-built `ArtifactRepo` projection (migration 0036). Two
// derived fields are computed in the presentation layer and are NOT stored
// columns:
//   * `kind`  — the URI scheme (`artifact` / `file` / `contract` / `env`),
//     derived from the `artifact://…` prefix.
//   * `current_holder_agent_id` — a best-effort join against the *active*
//     `work_leases` whose `target_uri` matches the artifact `uri`. This is the
//     transient lease holder, intentionally decoupled from the durable
//     `owner_agent_id` (outcome owner). `null` when no live lease targets it.

/// Derive an artifact's `kind` from its URI scheme (`artifact://api/x` → `artifact`).
fn artifact_kind(uri: &str) -> &str {
    uri.split_once("://")
        .map(|(scheme, _)| scheme)
        .unwrap_or("")
}

/// Query for `GET /v1/artifacts`. `project_id`/`task_id`/`status` are pushed
/// into the SQL filter; `kind` is a derived post-filter applied in-handler.
#[derive(Deserialize)]
struct ArtifactListQuery {
    #[serde(default)]
    metadata_only: bool,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    /// Include deprecated artifacts when no `status` is given (ADR-0019).
    #[serde(default)]
    include_superseded: bool,
}

/// `GET /v1/artifacts` — list artifacts with derived `kind` and current lease holder.
/// Deprecated artifacts are hidden unless `include_superseded=true` or `status=deprecated`.
async fn list_artifacts(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ArtifactListQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectRead)
        .map_err(ApiError::from_missing_cap)?;

    let project_id = match q.project_id.as_deref().filter(|s| !s.is_empty()) {
        Some(raw) => Some(parse_id(raw, "project id")?),
        None => None,
    };
    let task_id = match q.task_id.as_deref().filter(|s| !s.is_empty()) {
        Some(raw) => Some(parse_id(raw, "task id")?),
        None => None,
    };
    let status = match q.status.as_deref().filter(|s| !s.is_empty()) {
        Some(raw) => Some(ArtifactStatus::parse(raw).ok_or_else(|| {
            ApiError::from(CoreError::validation(format!(
                "invalid artifact status: {raw}"
            )))
        })?),
        None => None,
    };

    let artifacts = state
        .artifacts
        .list_content(
            project_id,
            task_id,
            status,
            q.include_superseded,
            q.metadata_only,
        )
        .await
        .map_err(ApiError::from)?;

    // Best-effort map of active lease target_uri → holder agent id.
    let leases = state
        .work_leases
        .list_active(project_id)
        .await
        .map_err(ApiError::from)?;
    let mut holders: std::collections::HashMap<String, AgentId> = std::collections::HashMap::new();
    for lease in leases {
        if let Some(uri) = lease.target_uri {
            holders.entry(uri).or_insert(lease.agent_id);
        }
    }

    let kind_filter = q.kind.as_deref().filter(|s| !s.is_empty());
    let items: Vec<Value> = artifacts
        .into_iter()
        .filter(|a| kind_filter.map_or(true, |k| artifact_kind(&a.uri) == k))
        .map(|a| {
            let kind = artifact_kind(&a.uri).to_string();
            let current_holder = holders.get(&a.uri).copied();
            json!({
                "id": a.id,
                "uri": a.uri,
                "owner_link": a.owner_link,
                "content_state": a.content_state,
                "kind": kind,
                "title": a.title,
                "description": a.description,
                "status": a.status.as_str(),
                "owner_agent_id": a.owner_agent_id,
                "current_holder_agent_id": current_holder,
                "version": a.version,
                "project_id": a.project_id,
                "task_id": a.task_id,
                "role_artifact": a.role_artifact,
                "created_at": a.created_at,
                "updated_at": a.updated_at,
            })
        })
        .collect();

    Ok(Json(json!({ "artifacts": items })))
}

/// Query for `GET /v1/role-artifacts` (ADR-0011 п.3). `task_id` is required;
/// `kind` here is the role-artifact kind, not the URI scheme of
/// `GET /v1/artifacts`.
#[derive(Deserialize)]
struct RoleArtifactListQuery {
    #[serde(default)]
    metadata_only: bool,
    task_id: String,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    status: Option<String>,
}

/// `GET /v1/role-artifacts` — role artifacts of one task, e.g. all
/// `kind=patch status=proposed`, ordered by (role, kind, generation).
async fn list_role_artifacts(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<RoleArtifactListQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectRead)
        .map_err(ApiError::from_missing_cap)?;
    let task_id = parse_id(q.task_id.as_str(), "task id")?;
    let status = match q.status.as_deref().filter(|s| !s.is_empty()) {
        Some(raw) => Some(RoleArtifactStatus::parse(raw).ok_or_else(|| {
            ApiError::from(CoreError::validation(format!(
                "invalid role artifact status: {raw}"
            )))
        })?),
        None => None,
    };
    let artifacts = state
        .artifacts
        .list_roles(
            task_id,
            q.role.as_deref().filter(|s| !s.is_empty()),
            q.kind.as_deref().filter(|s| !s.is_empty()),
            status,
            q.metadata_only,
        )
        .await
        .map_err(ApiError::from)?;
    let items: Vec<Value> = artifacts
        .into_iter()
        .filter_map(|a| {
            let r = a.role_artifact?;
            Some(json!({
                "id": a.id,
                "uri": a.uri,
                "owner_link": a.owner_link,
                "content_state": a.content_state,
                "title": a.title,
                "task_id": a.task_id,
                "project_id": a.project_id,
                "role": r.role,
                "kind": r.kind,
                "generation": r.generation,
                "status": r.status.as_str(),
                "payload": r.payload,
                "created_at": a.created_at,
                "updated_at": a.updated_at,
            }))
        })
        .collect();
    Ok(Json(json!({ "artifacts": items })))
}

#[derive(Deserialize)]
struct ProposeRoleArtifactBody {
    task_id: TaskId,
    role: String,
    kind: String,
    #[serde(default)]
    payload: Value,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    supersedes: Option<ArtifactId>,
}

/// `POST /v1/role-artifacts` — record a role's structured result as a
/// `proposed` registry artifact with the next generation of
/// (task, role, kind).
async fn propose_role_artifact(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<ProposeRoleArtifactBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let envs = state
        .commands
        .dispatch(
            Command::ProposeRoleArtifact {
                task_id: body.task_id,
                role: body.role,
                kind: body.kind,
                payload: body.payload,
                title: body.title,
                supersedes: body.supersedes,
                artifact_id: None,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let artifact = envs.iter().find_map(|e| match &e.payload {
        Event::ArtifactRegistered { artifact } => Some(artifact.clone()),
        _ => None,
    });
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: json!({ "artifact": artifact }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct SetRoleArtifactStatusBody {
    status: RoleArtifactStatus,
}

/// `POST /v1/artifacts/{id}/role-status` — move a role artifact out of
/// `proposed` (`applied` / `rejected` / `superseded`). Other transitions are
/// rejected with 409; repeating the current status is a no-op.
async fn set_role_artifact_status(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<SetRoleArtifactStatusBody>,
) -> Result<impl IntoResponse, ApiError> {
    let artifact_id = parse_id(id_str, "artifact id")?;
    dispatch_artifact_mutation(
        &auth,
        &state,
        Command::SetRoleArtifactStatus {
            artifact_id,
            to: body.status,
        },
        json!({ "artifact_id": artifact_id, "status": body.status.as_str() }),
    )
    .await
}

#[derive(Deserialize)]
struct ApplyDraftPatchBody {
    /// Path of the file the builder is about to change.
    path: String,
    /// Current content of that file, read right before applying.
    content: String,
    /// Revalidate only: return the outcome without touching `role_status`.
    #[serde(default)]
    dry_run: bool,
}

/// `POST /v1/artifacts/{id}/apply-patch` — builder-side revalidation of a
/// proposed `kind=patch` role artifact (ADR-0011 п.6). The anchor is checked
/// against the content the builder sends; on an exact unique match the
/// response carries the patched content and the artifact becomes `applied`,
/// otherwise the outcome is `regenerate` with the reason, no content is
/// returned and the artifact becomes `rejected`. No fuzzy application.
async fn apply_draft_patch(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<ApplyDraftPatchBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let artifact_id: ArtifactId = parse_id(id_str, "artifact id")?;
    let artifact = state
        .artifacts
        .get(artifact_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("artifact {artifact_id}"))))?;
    let Some(role) = artifact.role_artifact else {
        return Err(ApiError::from(CoreError::validation(format!(
            "artifact {artifact_id} is not a role artifact"
        ))));
    };
    if role.kind != DRAFT_PATCH_KIND {
        return Err(ApiError::from(CoreError::validation(format!(
            "role artifact {artifact_id} has kind {}, expected {DRAFT_PATCH_KIND}",
            role.kind
        ))));
    }
    if role.status != RoleArtifactStatus::Proposed {
        return Err(ApiError::from(CoreError::conflict(format!(
            "role artifact {artifact_id} is {}, only proposed can be applied",
            role.status.as_str()
        ))));
    }
    let outcome = DraftPatch::from_payload(&role.payload)
        .and_then(|patch| patch.apply(&body.path, &body.content));
    // A caller pointing at the wrong file is a request error, not a verdict
    // on the draft: the artifact stays proposed.
    if let Err(AnchorMismatch::PathMismatch { expected, actual }) = &outcome {
        return Err(ApiError::from(CoreError::validation(format!(
            "draft patch targets {expected}, not {actual}"
        ))));
    }
    let to = if outcome.is_ok() {
        RoleArtifactStatus::Applied
    } else {
        RoleArtifactStatus::Rejected
    };
    let mut data = match &outcome {
        Ok(content) => json!({"outcome": "applied", "content": content}),
        Err(mismatch) => json!({
            "outcome": "regenerate",
            "reason": mismatch.code(),
            "mismatch": mismatch,
        }),
    };
    data["artifact_id"] = json!(artifact_id);
    data["dry_run"] = json!(body.dry_run);
    if body.dry_run {
        data["role_status"] = json!(RoleArtifactStatus::Proposed.as_str());
        return Ok(Json(MutationResponse {
            success: true,
            event_id: None,
            event_seq: None,
            data,
            warnings: vec![],
            client_command_id: None,
        }));
    }
    data["role_status"] = json!(to.as_str());
    dispatch_artifact_mutation(
        &auth,
        &state,
        Command::SetRoleArtifactStatus { artifact_id, to },
        data,
    )
    .await
}

/// `POST /v1/artifacts` — register a new artifact (event-sourced via the
/// command bus). The body is a bare `NewArtifact` (`{"uri", "title",
/// "description"?, "task_id"?, "project_id"?}`) — NOT wrapped — matching the
/// `daruma_artifact_register` MCP tool's wire format.
async fn register_artifact(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<NewArtifact>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let envs = state
        .commands
        .dispatch(
            Command::RegisterArtifact { artifact: body },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let artifact = match envs.iter().find_map(|e| match &e.payload {
        Event::ArtifactRegistered { artifact } => Some(artifact.id),
        _ => None,
    }) {
        Some(id) => state.artifacts.get(id).await?,
        None => None,
    };
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: json!({ "artifact": artifact }),
        warnings: vec![],
        client_command_id: None,
    }))
}

async fn dispatch_artifact_mutation(
    auth: &AuthContext,
    state: &AppState,
    command: Command,
    data: Value,
) -> Result<Json<MutationResponse>, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let envs = state
        .commands
        .dispatch(command, actor_from(auth, None))
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|event| event.id),
        event_seq: last.map(|event| event.seq),
        data,
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct UpdateArtifactBody {
    title: Option<String>,
    description: Option<String>,
}

/// `POST /v1/artifacts/{id}/update` — update mutable artifact metadata.
async fn update_artifact(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<UpdateArtifactBody>,
) -> Result<impl IntoResponse, ApiError> {
    let artifact_id = parse_id(id_str, "artifact id")?;
    dispatch_artifact_mutation(
        &auth,
        &state,
        Command::UpdateArtifact {
            artifact_id,
            title: body.title,
            description: body.description,
        },
        json!({ "artifact_id": artifact_id }),
    )
    .await
}

#[derive(Deserialize)]
struct CommitArtifactWriteBody {
    fencing_token: i64,
    version: Option<String>,
}

/// `POST /v1/artifacts/{id}/commit-write` — commit a write guarded by the
/// authenticated agent's live artifact lease.
async fn commit_artifact_write(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<CommitArtifactWriteBody>,
) -> Result<impl IntoResponse, ApiError> {
    let artifact_id = parse_id(id_str, "artifact id")?;
    dispatch_artifact_mutation(
        &auth,
        &state,
        Command::CommitArtifactWrite {
            artifact_id,
            agent_id: auth.agent_id,
            fencing_token: body.fencing_token,
            version: body.version,
        },
        json!({ "artifact_id": artifact_id }),
    )
    .await
}

#[derive(Deserialize)]
struct DeprecateArtifactBody {
    #[serde(default)]
    reason: Option<String>,
}

/// `POST /v1/artifacts/{id}/deprecate` — soft-deprecate an artifact. Body
/// `{reason}` is required unless an incoming `supersedes` relation exists.
async fn deprecate_artifact(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    body: Option<Json<DeprecateArtifactBody>>,
) -> Result<impl IntoResponse, ApiError> {
    let artifact_id = parse_id(id_str, "artifact id")?;
    let reason = body.and_then(|Json(body)| body.reason);
    dispatch_artifact_mutation(
        &auth,
        &state,
        Command::DeprecateArtifact {
            artifact_id,
            reason,
        },
        json!({ "artifact_id": artifact_id }),
    )
    .await
}

#[derive(Deserialize)]
struct ArtifactRelationBody {
    from: ArtifactId,
    to: ArtifactId,
    kind: ArtifactRelationKind,
}

/// `POST /v1/artifact-relations` — add a typed artifact relation.
async fn add_artifact_relation(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<ArtifactRelationBody>,
) -> Result<impl IntoResponse, ApiError> {
    dispatch_artifact_mutation(
        &auth,
        &state,
        Command::AddArtifactRelation {
            from: body.from,
            to: body.to,
            kind: body.kind,
        },
        json!({ "from": body.from, "to": body.to, "kind": body.kind }),
    )
    .await
}

/// `POST /v1/artifact-relations/remove` — remove a typed artifact relation.
async fn remove_artifact_relation(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<ArtifactRelationBody>,
) -> Result<impl IntoResponse, ApiError> {
    dispatch_artifact_mutation(
        &auth,
        &state,
        Command::RemoveArtifactRelation {
            from: body.from,
            to: body.to,
            kind: body.kind,
        },
        json!({ "from": body.from, "to": body.to, "kind": body.kind }),
    )
    .await
}

#[derive(Deserialize)]
struct SetArtifactStatusBody {
    status: ArtifactStatus,
}

/// `POST /v1/artifacts/{id}/status` — transition an artifact into a different
/// lifecycle status (`pending` / `active` / `committed` / `deprecated`). Emits
/// `ArtifactStatusChanged`; a no-op when already in the requested status.
async fn set_artifact_status(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<SetArtifactStatusBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let artifact_id = parse_id(id_str, "artifact id")?;
    let envs = state
        .commands
        .dispatch(
            Command::ChangeArtifactStatus {
                artifact_id,
                to: body.status,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: json!({ "artifact_id": artifact_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

/// Query for `GET /v1/artifacts/{id}/impact`.
#[derive(Deserialize)]
struct ArtifactImpactQuery {
    limit: Option<u32>,
}

/// `GET /v1/artifacts/{id}/impact` — downstream impact neighborhood for an
/// artifact. Thin wrapper over the shared WorkspaceGraph `impact` traversal:
/// unlike the raw `/v1/workspacegraph/impact` route, this 404s on an unknown
/// artifact id instead of returning an empty graph.
async fn artifact_impact(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Query(q): Query<ArtifactImpactQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;

    let id = id_str
        .parse::<ArtifactId>()
        .map_err(|_| ApiError::from(CoreError::not_found(format!("artifact {id_str}"))))?;
    // Confirm the artifact exists so an unknown id is a clean 404 rather than
    // an empty neighborhood from the generic graph route.
    if state
        .artifacts
        .get(id)
        .await
        .map_err(ApiError::from)?
        .is_none()
    {
        return Err(ApiError::from(CoreError::not_found(format!(
            "artifact {id}"
        ))));
    }

    let _graph_guard = state
        .current_workspace_graph()
        .await
        .map_err(ApiError::from)?;
    let node_id = format!("artifact:{id}");
    let limit = q.limit.unwrap_or(20).clamp(1, 200);
    let neighborhood = state
        .workspace_graph
        .impact(&node_id, limit)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(neighborhood))
}

#[derive(Deserialize)]
struct RecordEvidenceBody {
    evidence: daruma_domain::NewEvidence,
}

/// `POST /v1/evidence` — record evidence (event-sourced via the command bus).
async fn record_evidence(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<RecordEvidenceBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let evidence_task = body.evidence.task_id.or(match body.evidence.scope {
        daruma_domain::RuleScope::Task { id } => Some(id),
        _ => None,
    });
    let envs = state
        .commands
        .dispatch_authenticated(
            Command::RecordEvidence {
                evidence: body.evidence,
            },
            auth.actor(),
            auth.agent_id,
            auth.scope.capabilities.has(Capability::Admin),
        )
        .await
        .map_err(ApiError::from)?;
    let evidence = envs.iter().find_map(|e| match &e.payload {
        Event::EvidenceRecorded { evidence } => Some(evidence.clone()),
        _ => None,
    });
    let warnings = match evidence_task {
        Some(task_id) => start_task_implicitly(&state, &auth, task_id).await,
        None => Vec::new(),
    };
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: json!({ "evidence": evidence }),
        warnings,
        client_command_id: None,
    }))
}

// ── Audit primitives ────────────────────────────────────────────────────────

/// Parse a `FindingSeverity` from a query/body string, or a 400.
fn parse_severity(s: &str) -> Result<daruma_domain::FindingSeverity, ApiError> {
    daruma_domain::FindingSeverity::parse_str(s)
        .ok_or_else(|| ApiError::from(CoreError::validation(format!("invalid severity: {s}"))))
}

/// Parse a `FindingStatus` from a query/body string, or a 400.
fn parse_finding_status(s: &str) -> Result<daruma_domain::FindingStatus, ApiError> {
    daruma_domain::FindingStatus::parse_str(s)
        .ok_or_else(|| ApiError::from(CoreError::validation(format!("invalid status: {s}"))))
}

#[derive(Deserialize)]
struct FindingListQuery {
    #[serde(default)]
    project_id: Option<String>,
    /// `workspace` lists workspace-scope findings (`project_id = null`);
    /// requires `project_id` to be absent.
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    severity: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    status: Option<String>,
}

/// `GET /v1/audit/findings?project_id=&severity=&category=&status=` — list
/// findings in a project, newest activity first. `?scope=workspace` instead of
/// `project_id` lists workspace-scope findings. Read access (default profile).
async fn list_audit_findings(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<FindingListQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectRead)
        .map_err(ApiError::from_missing_cap)?;
    let filter = daruma_storage::FindingFilter {
        severity: q.severity.as_deref().map(parse_severity).transpose()?,
        category: q.category,
        status: q.status.as_deref().map(parse_finding_status).transpose()?,
    };
    require_project_scope(
        &auth,
        q.project_id.as_deref().map(parse_project_id).transpose()?,
    )?;
    let mut findings = match (q.project_id.as_deref(), q.scope.as_deref()) {
        (Some(project_id), None) => {
            state
                .audit_findings
                .list(parse_project_id(project_id)?, &filter)
                .await
        }
        (None, Some("workspace")) => state.audit_findings.list_workspace(&filter).await,
        _ => {
            return Err(ApiError::from(CoreError::validation(
                "pass either project_id or scope=workspace",
            )))
        }
    }
    .map_err(ApiError::from)?;
    if !matches!(auth.scope.projects, ProjectFilter::All) {
        findings.retain(|f| f.plan_revision.is_some());
    }
    Ok(Json(json!({ "findings": findings })))
}

/// `GET /v1/audit/findings/{id}` — fetch one finding.
async fn get_audit_finding(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectRead)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(id_str, "finding id")?;
    let finding = state
        .audit_findings
        .get(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("finding {id}"))))?;
    if finding.plan_revision.is_none() && !matches!(auth.scope.projects, ProjectFilter::All) {
        return Err(ApiError::from(CoreError::forbidden(
            "legacy findings require workspace-wide access",
        )));
    }
    require_project_scope(&auth, finding.project_id)?;
    let mut result = json!({"finding": finding});
    if finding.plan_revision.is_some() {
        result["history"] = json!(state
            .audit_findings
            .dispute_history(id)
            .await
            .map_err(ApiError::from)?);
    }
    Ok(Json(result))
}

/// Wire shape for a recorded finding. Ids are accepted as strings and parsed
/// with `FromStr` (which strips the `prj_`/`tsk_`/… prefix) so callers pass the
/// natural prefixed ids every other endpoint returns — the typed `NewFinding`
/// fields are `#[serde(transparent)]` over bare UUIDs and would reject those.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindingInput {
    plan_revision: Option<String>,
    lens_key: Option<String>,
    project_id: String,
    #[serde(default)]
    plan_id: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    document_id: Option<String>,
    #[serde(default)]
    artifact_id: Option<String>,
    check_key: String,
    category: String,
    severity: String,
    title: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    remediation: String,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordFindingBody {
    finding: FindingInput,
}

/// Parse a required prefixed id string into a typed id, or a 400.
///
/// Takes `impl AsRef<str>` so handlers can pass either the extracted
/// `Path(String)` directly or a borrowed `&str`.
fn parse_id<T: std::str::FromStr>(s: impl AsRef<str>, label: &str) -> Result<T, ApiError> {
    let s = s.as_ref();
    s.parse::<T>()
        .map_err(|_| ApiError::from(CoreError::validation(format!("invalid {label}: {s}"))))
}

/// Parse an optional prefixed id string into a typed id, or a 400.
fn parse_opt_id<T: std::str::FromStr>(
    raw: &Option<String>,
    label: &str,
) -> Result<Option<T>, ApiError> {
    raw.as_deref().map(|s| parse_id(s, label)).transpose()
}

/// `POST /v1/audit/findings` — record (upsert) a finding from a check. The
/// audit engine (Cloud-side) calls this; idempotent on the dedup key. Write
/// access.
async fn record_audit_finding(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<RecordFindingBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let f = body.finding;
    let source = match f.source.as_deref() {
        Some(s) => daruma_domain::FindingSource::parse_str(s)
            .ok_or_else(|| ApiError::from(CoreError::validation(format!("invalid source: {s}"))))?,
        None => daruma_domain::FindingSource::Script,
    };
    let new = daruma_domain::NewFinding {
        project_id: Some(parse_project_id(&f.project_id)?),
        entity: daruma_domain::FindingEntity {
            plan_id: parse_opt_id(&f.plan_id, "plan id")?,
            task_id: parse_opt_id(&f.task_id, "task id")?,
            document_id: parse_opt_id(&f.document_id, "document id")?,
            artifact_id: parse_opt_id(&f.artifact_id, "artifact id")?,
        },
        check_key: f.check_key,
        category: f.category,
        severity: parse_severity(&f.severity)?,
        title: f.title,
        detail: f.detail,
        remediation: f.remediation,
        source,
    };
    require_project_scope(&auth, new.project_id)?;
    let id = match (f.plan_revision, f.lens_key) {
        (None, None) => state.audit_findings.upsert(&new).await,
        (Some(revision), Some(lens)) => {
            state
                .audit_findings
                .raise_critique(
                    &new,
                    &revision,
                    &lens,
                    &daruma_domain::ActorRef::from_actor(&auth.actor()),
                    auth.principal_id.unwrap_or(auth.agent_id),
                )
                .await
        }
        _ => Err(CoreError::validation(
            "plan_revision and lens_key required together",
        )),
    }
    .map_err(ApiError::from)?;
    let finding = state.audit_findings.get(id).await.map_err(ApiError::from)?;
    Ok(Json(json!({ "finding": finding })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetFindingStatusBody {
    status: String,
    plan_revision: Option<String>,
    reason: Option<String>,
    evidence_ids: Option<Vec<String>>,
}

/// `POST /v1/audit/findings/{id}/status` — operator action: acknowledge / mute /
/// resolve / re-open a finding.
async fn set_audit_finding_status(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<SetFindingStatusBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(id_str, "finding id")?;
    let status = parse_finding_status(&body.status)?;
    let actor = daruma_domain::ActorRef::from_actor(&actor_from(&auth, None));
    let finding = state
        .audit_findings
        .get(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found("finding")))?;
    if finding.plan_revision.is_none() && !matches!(auth.scope.projects, ProjectFilter::All) {
        return Err(ApiError::from(CoreError::forbidden(
            "legacy findings require workspace-wide access",
        )));
    }
    require_project_scope(&auth, finding.project_id)?;
    let evidence_ids = body.evidence_ids.unwrap_or_default();
    if finding.plan_revision.is_some() {
        let revision = body
            .plan_revision
            .ok_or_else(|| ApiError::from(CoreError::validation("plan_revision required")))?;
        let ids = evidence_ids
            .iter()
            .map(|raw| parse_id(raw, "evidence id"))
            .collect::<Result<Vec<_>, _>>()?;
        state
            .audit_findings
            .dispute(
                id,
                &revision,
                status,
                body.reason.as_deref().unwrap_or(""),
                &ids,
                &actor,
                auth.principal_id.unwrap_or(auth.agent_id),
            )
            .await
            .map_err(ApiError::from)?;
        return Ok(Json(json!({"success":true})));
    }
    if body.plan_revision.is_some() || body.reason.is_some() || !evidence_ids.is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "expected revision-bound critique finding",
        )));
    }
    let updated = state
        .audit_findings
        .set_status(id, status, &actor, daruma_shared::time::now())
        .await
        .map_err(ApiError::from)?;
    if !updated {
        return Err(ApiError::from(CoreError::not_found(format!(
            "finding {id}"
        ))));
    }
    Ok(Json(json!({ "success": true })))
}

#[derive(Deserialize)]
struct ResolveMissingBody {
    project_id: String,
    check_key: String,
    /// Finding ids re-seen in this run; everything else of `check_key` resolves.
    #[serde(default)]
    seen: Vec<String>,
}

/// `POST /v1/audit/findings/resolve-missing` — auto-resolve every still-open
/// finding of a `check_key` in a project that was not re-seen this run. The
/// audit engine calls this after a full check pass.
async fn resolve_missing_findings(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<ResolveMissingBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let project_id = parse_project_id(&body.project_id)?;
    let seen = body
        .seen
        .iter()
        .map(|s| parse_id(s, "finding id"))
        .collect::<Result<Vec<_>, _>>()?;
    let actor = daruma_domain::ActorRef::from_actor(&actor_from(&auth, None));
    let resolved = state
        .audit_findings
        .resolve_missing(
            project_id,
            &body.check_key,
            &seen,
            &actor,
            daruma_shared::time::now(),
        )
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "resolved": resolved })))
}

#[derive(Deserialize)]
struct StuckTasksQuery {
    project_id: String,
    /// Status to inspect (default `in_progress`).
    #[serde(default)]
    status: Option<String>,
    /// Stuck threshold in hours (default 72).
    #[serde(default)]
    threshold_hours: Option<i64>,
}

/// `GET /v1/audit/heuristics/stuck-tasks` — tasks stuck in a status longer than
/// the threshold (Audit primitives task C·1). Read-only, no LLM.
async fn audit_stuck_tasks(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<StuckTasksQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let project_id = parse_project_id(&q.project_id)?;
    let status = match q.status.as_deref() {
        Some(s) => Status::parse_str(s)
            .ok_or_else(|| ApiError::from(CoreError::validation(format!("invalid status: {s}"))))?,
        None => Status::InProgress,
    };
    let hours = q.threshold_hours.unwrap_or(72).max(0);
    let cutoff = daruma_shared::time::now() - chrono::Duration::hours(hours);
    let stuck = state
        .tasks
        .list_stuck_in_status(Some(project_id), status, cutoff)
        .await
        .map_err(ApiError::from)?;
    let items: Vec<_> = stuck
        .into_iter()
        .map(|s| {
            json!({
                "task_id": s.task.id,
                "title": s.task.title,
                "status": s.task.status.as_str(),
                "status_changed_at": s.status_changed_at.to_rfc3339(),
            })
        })
        .collect();
    Ok(Json(
        json!({ "status": status.as_str(), "threshold_hours": hours, "stuck": items }),
    ))
}

#[derive(Deserialize)]
struct DuplicateTasksQuery {
    project_id: String,
    /// bm25 threshold (pairs with rank <= this are emitted; default -1.0).
    #[serde(default)]
    threshold: Option<f64>,
    /// Per-task candidate cap (default 20).
    #[serde(default)]
    limit: Option<u32>,
}

/// `GET /v1/audit/heuristics/duplicate-tasks` — lexical duplicate-task
/// candidates, reusing the WorkspaceGraph FTS index (Audit primitives task C·2).
async fn audit_duplicate_tasks(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<DuplicateTasksQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let project_id = parse_project_id(&q.project_id)?;
    let threshold = q.threshold.unwrap_or(-1.0);
    let limit = q.limit.unwrap_or(20).clamp(1, 200);
    let _graph_guard = state
        .current_workspace_graph()
        .await
        .map_err(ApiError::from)?;
    let pairs = state
        .workspace_graph
        .duplicate_task_candidates(&project_id.to_string(), threshold, limit)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "candidates": pairs })))
}

#[derive(Deserialize)]
struct UnreadDocumentsQuery {
    project_id: String,
    /// Days since last read (default 30); documents never read always qualify.
    #[serde(default)]
    days: Option<i64>,
}

/// `GET /v1/audit/heuristics/unread-documents` — documents not read in N days
/// (Audit primitives task C·3), built on task A's read-tracking column.
async fn audit_unread_documents(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<UnreadDocumentsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::DocumentRead)
        .map_err(ApiError::from_missing_cap)?;
    let project_id = parse_project_id(&q.project_id)?;
    let days = q.days.unwrap_or(30).max(0);
    let cutoff = daruma_shared::time::now() - chrono::Duration::days(days);
    let docs = state
        .documents
        .list_unread_since(project_id, cutoff)
        .await
        .map_err(ApiError::from)?;
    let items: Vec<_> = docs
        .into_iter()
        .map(|d| {
            json!({
                "document_id": d.id,
                "content_state": d.content_state,
                "owner_link": d.owner_link,
                "title": d.title,
                "kind": d.kind.as_str(),
                "last_read_at": d.last_read_at.map(|t| t.to_rfc3339()),
                "read_count": d.read_count,
            })
        })
        .collect();
    Ok(Json(json!({ "days": days, "unread": items })))
}

fn validate_workspace_name(name: &str) -> Result<String, ApiError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 120 {
        return Err(ApiError::from(CoreError::validation(
            "workspace name must be 1..=120 characters",
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_workspace_id(id: &str) -> Result<String, ApiError> {
    let id = id.trim();
    if id.is_empty()
        || id.len() > 80
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ApiError::from(CoreError::validation(
            "workspace_id must be 1..=80 chars: [A-Za-z0-9_-]",
        )));
    }
    Ok(id.to_string())
}

fn clean_root_path(path: Option<&str>) -> Option<String> {
    let path = path?.trim();
    (!path.is_empty()).then(|| path.to_string())
}

async fn upsert_workspace_root(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    workspace_id: &str,
    root_path: &str,
    now: &str,
) -> Result<(), ApiError> {
    sqlx::query(
        "INSERT INTO workspace_roots (id, tenant_id, root_path, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(root_path) DO UPDATE SET tenant_id = excluded.tenant_id, updated_at = excluded.updated_at",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(workspace_id)
    .bind(root_path)
    .bind(now)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
    Ok(())
}

async fn upsert_project_root(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    project_id: ProjectId,
    root_path: &str,
    now: &str,
) -> Result<(), ApiError> {
    sqlx::query(
        "INSERT INTO project_roots (id, project_id, root_path, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(root_path) DO UPDATE SET project_id = excluded.project_id, updated_at = excluded.updated_at",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(project_id.to_string())
    .bind(root_path)
    .bind(now)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(|e| ApiError::from(CoreError::storage(e.to_string())))?;
    Ok(())
}

#[derive(Deserialize)]
struct ProjectTriagePatch {
    triage_enabled: bool,
}

async fn patch_project_triage(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<ProjectTriagePatch>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(id_str, "project id")?;
    let project = state
        .projects
        .set_triage_enabled(id, body.triage_enabled)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("project {id}"))))?;
    Ok(Json(project))
}

async fn list_project_triage(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(id_str, "project id")?;
    let project = state
        .projects
        .get(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("project {id}"))))?;
    if !project.triage_enabled {
        return Ok(Json(Vec::<Task>::new()));
    }
    let tasks = state
        .tasks
        .list_triage_queue(id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(tasks))
}

#[derive(Deserialize)]
struct TaskTriagePatch {
    triage_state: Option<TriageState>,
}

async fn patch_task_triage(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<TaskTriagePatch>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(id_str, "task id")?;
    // A triage decision is an ordinary execution-owned `UpdateTask`, so it
    // lands in the event log and `entity_versions` like any other task edit
    // (docs/VERSION_HISTORY.md) instead of a direct projection write.
    state
        .tasks
        .get(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("task {id}"))))?;
    state
        .commands
        .dispatch_authenticated(
            Command::UpdateTask {
                id,
                patch: TaskPatch {
                    triage_state: Some(body.triage_state),
                    ..TaskPatch::default()
                },
            },
            actor_from(&auth, None),
            auth.agent_id,
            auth.scope.capabilities.has(Capability::Admin),
        )
        .await
        .map_err(ApiError::from)?;
    let task = state
        .tasks
        .get(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("task {id}"))))?;
    Ok(Json(task))
}

/// `DELETE /v1/projects/{id}` — delete a project, but only when it is empty.
///
/// Returns `409 Conflict` with `{tasks_count, plans_count}` when the project
/// still contains tasks or plans.  Dispatches `Command::DeleteProject` on
/// success so the projection update goes through the regular event log.
async fn delete_project(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::ProjectWrite)
        .map_err(ApiError::from_missing_cap)?;

    let id = parse_id(id_str, "project id")?;

    // Verify the project exists; 404 if not.
    if state
        .projects
        .get(id)
        .await
        .map_err(ApiError::from)?
        .is_none()
    {
        return Err(ApiError::from(CoreError::not_found(format!(
            "project {id}"
        ))));
    }

    // Emptiness invariants — fail fast with a structured 409 payload.
    let tasks_count = state
        .tasks
        .list_by_project(Some(id))
        .await
        .map_err(ApiError::from)?
        .len();
    let plans_count = state
        .plans
        .list_by_project(id, None)
        .await
        .map_err(ApiError::from)?
        .len();
    if tasks_count > 0 || plans_count > 0 {
        return Err(ApiError::from(CoreError::conflict(format!(
            "project_not_empty: tasks={tasks_count}, plans={plans_count}"
        ))));
    }

    let envs = state
        .commands
        .dispatch(
            daruma_api_dto::Command::DeleteProject { id },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;

    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "project_id": id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

/// Body of `POST /v1/commands`: the wire shape of `CommandEnvelope`, except
/// that `actor` stays optional. `CommandEnvelope` defaults a missing actor to
/// an anonymous `Actor::User`, which would hide the omission from
/// [`actor_from`]; here an omitted or `null` actor falls back to the token.
#[derive(Debug, Deserialize)]
struct CommandRequest {
    command: Command,
    #[serde(default)]
    actor: Option<Actor>,
    #[serde(default)]
    client_command_id: Option<uuid::Uuid>,
}

fn mutation_key(
    auth: &AuthContext,
    project: Option<ProjectId>,
    id: uuid::Uuid,
    command: &Command,
) -> Result<daruma_core::handler::MaterializeKey, ApiError> {
    use sha2::{Digest, Sha256};
    let mut payload = serde_json::to_value(command).map_err(|e| CoreError::serde(e.to_string()))?;
    payload.sort_all_objects();
    Ok(daruma_core::handler::MaterializeKey {
        id,
        scope: json!([
            auth.tenant_id,
            auth.token_kind,
            auth.actor().principal_id(),
            daruma_events::envelope::current_logical_agent(),
            project
        ])
        .to_string(),
        fingerprint: hex::encode(Sha256::digest(payload.to_string())),
    })
}

async fn dispatch_command(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(envelope): Json<CommandRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if let Some(reason) = guarded_command_reason(&envelope.command) {
        return Err(ApiError::from(CoreError::forbidden(reason)));
    }
    // Map the command to its required capability and gate before dispatch.
    let needed = capability_for_command(&envelope.command);
    auth.require(needed).map_err(ApiError::from_missing_cap)?;

    // Idempotency (Linear A.1): claim the key before the mutation runs so a
    // concurrent retry replays this result instead of executing again.
    let ccid = envelope.client_command_id;
    if matches!(&envelope.command, Command::MaterializePlan { tasks, .. } if tasks.iter().any(|t| !t.blocks.is_empty()))
    {
        auth.require(Capability::TaskRelationWrite)
            .map_err(ApiError::from_missing_cap)?;
    }
    if let (Some(id), Command::MaterializePlan { plan, plan_id, .. }) = (ccid, &envelope.command) {
        if !auth.scope.projects.allows(Some(plan.project_id)) {
            return Err(CoreError::forbidden("materialize project outside token scope").into());
        }
        if let Some(plan_id) = plan_id {
            let existing = state
                .plans
                .get(*plan_id)
                .await?
                .ok_or_else(|| CoreError::not_found(format!("plan {plan_id}")))?;
            if existing.project_id != plan.project_id {
                return Err(CoreError::forbidden("materialize project mismatch").into());
            }
        }
        let key = mutation_key(&auth, Some(plan.project_id), id, &envelope.command)?;
        let write_evidence = auth.scope.capabilities.has(Capability::ProjectWrite);
        if !write_evidence
            && matches!(&envelope.command, Command::MaterializePlan { tasks, .. } if tasks.iter().any(|t| !t.acceptance_criteria.is_empty()))
        {
            return Err(
                CoreError::forbidden("task criteria require authenticated project:write").into(),
            );
        }
        let outcome = state
            .commands
            .handler()
            .materialize_with_key(
                envelope.command,
                auth.actor(),
                auth.agent_id,
                auth.scope.capabilities.has(Capability::Admin),
                write_evidence,
                &key,
            )
            .await?;
        let last = outcome.events.last();
        return Ok(Json(MutationResponse {
            success: true,
            event_id: last.map(|e| e.id),
            event_seq: last.map(|e| e.seq),
            data: json!(outcome.events),
            warnings: outcome.warnings,
            client_command_id: ccid,
        }));
    }
    let claim = claim_client_command_id(&state, ccid).await?;
    if let CommandIdClaim::Replay {
        event_id,
        event_seq,
    } = claim
    {
        let data = load_cached_event_data(&state, event_id, event_seq)
            .await?
            .unwrap_or(serde_json::Value::Null);
        return Ok(Json(MutationResponse {
            success: true,
            event_id: Some(event_id),
            event_seq: Some(event_seq),
            data,
            warnings: vec![],
            client_command_id: ccid,
        }));
    }

    // Attaching where the work lives is a work-start signal.
    let git_context_task = match &envelope.command {
        Command::UpdateTask { id, patch } if matches!(patch.git_context, Some(Some(_))) => {
            Some(*id)
        }
        _ => None,
    };
    let result = async {
        let mut warnings = mutation_warnings(&state, &envelope.command)
            .await
            .map_err(ApiError::from)?;

        // Lifecycle-gate warnings (docs/LIFECYCLE_RULES_SPEC.md §1.5) ride the
        // same `warnings` channel; blocked checks surface as a Conflict error
        // ("rule_blocked: …") from dispatch itself.
        let outcome = dispatch_session_command(&state, &auth, envelope.command, envelope.actor)
            .await
            .map_err(ApiError::from)?;
        warnings.extend(outcome.warnings);
        if let Some(task_id) = git_context_task {
            warnings.extend(start_task_implicitly(&state, &auth, task_id).await);
        }
        Ok::<_, ApiError>((warnings, outcome.events))
    }
    .await;
    let (warnings, envelopes) =
        settle_client_command_id(&state, &claim, result, |(_, envs)| envs.last()).await?;

    let last = envelopes.last();
    let data = serde_json::to_value(&envelopes).unwrap_or(serde_json::Value::Null);
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data,
        warnings,
        client_command_id: ccid,
    }))
}

/// Commands whose invariants depend on requester identity or transactional
/// cleanup must only enter through their typed, authenticated endpoint.
pub(crate) fn guarded_command_reason(command: &Command) -> Option<&'static str> {
    let guarded = matches!(
        command,
        Command::StartRun { .. }
            | Command::RunStartStep { .. }
            | Command::RunFinishStep { .. }
            | Command::CompleteRun { .. }
            | Command::FailRun { .. }
            | Command::AbortRun { .. }
            | Command::AppendRunNote { .. }
            | Command::SendRunSignal { .. }
            | Command::RespondRunSignal { .. }
            | Command::AcquireClaim { .. }
            | Command::ReleaseClaim { .. }
            | Command::ArchivePlan { .. }
            | Command::DeletePlan { .. }
            | Command::SetPlanStatus {
                status: PlanStatus::Completed | PlanStatus::Abandoned,
                ..
            }
    );
    guarded.then_some("command requires its guarded canonical endpoint")
}

#[derive(serde::Deserialize, Default)]
struct McpHttpQuery {
    /// Tool surface profile override: `default` or `full`.
    /// Falls back to DARUMA_MCP_PROFILE, then `default`.
    profile: Option<String>,
}

async fn mcp_http(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<McpHttpQuery>,
    Json(request): Json<JsonRpcRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let started = Instant::now();
    let profile = match query.profile.as_deref() {
        Some(raw) => daruma_mcp::ToolProfile::parse(raw).ok_or_else(|| {
            ApiError::from(CoreError::validation(format!(
                "unknown MCP profile `{raw}` — expected `default` or `full`"
            )))
        })?,
        None => daruma_mcp::ToolProfile::from_env(),
    };
    let token = bearer_token(&headers)?;
    let telemetry = mcp_call_telemetry(&request, profile.as_str(), &token);
    let regret = observe_regret(&telemetry);
    let http = reqwest::Client::builder()
        .user_agent(format!("daruma-server-mcp/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| ApiError::from(CoreError::validation(e.to_string())))?;
    let mut client =
        ApiClient::with_http(mcp_base_url(&headers)?, token, http).with_agent_id(auth.agent_id);
    if let Some(workspace_id) = header_string(&headers, "x-daruma-workspace-id") {
        client = client.with_workspace_id(workspace_id);
    }
    // Attribution: the hosting gateway names the MCP client (clientInfo.name
    // or the User-Agent product); every command this call dispatches carries it.
    if let Some(name) = header_string(&headers, daruma_auth::CLIENT_HEADER)
        .as_deref()
        .and_then(daruma_auth::sanitize_client)
    {
        client = client.with_client_name(name);
    }
    if let Some(value) = header_string(&headers, daruma_mcp::logical_identity::HEADER) {
        let id = value
            .parse::<uuid::Uuid>()
            .map_err(|_| ApiError::from(CoreError::validation("invalid logical agent selector")))?;
        // Cloud validates ownership before entering OSS. Standalone OSS treats
        // this solely as untrusted attribution, never a claim/auth principal.
        client = client.with_logical_agent_id(id);
    }
    if request.method == "initialize" {
        let open = daruma_mcp::bounded_open_tasks(open_tasks_in_process(&state, &auth)).await;
        client = client.with_open_tasks(open);
    }

    match dispatch_mcp_request(&client, profile, request).await {
        Some(response) => {
            let response_meta = mcp_response_telemetry(&response);
            log_mcp_call_telemetry(&telemetry, &response_meta, regret, started);
            Ok(Json(response).into_response())
        }
        None => {
            log_mcp_call_telemetry(
                &telemetry,
                &McpResponseTelemetry::default(),
                regret,
                started,
            );
            Ok(StatusCode::ACCEPTED.into_response())
        }
    }
}

/// The caller's open tasks for `initialize.instructions`, read in-process.
/// Same selection as the stdio HTTP lookup (`daruma_mcp::open_tasks`): the
/// agent's visible live claims in claim order, at most
/// [`daruma_mcp::MAX_CLAIMS_READ`], whose task is `in_progress`/`in_review`,
/// at most [`daruma_mcp::MAX_OPEN_TASKS`]. Over HTTP each read would pass this
/// server's rate limiter again and spend the caller's tool-call budget on a
/// handshake. Any failure or missing read capability yields no tasks; the
/// caller bounds the read with [`daruma_mcp::bounded_open_tasks`].
async fn open_tasks_in_process(state: &AppState, auth: &AuthContext) -> Vec<daruma_mcp::OpenTask> {
    let caps = &auth.scope.capabilities;
    if !caps.has(Capability::RunRead) || !caps.has(Capability::TaskRead) {
        return Vec::new();
    }
    let Ok(claims) = state.claims.list_active(None).await else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut read = 0;
    let mut open = Vec::new();
    for claim in claims {
        if claim.agent_id != auth.agent_id || !seen.insert(claim.task_id) {
            continue;
        }
        let Ok(Some(task)) = state.tasks.get(claim.task_id).await else {
            continue;
        };
        if !project_visible(auth, task.project_id) {
            continue;
        }
        read += 1;
        if matches!(
            task.status,
            daruma_domain::Status::InProgress | daruma_domain::Status::InReview
        ) {
            open.push(daruma_mcp::OpenTask {
                id: claim.task_id.as_uuid().to_string(),
                title: task.title,
                status: task.status.as_str().to_string(),
            });
        }
        if open.len() == daruma_mcp::MAX_OPEN_TASKS || read == daruma_mcp::MAX_CLAIMS_READ {
            break;
        }
    }
    open
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct McpCallTelemetry {
    method: String,
    tool_name: String,
    profile: String,
    status_filter: Option<String>,
    scope_present: bool,
    limit: Option<u64>,
    view: Option<String>,
    sort: Option<String>,
    session_id_hash: u64,
    /// The single-object id this call targets (`id`/`task_id`/`plan_id`/
    /// `document_id`), when present. Feeds regret detection (task E.1).
    object_id: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct McpResponseTelemetry {
    has_more: bool,
    result_bytes: u64,
    result_items: Option<u64>,
    error: bool,
}

fn mcp_call_telemetry(request: &JsonRpcRequest, profile: &str, token: &str) -> McpCallTelemetry {
    let args = request
        .params
        .as_ref()
        .and_then(|params| params.get("arguments"));
    McpCallTelemetry {
        method: request.method.clone(),
        tool_name: request
            .params
            .as_ref()
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str)
            .filter(|_| request.method == "tools/call")
            .unwrap_or(&request.method)
            .to_string(),
        profile: profile.to_string(),
        status_filter: args
            .and_then(|args| args.get("status"))
            .and_then(Value::as_str)
            .map(str::to_string),
        scope_present: args.is_some_and(mcp_args_have_scope),
        limit: args
            .and_then(|args| args.get("limit"))
            .and_then(Value::as_u64),
        view: args
            .and_then(|args| args.get("view"))
            .and_then(Value::as_str)
            .map(str::to_string),
        sort: args
            .and_then(|args| args.get("sort"))
            .and_then(Value::as_str)
            .map(str::to_string),
        session_id_hash: stable_hash(token),
        object_id: args.and_then(mcp_args_object_id),
    }
}

/// First single-object id key present on the call arguments. These are the id
/// shapes the read tools use (`daruma_get`→`id`, `daruma_plan_get`→`id`,
/// `daruma_doc_get`→`document_id`, …).
fn mcp_args_object_id(args: &Value) -> Option<String> {
    let obj = args.as_object()?;
    ["id", "task_id", "plan_id", "document_id"]
        .iter()
        .find_map(|key| obj.get(*key).and_then(Value::as_str))
        .map(str::to_string)
}

fn mcp_args_have_scope(args: &Value) -> bool {
    let Some(obj) = args.as_object() else {
        return false;
    };
    ["project_id", "project_scope", "scope", "scope_path"]
        .iter()
        .any(|key| obj.get(*key).is_some_and(|value| !value.is_null()))
}

fn mcp_response_telemetry(response: &daruma_mcp::JsonRpcResponse) -> McpResponseTelemetry {
    let result_bytes = serde_json::to_vec(response)
        .map(|bytes| bytes.len() as u64)
        .unwrap_or(0);
    let inner = response
        .result
        .as_ref()
        .and_then(|result| result.pointer("/content/0/text"))
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    let result_items = inner
        .as_ref()
        .and_then(|value| value.get("items"))
        .and_then(Value::as_array)
        .map(|items| items.len() as u64);
    let has_more = inner
        .as_ref()
        .and_then(|value| value.get("has_more"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    McpResponseTelemetry {
        has_more,
        result_bytes,
        result_items,
        error: response.error.is_some(),
    }
}

fn log_mcp_call_telemetry(
    call: &McpCallTelemetry,
    response: &McpResponseTelemetry,
    regret: RegretSignal,
    started: Instant,
) {
    let duration_ms = started.elapsed().as_millis() as u64;
    tracing::info!(
        target: "daruma_mcp_telemetry",
        tool_name = %call.tool_name,
        method = %call.method,
        profile = %call.profile,
        status_filter = ?call.status_filter,
        scope_present = call.scope_present,
        limit = ?call.limit,
        view = ?call.view,
        sort = ?call.sort,
        object_id = ?call.object_id,
        has_more = response.has_more,
        result_bytes = response.result_bytes,
        result_items = ?response.result_items,
        duration_ms,
        session_id_hash = call.session_id_hash,
        error = response.error,
        regret = regret.regret,
        regret_after_ms = ?regret.regret_after_ms,
        "mcp_call"
    );
}

fn stable_hash(value: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

// ── Regret tracking (task E.1) ─────────────────────────────────────────────
//
// A "regret" is a `view=detail` (or full single-object) read that arrives right
// after a `summary`/`progress`-level read of the *same object* in the *same
// session* — a symptom that the summary default was too aggressive and the
// client had to immediately re-fetch the detail. It is a diagnostic signal for
// calibrating defaults, logged alongside the existing MCP telemetry; it never
// changes a response.
//
// Scope note: this rides the HTTP MCP transport telemetry, where sessions are
// grouped by bearer token (`session_id_hash`). The stdio transport has no
// equivalent telemetry sink today, so regret is observed for the HTTP path.
// Only tools that carry a single object id can produce the signal, so in
// practice `daruma_plan_get` (progress→detail on the same plan) is the primary
// producer; list/search carry no single object id and thus never seed it.

/// How compressed a single-object read was.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadLevel {
    /// Compact projection (`view=summary` / plan `view=progress`).
    Summary,
    /// Full or bounded object (`view=detail`, or an id read with no view).
    Detail,
}

/// Classify a call into a read level, or `None` if it is not an object read we
/// track for regret.
fn classify_read(tool_name: &str, view: Option<&str>) -> Option<ReadLevel> {
    match tool_name {
        // Plan get has an explicit compact (`progress`) vs full (`detail`) axis.
        "daruma_plan_get" => Some(match view {
            Some("detail") => ReadLevel::Detail,
            _ => ReadLevel::Summary, // progress (the default) is the compact view
        }),
        // These always return the full object body → detail level.
        "daruma_get" | "daruma_doc_get" => Some(ReadLevel::Detail),
        _ => None,
    }
}

/// Window within which a `summary`→`detail` transition on the same object
/// counts as regret. 60s is a deliberately short "the client bounced straight
/// back for detail" horizon; longer gaps are ordinary later work, not
/// over-compression. Provisional — tune from the emitted `regret_after_ms`.
const REGRET_WINDOW_MS: u64 = 60_000;

/// Hard cap on tracked keys, a backstop on top of age pruning so a pathological
/// session cannot grow the map unbounded. Diagnostic state — dropping entries
/// only loses a signal, never correctness.
const REGRET_MAX_KEYS: usize = 512;

#[derive(Clone, Copy, Default)]
struct RegretSignal {
    regret: bool,
    regret_after_ms: Option<u64>,
}

/// Most-recent `summary`-level read time per (session, tool, object).
type RegretMap = HashMap<(u64, String, String), Instant>;

fn regret_state() -> &'static Mutex<RegretMap> {
    static STATE: OnceLock<Mutex<RegretMap>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record this call and report whether it is a regret. A `summary`-level read
/// seeds the map; a `detail`-level read that finds a recent summary seed for the
/// same key within [`REGRET_WINDOW_MS`] is a regret.
fn observe_regret(call: &McpCallTelemetry) -> RegretSignal {
    let Some(object_id) = call.object_id.clone() else {
        return RegretSignal::default();
    };
    let Some(level) = classify_read(&call.tool_name, call.view.as_deref()) else {
        return RegretSignal::default();
    };
    let key = (call.session_id_hash, call.tool_name.clone(), object_id);
    let now = Instant::now();

    let mut map = match regret_state().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    // Drop stale seeds so the map stays bounded by the active window.
    map.retain(|_, seen| now.duration_since(*seen).as_millis() as u64 <= REGRET_WINDOW_MS);

    match level {
        ReadLevel::Summary => {
            if map.len() < REGRET_MAX_KEYS || map.contains_key(&key) {
                map.insert(key, now);
            }
            RegretSignal::default()
        }
        ReadLevel::Detail => match map.remove(&key) {
            Some(seen) => {
                let elapsed = now.duration_since(seen).as_millis() as u64;
                RegretSignal {
                    regret: true,
                    regret_after_ms: Some(elapsed),
                }
            }
            None => RegretSignal::default(),
        },
    }
}

// ── Pressure-aware view degradation (task E.2): BLOCKED ────────────────────
//
// E.2 asked that, once a session has consumed enough of its token budget, the
// *default* view for list/search/plan_list degrade summary→minimal with a
// `context_pressure` signal. It is intentionally NOT implemented, for a reason
// that is structural rather than incidental:
//
//  1. No faithful session-budget signal exists server-side. The server can only
//     observe the cumulative `result_bytes` it has *emitted*; it cannot see how
//     much of the model's context window is actually in use — the client evicts
//     and compacts on its own, invisibly. Cumulative-emitted-bytes is therefore
//     a proxy for context pressure that only ever grows.
//
//  2. That proxy is a one-way ratchet with no reset. The natural accumulator is
//     the session-scoped `ApiClient` (task D's mechanism), whose lifetime on the
//     stdio transport is the whole daruma-claude session — often very long. A
//     fixed byte threshold on a monotonic counter means: once a session crosses
//     it *once*, EVERY later list/search is pinned to `minimal` for the rest of
//     the session, with no signal that could ever lower the pressure again. That
//     is not "pressure-aware" (transient); it is "permanently minimal after N
//     bytes". Picking the threshold would be inventing an arbitrary number with
//     no defensible reset point — which the ticket explicitly forbids.
//
//  3. On the HTTP MCP transport the accumulator is worse than inert: a fresh
//     `ApiClient` is built per request (see `mcp_http`), so a per-client byte
//     counter resets every call and never accumulates — pressure would never
//     trigger there at all, making the feature silently transport-dependent.
//
// The ticket itself flags the dependency ("Зависит от решения, как считать
// бюджет сессии на сервере") and sanctions returning E.2 blocked. The honest
// prerequisite is a client-reported context-usage signal (the client is the
// only party that knows its real budget); until that exists there is no correct
// place to initialise, threshold, or reset a server-side budget. E.1 (regret
// tracking, above) ships as the calibration data that a future, client-informed
// pressure model would be tuned against.

fn bearer_token(headers: &HeaderMap) -> Result<String, ApiError> {
    let Some(auth) = header_string(headers, "authorization") else {
        return Err(ApiError::from(CoreError::unauthorized(
            "missing Authorization bearer token",
        )));
    };
    let Some(token) = auth.strip_prefix("Bearer ") else {
        return Err(ApiError::from(CoreError::unauthorized(
            "missing Authorization bearer token",
        )));
    };
    let token = token.trim();
    if token.is_empty() {
        return Err(ApiError::from(CoreError::unauthorized(
            "missing Authorization bearer token",
        )));
    }
    Ok(token.to_string())
}

fn mcp_base_url(headers: &HeaderMap) -> Result<String, ApiError> {
    let host = header_string(headers, "x-forwarded-host")
        .or_else(|| header_string(headers, "host"))
        .ok_or_else(|| ApiError::from(CoreError::validation("missing Host header")))?;
    let proto = header_string(headers, "x-forwarded-proto").unwrap_or_else(|| "http".into());
    Ok(format!("{}://{}", proto.trim_end_matches('/'), host))
}

fn header_string(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// How long a request waits for a concurrent request holding the same
/// `client_command_id` before answering 409 `client_command_id_in_flight`.
const CLIENT_COMMAND_ID_WAIT_POLLS: u32 = 100;
const CLIENT_COMMAND_ID_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// Result of claiming a `client_command_id` before its mutation runs
/// (docs/MODULE_CONTRACT.md §3).
pub(crate) enum CommandIdClaim {
    /// The request carried no `client_command_id`; dispatch without dedup.
    Untracked,
    /// This request owns the key and must settle it after dispatch.
    Owned(uuid::Uuid),
    /// An earlier request with this key already finished.
    Replay {
        event_id: daruma_shared::EventId,
        event_seq: u64,
    },
}

/// Claim `ccid` atomically before the mutation runs. A concurrent holder is
/// awaited: its result is replayed, or the key is taken over when the holder
/// failed and released it.
pub(crate) async fn claim_client_command_id(
    state: &AppState,
    ccid: Option<uuid::Uuid>,
) -> Result<CommandIdClaim, ApiError> {
    let Some(ccid) = ccid else {
        return Ok(CommandIdClaim::Untracked);
    };
    for attempt in 0..=CLIENT_COMMAND_ID_WAIT_POLLS {
        if let Some((event_id, event_seq)) = state
            .idempotency
            .lookup(ccid)
            .await
            .map_err(ApiError::from)?
        {
            return Ok(CommandIdClaim::Replay {
                event_id,
                event_seq,
            });
        }
        if state
            .idempotency
            .reserve(ccid)
            .await
            .map_err(ApiError::from)?
        {
            return Ok(CommandIdClaim::Owned(ccid));
        }
        if attempt < CLIENT_COMMAND_ID_WAIT_POLLS {
            tokio::time::sleep(CLIENT_COMMAND_ID_POLL_INTERVAL).await;
        }
    }
    Err(ApiError::from(CoreError::conflict(format!(
        "client_command_id_in_flight: {ccid} is still being executed by another request"
    ))))
}

/// Settle an owned claim: record the last envelope on success, release the
/// key on failure (or when nothing was emitted) so a retry can run.
pub(crate) async fn settle_client_command_id<T>(
    state: &AppState,
    claim: &CommandIdClaim,
    result: Result<T, ApiError>,
    last_event: impl FnOnce(&T) -> Option<&EventEnvelope>,
) -> Result<T, ApiError> {
    let CommandIdClaim::Owned(ccid) = *claim else {
        return result;
    };
    let last = result
        .as_ref()
        .ok()
        .and_then(|value| last_event(value).map(|env| (env.id, env.seq)));
    let settled = match last {
        Some((event_id, event_seq)) => state.idempotency.complete(ccid, event_id, event_seq).await,
        None => state.idempotency.release(ccid).await,
    };
    if let Err(e) = settled {
        // The mutation outcome stands; a stuck reservation only answers
        // retries with `client_command_id_in_flight`, never a second run.
        tracing::warn!(err = %e, client_command_id = %ccid, "idempotency settle failed");
    }
    result
}

async fn load_cached_event_data(
    state: &AppState,
    event_id: daruma_shared::EventId,
    event_seq: u64,
) -> Result<Option<serde_json::Value>, ApiError> {
    let events = state
        .store
        .load_since(event_seq.saturating_sub(1), 1)
        .await
        .map_err(ApiError::from)?;
    let Some(event) = events.into_iter().find(|event| event.id == event_id) else {
        return Ok(None);
    };
    Ok(Some(serde_json::json!([event])))
}

async fn mutation_warnings(
    state: &AppState,
    command: &Command,
) -> Result<Vec<MutationWarning>, CoreError> {
    // Terminal transition of a task: warn when it was the plan's last open
    // task but the plan will not auto-close.
    match command {
        Command::CompleteTask { id, .. }
        | Command::SetStatus {
            id,
            status: Status::Done | Status::Cancelled,
            ..
        } => return plan_close_warnings(state, *id).await,
        _ => {}
    }
    let Command::SetStatus {
        id,
        status: Status::InProgress,
        force: false,
        // Only `force` decides whether the soft warning is wanted. Matching on
        // the reason too would swallow the warning for a caller who sent one
        // without `force` — no override AND no warning.
        override_reason: _,
        comment: _,
    } = command
    else {
        return Ok(vec![]);
    };

    // Relation blockers only (no gate): this is the *soft* warning attached to
    // a mutation that is about to run. Rules are enforced hard by the gate
    // inside the same dispatch, so running them here too would only duplicate
    // the message on a command that is already being rejected.
    let readiness = plan_readiness::can_start(&state.tasks, &state.relations, None, *id).await?;
    if readiness.ready {
        return Ok(vec![]);
    }

    Ok(vec![MutationWarning {
        code: "task_blocked".to_string(),
        message: format!(
            "task {id} has {} active blocker(s); pass force=true to acknowledge",
            readiness.blockers.len()
        ),
        details: json!({
            "task_id": id,
            "ready": readiness.ready,
            "reason": readiness.reason,
            "blockers": readiness.blockers,
        }),
    }])
}

/// For the plans of `task_id`, assuming this task becomes terminal: uses core's
/// `plan_ready_to_close` (shared with `append_plan_reconciliations`). Only
/// plans that are *ready* but stuck on a run (Active) or on `Draft` warn.
async fn plan_close_warnings(
    state: &AppState,
    task_id: TaskId,
) -> Result<Vec<MutationWarning>, CoreError> {
    let Some(task) = state.tasks.get(task_id).await? else {
        return Ok(vec![]);
    };
    if task.status.is_terminal() {
        return Ok(vec![]); // no transition, nothing closes
    }
    let plans = state.plans.as_ref() as &dyn PlanRepository;
    let mut warnings = vec![];
    for plan_id in plans.list_plans_for_task(task_id).await? {
        let Some(plan) = plans.get(plan_id).await? else {
            continue;
        };
        if plan.archived_at.is_some()
            || !matches!(plan.status, PlanStatus::Draft | PlanStatus::Active)
        {
            continue;
        }
        // Same predicate as core's auto-close, with this task counted terminal.
        let mut member_statuses = vec![];
        for member in plans.list_plan_tasks_ordered(plan_id).await? {
            member_statuses.push(if member.task_id == task_id {
                Some(Status::Done)
            } else {
                state.tasks.get(member.task_id).await?.map(|t| t.status)
            });
        }
        let child_statuses = plans
            .list_children(plan_id)
            .await?
            .into_iter()
            .map(|c| c.status);
        if !plan_ready_to_close(member_statuses, child_statuses) {
            continue;
        }
        if plan.status == PlanStatus::Draft {
            warnings.push(MutationWarning {
                code: "plan_draft_no_autoclose".to_string(),
                message: format!(
                    "plan {plan_id} is draft and will not auto-close; activate it (set_status active) and then complete it explicitly"
                ),
                details: json!({ "plan_id": plan_id, "task_id": task_id, "plan_status": "draft" }),
            });
            continue;
        }
        let runs = state.runs.list_active_for_plan(plan_id).await?;
        if !runs.is_empty() {
            let run_ids: Vec<_> = runs.iter().map(|r| r.id).collect();
            warnings.push(MutationWarning {
                code: "plan_close_blocked_by_run".to_string(),
                message: format!(
                    "plan {plan_id} will not auto-close: {} run(s) still active; complete or abort them",
                    run_ids.len()
                ),
                details: json!({
                    "plan_id": plan_id,
                    "task_id": task_id,
                    "run_id": run_ids[0],
                    "run_ids": run_ids,
                }),
            });
        }
    }
    Ok(warnings)
}

/// `agent_has_open_tasks` for claim/drain: the agent already holds live
/// claims on tasks that are still `in_progress`. `current` (the task this very
/// call returns/claims, e.g. a re-drain of the agent's own task) is not "other"
/// work and is excluded. Scoped to `project_id` when known. Advisory only.
async fn agent_open_tasks_warning(
    state: &AppState,
    agent_id: AgentId,
    project_id: Option<ProjectId>,
    current: Option<TaskId>,
) -> Result<Option<MutationWarning>, CoreError> {
    let mut task_ids = vec![];
    for claim in state.claims.list_active(project_id).await? {
        if claim.agent_id == agent_id
            && Some(claim.task_id) != current
            && state
                .tasks
                .get(claim.task_id)
                .await?
                .is_some_and(|t| t.status == Status::InProgress)
        {
            task_ids.push(claim.task_id);
        }
    }
    if task_ids.is_empty() {
        return Ok(None);
    }
    Ok(Some(MutationWarning {
        code: "agent_has_open_tasks".to_string(),
        message: format!(
            "agent already has {} task(s) in progress; complete or release them before taking more",
            task_ids.len()
        ),
        details: json!({ "agent_id": agent_id, "count": task_ids.len(), "task_ids": task_ids }),
    }))
}

/// Drain flavour: the task just returned (possibly the agent's own, re-drained
/// after a crash/resume) is not counted as "other" open work.
async fn drain_open_tasks_warning(
    state: &AppState,
    auth: &AuthContext,
    project_id: Option<ProjectId>,
    drained: &serde_json::Value,
) -> Result<Option<MutationWarning>, ApiError> {
    let current = serde_json::from_value::<TaskId>(drained["task_id"].clone()).ok();
    agent_open_tasks_warning(state, auth.agent_id, project_id, current)
        .await
        .map_err(ApiError::from)
}

/// Attach `warnings` to a drained task object (drain responses are the bare
/// task, not a `MutationResponse`).
fn with_warnings(
    mut task: serde_json::Value,
    warning: Option<MutationWarning>,
) -> serde_json::Value {
    if let (Some(w), Some(obj)) = (warning, task.as_object_mut()) {
        obj.insert("warnings".to_string(), json!([w]));
    }
    task
}

#[derive(Deserialize)]
struct EventsQuery {
    /// Return events with seq > since (default: 0).
    #[serde(default)]
    since: u64,
    /// Maximum events to return (default: 100, cap: 1000).
    #[serde(default = "default_limit")]
    limit: usize,
}

fn default_limit() -> usize {
    100
}

async fn list_events(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<EventsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let limit = q.limit.min(1000);
    let events = state
        .store
        .load_since(q.since, limit)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(events))
}

/// Identity of this server's event log. A device reads it before it sends or
/// fetches anything: its cursor and queue belong to one log, whatever URL or
/// token reaches it now.
async fn event_log_origin(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let server_id = daruma_storage::server_identity::server_id(state.projects.pool())
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "server_id": server_id })))
}

/// Latest bootstrap snapshot for device-sync catch-up (§3.3 Phase 5
/// follow-up), or `null` when the writer has not produced a consistent one
/// yet (fresh or small workspace, or only pre-0063 rows). A freshly paired
/// device restores the projections from the payload and then replays only
/// `GET /v1/events?since=<seq>`; when the body is `null` it falls back to a
/// full replay from seq 0.
async fn latest_bootstrap_snapshot(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let snapshot = state.snapshots.latest().await.map_err(ApiError::from)?;
    Ok(Json(snapshot))
}

#[derive(Deserialize)]
struct ReplicaEventsBody {
    events: Vec<EventEnvelope>,
}

async fn append_replica_events(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<ReplicaEventsBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskWrite)
        .map_err(ApiError::from_missing_cap)?;

    if body.events.is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "events must not be empty",
        )));
    }
    if body.events.len() > 1000 {
        return Err(ApiError::from(CoreError::validation(
            "events batch must contain at most 1000 events",
        )));
    }
    if body
        .events
        .iter()
        .any(|envelope| guarded_replica_event(&envelope.payload))
    {
        return Err(ApiError::from(CoreError::forbidden(
            "run, claim, and plan-terminal events require a guarded canonical endpoint",
        )));
    }

    let mut accepted = Vec::with_capacity(body.events.len());
    let mut duplicate_count = 0usize;
    for mut envelope in body.events {
        envelope.seq = 0;
        if let Some(existing) = state
            .store
            .load_by_id(envelope.id)
            .await
            .map_err(ApiError::from)?
        {
            accepted.push(existing);
            duplicate_count += 1;
            continue;
        }

        let persisted = state.store.append(envelope).await.map_err(ApiError::from)?;
        apply_persisted_event(&state, &persisted).await?;
        state.hub.bus.publish(persisted.clone());
        accepted.push(persisted);
    }

    let last = accepted.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: json!({
            "events": accepted,
            "duplicates": duplicate_count,
        }),
        warnings: vec![],
        client_command_id: None,
    }))
}

fn guarded_replica_event(event: &Event) -> bool {
    if let Event::EvidenceRecorded { evidence } = event {
        return evidence.trust_level != "self_reported"
            || evidence.authenticated_actor_id.is_some();
    }
    matches!(
        event,
        Event::RunStarted { .. }
            | Event::RunStepStarted { .. }
            | Event::RunStepFinished { .. }
            | Event::RunCompleted { .. }
            | Event::RunFailed { .. }
            | Event::RunAborted { .. }
            | Event::RunUnresponsive { .. }
            | Event::RunStale { .. }
            | Event::RunNoteAppended { .. }
            | Event::AgentClaimed { .. }
            | Event::AgentReleased { .. }
            | Event::PlanArchived { .. }
            | Event::PlanDeleted { .. }
            | Event::PlanStatusChanged {
                to: PlanStatus::Completed | PlanStatus::Abandoned,
                ..
            }
    )
}

async fn apply_persisted_event(state: &AppState, env: &EventEnvelope) -> Result<(), ApiError> {
    state.tasks.apply_event(env).await.map_err(ApiError::from)?;
    state
        .projects
        .apply_event(env)
        .await
        .map_err(ApiError::from)?;
    state
        .comments
        .apply_event(env)
        .await
        .map_err(ApiError::from)?;
    state
        .activity
        .apply_event(env)
        .await
        .map_err(ApiError::from)?;
    state.relations.apply_event(&env.payload).await;
    state.plans.apply_event(env).await.map_err(ApiError::from)?;
    state.runs.apply_event(env).await.map_err(ApiError::from)?;
    state
        .run_notes
        .apply_event(env)
        .await
        .map_err(ApiError::from)?;
    state
        .sessions
        .apply_event(env)
        .await
        .map_err(ApiError::from)?;
    state
        .claims
        .apply_event(env)
        .await
        .map_err(ApiError::from)?;
    state
        .external_refs
        .apply_event(env)
        .await
        .map_err(ApiError::from)?;
    state
        .documents
        .apply_event(env)
        .await
        .map_err(ApiError::from)?;
    Ok(())
}

/// Optional body for `POST /v1/ai/analyze-complexity/{plan_id}`.
///
/// Pre-§3.8.13 callers send no body (or `{}`); the new
/// `use_research_provider` flag is opt-in and silently ignored until
/// the §3.8.9 provider abstraction lands.
#[derive(Deserialize, Default)]
#[serde(default)]
struct AiAnalyzeComplexityBody {
    #[allow(dead_code)]
    use_research_provider: Option<bool>,
}

/// `POST /v1/ai/analyze-complexity/{plan_id}` — §3.8.3.
///
/// Loads the plan's task list, builds a `TaskBrief` per task, hands them to
/// [`crate::ai::analyze_complexity_batch`] as **one** LLM call, and upserts
/// the resulting hints into the `task_complexity_hints` projection. The
/// response surfaces `batch_id` + the freshly written hints so callers (e.g.
/// the §3.8.4 hint-aware `daruma_ai_decompose`) can chain immediately.
///
/// Daruma owns both halves: the scoring call goes through `daruma-ai-infra`
/// in [`crate::ai`], and the write-back assigns `batch_id` + `generated_at`
/// here. Nothing is delegated to an upper layer; Yatagarasu decompose/scope
/// are separate draft operations. Externally computed hints use
/// `POST /v1/complexity-hints` ([`upsert_complexity_hints`]).
async fn ai_analyze_complexity(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(plan_id_str): Path<String>,
    _body: Option<Json<AiAnalyzeComplexityBody>>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::AgentDispatch)
        .map_err(ApiError::from_missing_cap)?;

    let plan_id = parse_id(&plan_id_str, "plan id")?;

    // Existence check — surface 404 rather than silently returning [].
    let _plan = state
        .plans
        .get(plan_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("plan {plan_id_str}"))))?;

    let client = state.ai.as_ref().ok_or_else(|| {
        ApiError::from(CoreError::ai("AI not configured (OPENAI_API_KEY not set)"))
    })?;

    // Collect TaskBrief inputs in plan-position order.
    let plan_tasks = state
        .plans
        .list_tasks_ordered(plan_id)
        .await
        .map_err(ApiError::from)?;

    let mut briefs: Vec<daruma_domain::TaskBrief> = Vec::with_capacity(plan_tasks.len());
    for pt in &plan_tasks {
        let Some(task) = state.tasks.get(pt.task_id).await.map_err(ApiError::from)? else {
            // Plan references a task that no longer exists — skip rather
            // than 500. The projection won't get a row, the response will
            // omit it, callers see the gap.
            continue;
        };
        briefs.push(daruma_domain::TaskBrief {
            task_id: task.id,
            title: task.title,
            description: task.description,
        });
    }

    if briefs.is_empty() {
        return Ok(Json(serde_json::json!({
            "plan_id": plan_id.to_string(),
            "batch_id": null,
            "hints": [],
        })));
    }

    // §3.8.12: push-based progress on Channel::AiOps. Best-effort.
    let handler = state.commands.handler();
    let op_id = daruma_shared::AiOpId::new();
    let _ = handler
        .emit_system_event(daruma_events::Event::AiOperationStarted {
            op_id,
            kind: "analyze_complexity".into(),
            target_id: plan_id.to_string(),
            at: chrono::Utc::now(),
        })
        .await;
    let _ = handler
        .emit_system_event(daruma_events::Event::AiOperationPhaseChanged {
            op_id,
            phase: "llm_call".into(),
            detail: Some(format!("{} task(s)", briefs.len())),
            at: chrono::Utc::now(),
        })
        .await;
    let result = crate::ai::analyze_complexity_batch(client, briefs).await;
    let outcome = match &result {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("error: {e}"),
    };
    let hints = match result {
        Ok(h) => h,
        Err(e) => {
            let _ = handler
                .emit_system_event(daruma_events::Event::AiOperationCompleted {
                    op_id,
                    outcome,
                    at: chrono::Utc::now(),
                })
                .await;
            return Err(ApiError::from(e));
        }
    };

    let _ = handler
        .emit_system_event(daruma_events::Event::AiOperationPhaseChanged {
            op_id,
            phase: "apply".into(),
            detail: None,
            at: chrono::Utc::now(),
        })
        .await;
    state
        .complexity_hints
        .upsert_batch(&hints)
        .await
        .map_err(ApiError::from)?;
    let _ = handler
        .emit_system_event(daruma_events::Event::AiOperationCompleted {
            op_id,
            outcome,
            at: chrono::Utc::now(),
        })
        .await;

    let batch_id = hints.first().map(|h| h.batch_id.clone());
    Ok(Json(serde_json::json!({
        "plan_id": plan_id.to_string(),
        "batch_id": batch_id,
        "hints": hints,
    })))
}

/// One externally computed complexity hint draft: deliberately free of
/// `batch_id` / `generated_at` — persistence identity is assigned here, by
/// core.
#[derive(Deserialize)]
struct ComplexityHintDraftBody {
    task_id: TaskId,
    score: u8,
    #[serde(default)]
    recommended_subtasks: u8,
    #[serde(default)]
    expansion_hint: String,
    #[serde(default)]
    reasoning: String,
}

#[derive(Deserialize)]
struct UpsertComplexityHintsBody {
    hints: Vec<ComplexityHintDraftBody>,
}

/// `POST /v1/complexity-hints` — write-back of externally computed
/// complexity hints into the `task_complexity_hints` projection.
///
/// The caller posts [`ComplexityHintDraftBody`]-shaped drafts; core assigns
/// `batch_id` + `generated_at` and upserts the projection — the same
/// write-back [`ai_analyze_complexity`] performs after Daruma's own batch
/// scoring.
async fn upsert_complexity_hints(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<UpsertComplexityHintsBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::AgentDispatch)
        .map_err(ApiError::from_missing_cap)?;

    if body.hints.is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "hints must not be empty",
        )));
    }
    // Mirrors the planning layer's per-analysis cap: one batch analysis
    // yields at most MAX_BATCH_TASKS drafts, so a larger write-back is a
    // caller bug, not a bigger workload.
    if body.hints.len() > crate::ai::MAX_BATCH_TASKS {
        return Err(ApiError::from(CoreError::validation(format!(
            "too many hints: {} (max {})",
            body.hints.len(),
            crate::ai::MAX_BATCH_TASKS
        ))));
    }

    // Trust boundary: reject unknown task ids instead of silently writing
    // orphan projection rows.
    let mut unknown = Vec::new();
    for draft in &body.hints {
        if state
            .tasks
            .get(draft.task_id)
            .await
            .map_err(ApiError::from)?
            .is_none()
        {
            unknown.push(draft.task_id.to_string());
        }
    }
    if !unknown.is_empty() {
        return Err(ApiError::from(CoreError::validation(format!(
            "unknown task ids: {}",
            unknown.join(", ")
        ))));
    }

    let batch_id = uuid::Uuid::now_v7().to_string();
    let generated_at = daruma_shared::time::now();
    let hints: Vec<ComplexityHint> = body
        .hints
        .into_iter()
        .map(|draft| ComplexityHint {
            task_id: draft.task_id,
            // Same clamps the analysis applies at parse time — re-applied at
            // the trust boundary so a buggy caller cannot skew the projection.
            score: draft.score.clamp(1, 10),
            recommended_subtasks: draft.recommended_subtasks.min(20),
            expansion_hint: draft.expansion_hint,
            reasoning: draft.reasoning,
            generated_at,
            batch_id: batch_id.clone(),
        })
        .collect();

    state
        .complexity_hints
        .upsert_batch(&hints)
        .await
        .map_err(ApiError::from)?;

    Ok(Json(json!({
        "batch_id": batch_id,
        "hints": hints,
    })))
}

// ── Activity handlers ──────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ActivityQuery {
    /// Exclusive lower bound on `seq` (cursor from previous page).
    #[serde(default)]
    cursor: Option<u64>,
    /// Maximum rows to return (default: 100, cap: 500).
    #[serde(default)]
    limit: Option<u32>,
    /// Comma-separated list of verbs to include (e.g. `closed,commented`).
    #[serde(default)]
    verbs: Option<String>,
}

async fn list_task_activity(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(task_id_str): Path<String>,
    Query(params): Query<ActivityQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;

    let task_id = parse_id(&task_id_str, "task id")?;

    // Resolve project_id from the live tasks projection; fall back to the
    // activity audit trail for deleted tasks (hard-deleted from tasks table).
    let project_id = match state.tasks.get(task_id).await.map_err(ApiError::from)? {
        Some(t) => t.project_id,
        None => {
            let (probe, _, _) = state
                .activity
                .list_for_task(task_id, None, 1, None)
                .await
                .map_err(ApiError::from)?;
            match probe.into_iter().next() {
                Some(act) => act.project_id,
                None => {
                    return Err(ApiError::from(CoreError::not_found(format!(
                        "task {task_id_str}"
                    ))))
                }
            }
        }
    };

    // Project-scope gate.
    if !project_visible(&auth, project_id) {
        return Err(ApiError::from(CoreError::forbidden(
            "project access denied",
        )));
    }

    // Parse optional verb CSV filter; any unknown verb → 400.
    let verb_filter: Option<Vec<Verb>> = params
        .verbs
        .as_deref()
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    s.parse::<Verb>().map_err(|_| {
                        ApiError::from(CoreError::validation(format!("unknown verb: {s}")))
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;

    let limit = params.limit.unwrap_or(100).min(500);

    let (items, next_cursor, has_more) = state
        .activity
        .list_for_task(task_id, params.cursor, limit, verb_filter.as_deref())
        .await
        .map_err(ApiError::from)?;

    Ok(Json(json!({
        "items": items,
        "next_cursor": next_cursor,
        "has_more": has_more,
    })))
}

// ── Comment handlers ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct AddCommentBody {
    #[serde(default)]
    client_command_id: Option<uuid::Uuid>,
    #[serde(default)]
    id: Option<CommentId>,
    body: String,
    #[serde(default)]
    parent_id: Option<CommentId>,
    /// Optional semantic classification (§3.8.8). Accepted as either
    /// the canonical snake_case form (`"research"`) or the PascalCase
    /// variant name (`"Research"`). Unknown values yield HTTP 400.
    #[serde(default)]
    kind: Option<String>,
}

async fn add_comment(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(task_id_str): Path<String>,
    Json(body): Json<AddCommentBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::CommentWrite)
        .map_err(ApiError::from_missing_cap)?;
    let task_id = parse_id(&task_id_str, "task id")?;
    let kind = body
        .kind
        .as_deref()
        .map(|s| s.parse::<CommentKind>())
        .transpose()
        .map_err(|e| ApiError::from(CoreError::validation(e)))?;
    let new_comment = NewComment {
        id: body.id,
        task_id,
        body: body.body.trim().to_owned(),
        parent_id: body.parent_id,
        kind,
    };
    let command = Command::AddComment {
        comment: new_comment,
    };
    let actor = actor_from(&auth, None);
    let (envs, keyed_warnings) = if let Some(id) = body.client_command_id {
        if kind != Some(CommentKind::Intent) {
            return Err(CoreError::validation("client_command_id requires kind=intent").into());
        }
        let task = state
            .tasks
            .get(task_id)
            .await?
            .ok_or_else(|| CoreError::not_found(format!("task {task_id}")))?;
        require_project_scope(&auth, task.project_id)?;
        let key = mutation_key(&auth, task.project_id, id, &command)?;
        let outcome = state
            .commands
            .handler()
            .intent_with_key(
                command,
                actor,
                &task,
                auth.scope.capabilities.has(Capability::TaskWrite),
                &key,
            )
            .await?;
        (outcome.events, Some(outcome.warnings))
    } else {
        (state.commands.dispatch(command, actor).await?, None)
    };
    let comment = envs
        .into_iter()
        .find_map(|e| {
            if let Event::CommentAdded { comment } = e.payload {
                Some(comment)
            } else {
                None
            }
        })
        .ok_or_else(|| ApiError::from(CoreError::storage("expected CommentAdded event")))?;
    let warnings = if let Some(warnings) = keyed_warnings {
        warnings
    } else {
        match kind {
            Some(CommentKind::Intent | CommentKind::Progress) => {
                start_task_implicitly(&state, &auth, task_id).await
            }
            Some(CommentKind::Outcome) => {
                advance_task_implicitly(
                    &state,
                    &auth,
                    task_id,
                    &[
                        daruma_domain::Status::Todo,
                        daruma_domain::Status::InProgress,
                    ],
                    daruma_domain::Status::InReview,
                )
                .await
            }
            Some(CommentKind::Blocker | CommentKind::Research) | None => Vec::new(),
        }
    };
    let mut response = serde_json::to_value(&comment)
        .map_err(|err| ApiError::from(CoreError::serde(err.to_string())))?;
    if !warnings.is_empty() {
        response["warnings"] = json!(warnings);
    }
    Ok((StatusCode::CREATED, Json(response)))
}

async fn list_task_comments(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(task_id_str): Path<String>,
    Query(root): Query<ContextRootQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::CommentRead)
        .map_err(ApiError::from_missing_cap)?;
    let task_id = parse_id(&task_id_str, "task id")?;
    let mut tx = state
        .projects
        .pool()
        .begin()
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
    if root.root_task_id.is_some() || matches!(auth.scope.projects, ProjectFilter::Only { .. }) {
        readable_task_in_context(&mut tx, &auth, root.root_task_id, task_id, &task_id_str).await?;
    }
    let comments = daruma_storage::CommentRepo::list_for_task_on(&mut *tx, task_id).await?;
    tx.commit()
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
    Ok(Json(comments))
}

async fn edit_comment(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(patch): Json<CommentPatch>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::CommentWrite)
        .map_err(ApiError::from_missing_cap)?;
    let comment_id = parse_id(id_str, "comment id")?;
    state
        .commands
        .dispatch(
            Command::EditComment {
                id: comment_id,
                patch,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let updated = state
        .comments
        .get(comment_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("comment {comment_id}"))))?;
    Ok(Json(updated))
}

async fn delete_comment(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::CommentWrite)
        .map_err(ApiError::from_missing_cap)?;
    let comment_id = parse_id(id_str, "comment id")?;
    state
        .commands
        .dispatch(
            Command::DeleteComment { id: comment_id },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── Token admin handlers ──────────────────────────────────────────────────────

#[derive(Serialize)]
struct SweepDocumentsResponse {
    swept: usize,
}

async fn sweep_orphan_documents(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
) -> Result<Json<SweepDocumentsResponse>, ApiError> {
    auth.require(Capability::Admin)
        .map_err(ApiError::from_missing_cap)?;
    let swept = state
        .commands
        .handler()
        .sweep_orphan_documents(daruma_shared::time::now())
        .await
        .map_err(ApiError::from)?;
    Ok(Json(SweepDocumentsResponse { swept }))
}

#[derive(Deserialize)]
struct CreateTokenBody {
    kind: TokenKind,
    agent_id: AgentId,
    #[serde(default)]
    projects: Option<ProjectFilter>,
    /// Bit-encoded capability mask. Default: empty mask (read-only-by-omission).
    #[serde(default)]
    capabilities: Capabilities,
    #[serde(default = "default_rate_limit")]
    rate_limit_per_min: u32,
    #[serde(default)]
    expires_in_days: Option<i64>,
}

fn default_rate_limit() -> u32 {
    60
}

#[derive(Serialize)]
struct CreatedTokenResponse {
    /// Plaintext token — returned **only** on creation, never again.
    secret: String,
    token: daruma_auth::ApiToken,
}

async fn create_token(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<CreateTokenBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TokenWrite)
        .map_err(ApiError::from_missing_cap)?;

    let expired_at = body
        .expires_in_days
        .map(|days| daruma_shared::time::now() + chrono::Duration::days(days));

    let spec = NewTokenSpec {
        kind: body.kind,
        agent_id: body.agent_id,
        scope: TokenScope {
            projects: body.projects.unwrap_or(ProjectFilter::All),
            capabilities: body.capabilities,
        },
        rate_limit_per_min: body.rate_limit_per_min,
        expired_at,
    };

    let secret = generate(spec).map_err(ApiError::from)?;
    state
        .tokens
        .insert(secret.record.clone())
        .await
        .map_err(ApiError::from)?;

    Ok((
        StatusCode::CREATED,
        Json(CreatedTokenResponse {
            secret: secret.plaintext,
            token: secret.record,
        }),
    ))
}

#[derive(Deserialize)]
struct ListTokensQuery {
    #[serde(default)]
    agent_id: Option<AgentId>,
}

async fn list_tokens(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ListTokensQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TokenRead)
        .map_err(ApiError::from_missing_cap)?;

    let tokens = match q.agent_id {
        Some(id) => state
            .tokens
            .list_for_agent(id)
            .await
            .map_err(ApiError::from)?,
        None => {
            // No filter — only admin tokens may see all.
            auth.require(Capability::Admin)
                .map_err(ApiError::from_missing_cap)?;
            state
                .tokens
                .list_for_agent(auth.agent_id)
                .await
                .map_err(ApiError::from)?
        }
    };
    Ok(Json(tokens))
}

async fn revoke_token(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TokenWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(&id_str, "token id")?;
    let revoked = state.tokens.revoke(id).await.map_err(ApiError::from)?;
    if revoked {
        state.hub.notify_token_revoked(id);
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::from(CoreError::not_found(format!(
            "token {id_str}"
        ))))
    }
}

// ── Agent inbox handlers ──────────────────────────────────────────────────────

#[derive(Deserialize)]
struct InboxQuery {
    /// Return events with `seq > since` (default: the cursor stored in
    /// `agent_acks`, or 0 if absent).
    #[serde(default)]
    since: Option<u64>,
    /// Max events per response (cap 1000; default 100).
    #[serde(default = "default_inbox_max")]
    max: usize,
    /// Long-poll window in seconds (cap 60; default 0 — return immediately).
    #[serde(default)]
    long_poll: u64,
}

fn default_inbox_max() -> usize {
    100
}

fn parse_agent_id(s: &str) -> Result<AgentId, ApiError> {
    parse_id(s, "agent id")
}

fn require_self_or_admin(auth: &AuthContext, agent_id: AgentId) -> Result<(), ApiError> {
    if auth.agent_id == agent_id || auth.scope.capabilities.has(Capability::Admin) {
        Ok(())
    } else {
        Err(ApiError::from(CoreError::forbidden(
            "token may only access its own agent inbox",
        )))
    }
}

async fn agent_inbox(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(agent_id_str): Path<String>,
    Query(q): Query<InboxQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let agent_id = parse_agent_id(&agent_id_str)?;
    require_self_or_admin(&auth, agent_id)?;

    let cursor = state
        .inbox
        .get_cursor(agent_id)
        .await
        .map_err(ApiError::from)?;
    let since = q.since.unwrap_or(cursor);
    let max = q.max.clamp(1, 1000);

    // First pass — return whatever is already there.
    let initial = state
        .store
        .load_since(since, max)
        .await
        .map_err(ApiError::from)?;
    if !initial.is_empty() {
        return Ok(Json(initial));
    }

    if q.long_poll == 0 {
        return Ok(Json(initial));
    }

    // Long-poll: wait for either a new event or the deadline (cap 60s).
    let wait = std::time::Duration::from_secs(q.long_poll.min(60));
    let mut rx = state.hub.subscribe();

    let parked = tokio::time::timeout(wait, async {
        loop {
            match rx.recv().await {
                Ok(env) if env.seq > since => return Some(env),
                Ok(_) => continue, // an older event slipped through — ignore
                // Treat both `Lagged` and `Closed` as "give up waiting" —
                // the client will re-poll and pick up history from the
                // store on the next call.
                Err(_) => return None,
            }
        }
    })
    .await
    .ok()
    .flatten();

    let out: Vec<_> = parked.into_iter().collect();
    Ok(Json(out))
}

#[derive(Deserialize)]
struct AckBody {
    up_to_seq: u64,
}

#[derive(serde::Serialize)]
struct AckResponse {
    last_acked_seq: u64,
}

async fn agent_inbox_ack(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(agent_id_str): Path<String>,
    Json(body): Json<AckBody>,
) -> Result<impl IntoResponse, ApiError> {
    let agent_id = parse_agent_id(&agent_id_str)?;
    require_self_or_admin(&auth, agent_id)?;
    let new_cursor = state
        .inbox
        .ack(agent_id, body.up_to_seq)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(AckResponse {
        last_acked_seq: new_cursor,
    }))
}

// ── Webhook admin handlers ────────────────────────────────────────────────────

async fn create_webhook(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<NewWebhook>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::WebhookWrite)
        .map_err(ApiError::from_missing_cap)?;
    if body.url.trim().is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "webhook url must not be empty",
        )));
    }
    if body.secret.trim().is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "webhook secret must not be empty",
        )));
    }
    let webhook = body.into_webhook();
    state
        .webhooks
        .insert(webhook.clone())
        .await
        .map_err(ApiError::from)?;
    Ok((StatusCode::CREATED, Json(webhook.redacted())))
}

async fn list_webhooks(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::WebhookRead)
        .map_err(ApiError::from_missing_cap)?;
    let list = state.webhooks.list_all().await.map_err(ApiError::from)?;
    Ok(Json(
        list.into_iter().map(|w| w.redacted()).collect::<Vec<_>>(),
    ))
}

async fn patch_webhook(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(patch): Json<WebhookPatch>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::WebhookWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(&id_str, "webhook id")?;
    let updated = state
        .webhooks
        .patch(id, patch)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("webhook {id_str}"))))?;
    Ok(Json(updated.redacted()))
}

async fn delete_webhook(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::WebhookWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(&id_str, "webhook id")?;
    let removed = state.webhooks.delete(id).await.map_err(ApiError::from)?;
    if removed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::from(CoreError::not_found(format!(
            "webhook {id_str}"
        ))))
    }
}

// ── helpers ───────────────────────────────────────────────────────────────────

/// Derive the [`Actor`] to attribute to a dispatched command.
///
/// - `actor_strict` feature **enabled**: always use the token-derived actor
///   (Bot → `Agent`, Pat/Svc → `User`), ignoring any client-supplied override.
/// - `actor_strict` feature **disabled** (default): prefer `client_actor` when
///   `Some`, fall back to the token-derived actor.  Preserves legacy behaviour
///   for callers that do not yet supply an explicit actor.
///
/// The MCP client of the request (`auth.client`, from the `X-Daruma-Client`
/// header) is attributed in both modes: the token-derived actor carries it,
/// and without `actor_strict` a client-supplied actor that names no `client`
/// gets it filled in (a supplied `client` is kept). Attribution only — it
/// does not authenticate the user or agent. See
/// `docs/architecture-policy.ru.md` §2.1, §2.3.
fn actor_from(auth: &AuthContext, client_actor: Option<Actor>) -> Actor {
    #[cfg(feature = "actor_strict")]
    {
        let _ = client_actor;
        auth.actor()
    }
    #[cfg(not(feature = "actor_strict"))]
    {
        client_actor
            .map(|actor| actor.or_client(auth.client.as_deref()))
            .unwrap_or_else(|| auth.actor())
    }
}

/// Called after each transport's capability and project-scope checks.
pub(crate) async fn dispatch_session_command(
    state: &AppState,
    auth: &AuthContext,
    command: Command,
    supplied_actor: Option<Actor>,
) -> daruma_shared::Result<daruma_core::lifecycle_gate::DispatchOutcome> {
    let admin = auth.scope.capabilities.has(Capability::Admin);
    let session_authored = match &command {
        Command::MaterializePlan { .. } | Command::CompleteTask { note: Some(_), .. } => true,
        Command::CreateTask { task } => !task.acceptance_criteria.is_empty(),
        Command::SplitTask { subtasks, .. } => {
            subtasks.iter().any(|t| !t.acceptance_criteria.is_empty())
        }
        Command::CreateWorkUnit { work_unit } => !work_unit.acceptance.is_empty(),
        Command::RecordEvidence { .. } => true,
        _ => false,
    };
    let actor = if session_authored {
        auth.actor()
    } else {
        actor_from(auth, supplied_actor)
    };
    if session_authored && auth.scope.capabilities.has(Capability::ProjectWrite) {
        return state
            .commands
            .handler()
            .handle_with_session_evidence(command, actor, auth.agent_id, admin)
            .await;
    }
    state
        .commands
        .dispatch_authenticated_with_warnings(command, actor, auth.agent_id, admin)
        .await
}

fn capability_for_command(cmd: &Command) -> Capability {
    match cmd {
        Command::CreateTask { .. }
        | Command::UpdateTask { .. }
        | Command::CompleteTask { .. }
        | Command::DeleteTask { .. }
        | Command::SetStatus { .. }
        | Command::SetPriority { .. }
        | Command::AdvancePipeline { .. }
        | Command::ClosePipelineStage { .. }
        | Command::SplitTask { .. }
        | Command::BulkSetStatus { .. } => Capability::TaskWrite,
        Command::CreateProject { .. }
        | Command::UpdateProjectSettings { .. }
        | Command::UpdateProject { .. }
        | Command::DeleteProject { .. }
        // Lifecycle rules are project/tenant-scoped configuration; evidence is
        // recorded against the same scopes.
        | Command::CreateRule { .. }
        | Command::UpdateRule { .. }
        | Command::DisableRule { .. }
        | Command::DeleteRule { .. }
        | Command::RecordEvidence { .. }
        // Artifact registry (P4) — project-scoped write surface.
        | Command::RegisterArtifact { .. }
        | Command::UpdateArtifact { .. }
        | Command::CommitArtifactWrite { .. }
        | Command::DeprecateArtifact { .. }
        | Command::AddArtifactRelation { .. }
        | Command::RemoveArtifactRelation { .. }
        | Command::AssignArtifactOwner { .. }
        | Command::ChangeArtifactStatus { .. }
        | Command::ProposeRoleArtifact { .. }
        | Command::SetRoleArtifactStatus { .. } => Capability::ProjectWrite,
        Command::RecordAgentAction { .. } => Capability::AgentDispatch,
        Command::AddComment { .. }
        | Command::EditComment { .. }
        | Command::DeleteComment { .. } => Capability::CommentWrite,
        // Plan commands
        Command::CreatePlan { .. }
        | Command::MaterializePlan { .. }
        | Command::ExtendSource { .. }
        | Command::UpdatePlan { .. }
        | Command::AmendPlanTask { .. }
        | Command::ArchivePlan { .. }
        | Command::DeletePlan { .. }
        | Command::AddPlanTask { .. }
        | Command::RemovePlanTask { .. }
        | Command::ReorderPlan { .. }
        | Command::SetPlanGoal { .. }
        | Command::SetPlanStatus { .. }
        | Command::BulkAttachToPlan { .. } => Capability::PlanWrite,
        // Run + signal + claim commands
        Command::StartRun { .. }
        | Command::RunStartStep { .. }
        | Command::RunFinishStep { .. }
        | Command::CompleteRun { .. }
        | Command::FailRun { .. }
        | Command::AbortRun { .. }
        | Command::AppendRunNote { .. }
        | Command::SendRunSignal { .. }
        | Command::RespondRunSignal { .. }
        | Command::AcquireClaim { .. }
        | Command::ReleaseClaim { .. }
        | Command::ReserveFiles { .. }
        | Command::ReleaseFiles { .. }
        | Command::CompleteWorkUnit { .. }
        | Command::ReleaseWorkUnit { .. }
        | Command::SetWorkUnitStatus { .. }
        // Handoff contracts are agent-plane coordination, same as the other
        // work-unit lifecycle commands.
        | Command::RequestHandoff { .. }
        | Command::AcceptHandoff { .. }
        | Command::RejectHandoff { .. } => Capability::RunWrite,
        Command::CreateWorkUnit { .. } => Capability::TaskWrite,
        // Agent session commands
        Command::StartAgentSession { .. }
        | Command::EndAgentSession { .. }
        | Command::UpdateAgentSessionPlan { .. }
        | Command::AttachSessionArtifact { .. } => Capability::AgentDispatch,
        // Relation commands (§3.2)
        Command::LinkTasks { .. } | Command::UnlinkTasks { .. } => Capability::TaskRelationWrite,
        // Document commands (PR1)
        Command::CreateDocument { .. }
        | Command::ReplaceDocumentContent { .. }
        | Command::AppendDocumentContent { .. }
        | Command::RenameDocument { .. }
        | Command::ArchiveDocument { .. }
        | Command::SetDocumentStatus { .. }
        | Command::LinkDocumentToTask { .. } => Capability::DocumentWrite,
    }
}

// ── Plan handlers (W3.1) ──────────────────────────────────────────────────────

#[derive(Deserialize)]
struct CreatePlanBody {
    plan: NewPlan,
    #[serde(default)]
    external_ref: Option<(String, String, String)>,
}

async fn create_plan(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<CreatePlanBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanWrite)
        .map_err(ApiError::from_missing_cap)?;
    // Warnings carry the ADR-0009 source-policy findings (missing source,
    // channel mismatch, auto-parent), same channel as materialize.
    let outcome = state
        .commands
        .dispatch_with_warnings(
            Command::CreatePlan {
                plan: body.plan,
                external_ref: body.external_ref,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let envs = outcome.events;
    let plan_id = envs
        .iter()
        .find_map(|e| match &e.payload {
            Event::PlanCreated { plan } => Some(plan.id),
            _ => None,
        })
        .ok_or_else(|| ApiError::from(CoreError::storage("expected PlanCreated event")))?;
    let last = envs.last();
    Ok((
        StatusCode::CREATED,
        Json(MutationResponse {
            success: true,
            event_id: last.map(|e| e.id),
            event_seq: last.map(|e| e.seq),
            data: serde_json::json!({ "plan_id": plan_id }),
            warnings: outcome.warnings,
            client_command_id: None,
        }),
    ))
}

#[derive(Deserialize)]
struct UpdatePlanBody {
    patch: PlanPatch,
}

async fn update_plan(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<UpdatePlanBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanWrite)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    let envs = state
        .commands
        .dispatch(
            Command::UpdatePlan {
                id: plan_id,
                patch: body.patch,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "plan_id": plan_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

async fn get_plan(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Query(root): Query<ContextRootQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanRead)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_plan_ref(&id_str)?;
    let mut tx = state.plans.begin_read().await.map_err(ApiError::from)?;
    if let Some(task) = root.root_task_id {
        use daruma_api_dto::query::{AccessVia, OwnerRef, ReadContext, RootRef};
        if !daruma_storage::PlanRepo::context_contains(
            &mut *tx,
            &auth,
            &task.to_string(),
            &plan_id.to_string(),
        )
        .await?
        {
            return Err(project_access_denied());
        }
        let plan = daruma_storage::PlanRepo::get_on(&mut *tx, plan_id)
            .await?
            .ok_or_else(project_access_denied)?;
        let owner_ref = OwnerRef::from_stored(&json!(plan.owner));
        let context = ReadContext {
            root_ref: RootRef::Task(task),
            owner_ref,
            is_foreign: owner_ref.is_foreign(auth.user_principal().map(|id| id.as_uuid())),
            access_via: AccessVia::LinkedContext,
            owner_link: plan.source_ref.as_deref().map(plan_source_link),
        };
        return Ok(Json(json!({"plan": plan,"read_context":context})));
    }
    let plan = daruma_storage::PlanRepo::get_on(&mut *tx, plan_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("plan {id_str}"))))?;
    require_project_scope(&auth, Some(plan.project_id))?;
    let plan_revision = daruma_storage::finding_dispute::plan_revision(&mut tx, plan_id)
        .await
        .map_err(ApiError::from)?;
    drop(tx);
    let progress = state
        .plans
        .get_progress(plan_id)
        .await
        .map_err(ApiError::from)?;
    let latest_activity_at = state
        .plans
        .latest_activity_at(plan_id)
        .await
        .map_err(ApiError::from)?
        .unwrap_or(plan.updated_at);
    let mut body = serde_json::json!({
        "plan": plan,
        "plan_revision": plan_revision,
        "progress": progress,
        "slug": plan_url_slug(&plan),
        "latest_activity_at": latest_activity_at,
    });
    if let Some(chain) = source_chain_json(&state, plan.source_ref.as_deref()).await? {
        body["source_chain"] = chain;
    }
    Ok(Json(body))
}

/// ADR-0009 `source_chain` of one start ref; `None` without a ref.
async fn source_chain_json(
    state: &AppState,
    source_ref: Option<&str>,
) -> Result<Option<Value>, ApiError> {
    let Some(source_ref) = source_ref else {
        return Ok(None);
    };
    let chain = state
        .plans
        .source_chain(source_ref)
        .await
        .map_err(ApiError::from)?;
    Ok(Some(chain_json(source_ref, chain)))
}

/// A chain, nearest first, as `[{ref,label,occurred_at,note}]` (absent
/// fields omitted). A ref with no stored node — a plan from before the
/// chain — is a one-node chain.
fn chain_json(source_ref: &str, chain: Vec<daruma_domain::SourceNode>) -> Value {
    if chain.is_empty() {
        return json!([{ "ref": source_ref }]);
    }
    Value::Array(
        chain
            .into_iter()
            .map(|node| {
                let mut row = json!({
                    "ref": node.source_ref,
                    "label": node.label,
                    "occurred_at": node.occurred_at,
                    "note": node.note,
                });
                if let Some(row) = row.as_object_mut() {
                    row.retain(|_, v| !v.is_null());
                }
                row
            })
            .collect(),
    )
}

#[derive(Deserialize)]
struct ExtendSourceBody {
    #[serde(default)]
    plan_id: Option<PlanId>,
    #[serde(rename = "ref", default)]
    source_ref: Option<String>,
    #[serde(default)]
    source: Option<daruma_domain::SourceInput>,
    #[serde(default)]
    upstream: Vec<daruma_domain::SourceInput>,
}

/// `POST /v1/sources/extend` — ADR-0009: give a source-less plan its source
/// chain, or attach `upstream` to the top of a chain (by `plan_id` or
/// `ref`). Fill-only. Returns the resulting chain, nearest first.
async fn extend_source(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<ExtendSourceBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanWrite)
        .map_err(ApiError::from_missing_cap)?;
    let start_ref = body
        .source_ref
        .as_deref()
        .map(daruma_domain::normalize_source_ref)
        .transpose()
        .map_err(|e| ApiError::from(CoreError::validation(e)))?;
    let outcome = state
        .commands
        .dispatch_with_warnings(
            Command::ExtendSource {
                plan_id: body.plan_id,
                source_ref: body.source_ref,
                source: body.source,
                upstream: body.upstream,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let start_ref = match (start_ref, body.plan_id) {
        (Some(start), _) => Some(start),
        (None, Some(plan_id)) => state
            .plans
            .get(plan_id)
            .await
            .map_err(ApiError::from)?
            .and_then(|plan| plan.source_ref),
        (None, None) => None,
    };
    let envs = outcome.events;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: json!({
            "source_chain": source_chain_json(&state, start_ref.as_deref()).await?.unwrap_or(json!([])),
        }),
        warnings: outcome.warnings,
        client_command_id: None,
    }))
}

fn parse_plan_ref(raw: &str) -> Result<PlanId, ApiError> {
    if let Ok(id) = raw.parse::<PlanId>() {
        return Ok(id);
    }

    if let Some((_, id_part)) = raw.rsplit_once("-pln_") {
        return format!("pln_{id_part}")
            .parse::<PlanId>()
            .map_err(|_| ApiError::from(CoreError::validation(format!("invalid plan id: {raw}"))));
    }

    if raw.len() > 36 {
        let (slug_part, id_part) = raw.split_at(raw.len() - 36);
        if slug_part.ends_with('-') {
            if let Ok(id) = id_part.parse::<PlanId>() {
                return Ok(id);
            }
        }
    }

    Err(ApiError::from(CoreError::validation(format!(
        "invalid plan id: {raw}"
    ))))
}

fn plan_url_slug(plan: &Plan) -> String {
    format!("{}-{}", slugify_title(&plan.title), plan.id.as_uuid())
}

#[derive(Deserialize, Default)]
struct PlanProgressQuery {
    session_id: Option<String>,
}

async fn get_plan_progress(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Query(query): Query<PlanProgressQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanRead)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    require_plan_scope(&state, &auth, plan_id).await?;

    let mut summary = state
        .plans
        .get_progress_summary(plan_id)
        .await
        .map_err(ApiError::from)?;

    let resolver = NextTaskResolver {
        plans: state.plans.as_ref() as &dyn PlanRepository,
        tasks: state.tasks.as_ref(),
        claims: state.claims.as_ref(),
        relations: Some(state.relations.as_ref()),
    };
    let session_id = selection_session(&state, &auth, query.session_id).await?;
    let (candidate, observation) = resolver
        .observe_for_session(plan_id, RunId::new(), auth.agent_id, None, session_id)
        .await
        .map_err(ApiError::from)?;
    summary.next_ready = candidate.map(|next| next.task_id);

    let mut response = serde_json::to_value(&summary)
        .map_err(|err| ApiError::from(CoreError::serde(err.to_string())))?;
    response["selection_candidate"] = json!(summary.next_ready);
    response["selection_context"] = selection_context(auth.agent_id, session_id);
    response["selection_observation"] = json!(observation);
    response["content_policy"] = json!("not_evaluated");
    response["snapshot_consistency"] = json!("not_atomic");
    Ok(Json(response))
}

async fn get_plan_graph(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanRead)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    require_plan_scope(&state, &auth, plan_id).await?;
    let graph = plan_readiness::plan_graph(&state.plans, &state.tasks, &state.relations, plan_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(graph))
}

async fn get_plan_fanout(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanRead)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    require_plan_scope(&state, &auth, plan_id).await?;
    let waves = plan_readiness::plan_fanout(&state.plans, &state.tasks, &state.relations, plan_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(waves))
}

async fn selection_session(
    state: &AppState,
    auth: &AuthContext,
    raw: Option<String>,
) -> Result<Option<AgentSessionId>, ApiError> {
    let Some(raw) = raw else { return Ok(None) };
    let id = parse_id(raw, "session id")?;
    let session = state.sessions.get(id).await.map_err(ApiError::from)?;
    if !session
        .is_some_and(|session| session.agent_id == auth.agent_id && session.ended_at.is_none())
    {
        return Err(ApiError::from(CoreError::validation("invalid session")));
    }
    Ok(Some(id))
}

fn selection_context(agent_id: AgentId, session_id: Option<AgentSessionId>) -> serde_json::Value {
    json!({"agent_id": agent_id, "session_id": session_id, "rules": "not_consulted", "consistency": "resolver_observation_non_atomic"})
}

async fn get_can_start(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Query(query): Query<PlanProgressQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let task_id = parse_id(id_str, "task id")?;
    require_task_scope(&state, &auth, task_id).await?;
    // The question this endpoint answers is "would `set_status in_progress`
    // succeed", so it has to consult the same rule gate that transition does.
    let handler = state.commands.handler();
    let actor = actor_from(&auth, None);
    let gate = handler
        .lifecycle_gate
        .as_ref()
        .map(|gate| (gate.as_ref(), &actor));
    let readiness = plan_readiness::can_start(&state.tasks, &state.relations, gate, task_id)
        .await
        .map_err(ApiError::from)?;
    // Relation blockers are a readiness policy, not a start-transition gate.
    // Terminal tasks can emit additional reopen events, which this preflight
    // does not evaluate, so do not claim a transition result for them.
    let transition_allowed = if readiness.reason == "terminal_task" {
        None
    } else {
        Some(readiness.rule_blockers.is_empty())
    };
    let current_claim = state
        .claims
        .get_active_for_task(task_id)
        .await
        .map_err(ApiError::from)?;
    let claimed_by_other = current_claim
        .as_ref()
        .is_some_and(|claim| claim.agent_id != auth.agent_id);
    let session_id = selection_session(&state, &auth, query.session_id).await?;
    let resolver = NextTaskResolver {
        plans: state.plans.as_ref() as &dyn PlanRepository,
        tasks: state.tasks.as_ref(),
        claims: state.claims.as_ref(),
        relations: Some(state.relations.as_ref()),
    };
    let mut membership = Vec::new();
    let can_read_plans = auth.require(Capability::PlanRead).is_ok();
    for plan in if can_read_plans {
        state
            .plans
            .list_plans_for_task(task_id)
            .await
            .map_err(ApiError::from)?
    } else {
        Vec::new()
    } {
        match project_scope::plan(&state, &auth, plan.id).await {
            Ok(()) => {}
            Err(ApiError(CoreError::Forbidden(_))) => continue,
            Err(err) => return Err(err),
        }
        let (candidate, observation) = resolver
            .observe_for_session(plan.id, RunId::new(), auth.agent_id, None, session_id)
            .await
            .map_err(ApiError::from)?;
        membership.push(json!({"plan_id": plan.id, "title": plan.title, "status": plan.status, "selection_candidate": candidate.map(|next| next.task_id), "selection_observation": observation}));
    }
    let mut response = serde_json::to_value(readiness)
        .map_err(|err| ApiError::from(CoreError::serde(err.to_string())))?;
    response["plan_membership"] = json!(membership);
    response["membership_scope"] = json!(if can_read_plans {
        "visible_plans"
    } else {
        "unavailable"
    });
    response["selection_context"] = selection_context(auth.agent_id, session_id);
    response["transition_allowed"] = json!(transition_allowed);
    response["transition_scope"] = json!("lifecycle_rules_only");
    response["content_policy"] = json!("not_evaluated");
    response["current_claim"] =
        requester_claim_projection(state.projects.pool(), current_claim, auth.agent_id)
            .await
            .map_err(ApiError::from)?;
    if claimed_by_other {
        response["ready"] = json!(false);
        response["reason"] = json!("claimed_by_other");
    }
    Ok(Json(response))
}

/// `GET /v1/tasks/{id}/plans` — every plan that contains this task.
///
/// Backed by `idx_plan_tasks_task` (migration 0008), so the join is
/// bounded even with 10k+ tasks. Returns plans verbatim; callers that
/// only need title/status pick those fields off the response.
async fn list_task_plans(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanRead)
        .map_err(ApiError::from_missing_cap)?;
    let task_id = parse_id(&id_str, "task id")?;
    let mut tx = state.plans.begin_read().await?;
    readable_root_task(&mut tx, &auth, task_id, &id_str).await?;
    let mut plans = daruma_storage::PlanRepo::list_plans_for_task_on(&mut *tx, task_id).await?;
    // Reading via a task grants access to member plans only if both reads are allowed.
    if auth.require(Capability::TaskRead).is_err() {
        plans.retain(|p| project_visible(&auth, Some(p.project_id)));
    }
    Ok(Json(plans))
}

#[derive(Deserialize, Default)]
struct ListPlansQuery {
    /// Project id, or `all` for every project the token may read. Required
    /// unless `source` is given.
    project_id: Option<String>,
    /// **Required.** Single status, comma-separated list, or `all`.
    status: Option<String>,
    /// Max rows to return. Omitted returns every matching row.
    limit: Option<usize>,
    /// Opaque cursor from a previous paged response.
    cursor: Option<String>,
    /// Return `{items,next_cursor,has_more}` instead of the legacy array.
    page: Option<bool>,
    /// ADR-0009: plans whose source chain contains this node anywhere
    /// (normalised). Without `project_id`, spans every project.
    source: Option<String>,
    /// ADR-0009: plans whose nearest source has this scheme.
    channel: Option<String>,
    /// Attach each row's `source_chain`.
    source_chain: Option<bool>,
}

/// Parse the required plan `status` query parameter.
///
/// `all` → `Ok(None)` (no status predicate). Otherwise returns the parsed
/// statuses for an `IN (...)` filter.
fn parse_plan_status_filter(raw: Option<&str>) -> Result<Option<Vec<PlanStatus>>, ApiError> {
    let Some(raw) = raw else {
        return Err(ApiError::from(CoreError::validation(
            "status is required (e.g. status=active, status=draft,active, or status=all)",
        )));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "status is required (e.g. status=active, status=draft,active, or status=all)",
        )));
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(None);
    }

    let mut out: Vec<PlanStatus> = Vec::new();
    for token in trimmed.split(',') {
        let t = token.trim();
        if t.is_empty() {
            continue;
        }
        let parsed = match t {
            "draft" => PlanStatus::Draft,
            "active" => PlanStatus::Active,
            "completed" => PlanStatus::Completed,
            "abandoned" => PlanStatus::Abandoned,
            other => {
                return Err(ApiError::from(CoreError::validation(format!(
                    "unknown plan status: {other}"
                ))))
            }
        };
        if !out.contains(&parsed) {
            out.push(parsed);
        }
    }
    if out.is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "status filter is empty after trimming",
        )));
    }
    Ok(Some(out))
}

async fn list_plans(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ListPlansQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanRead)
        .map_err(ApiError::from_missing_cap)?;

    let status_filter = parse_plan_status_filter(q.status.as_deref())?;

    // `project_id=all` spans every project; like a source without
    // `project_id`, the token-scope filter below drops foreign plans before
    // pagination.
    let all_projects = q.project_id.as_deref() == Some("all");
    let project_id = match q.project_id.as_deref() {
        None | Some("all") => None,
        Some(pid) => {
            let project_id = parse_id(pid, "project id")?;
            require_project_scope(&auth, Some(project_id))?;
            Some(project_id)
        }
    };
    let mut plans = match (project_id, q.source.as_deref()) {
        // ADR-0009: the node anywhere in the chain, filtered in SQL; without
        // `project_id` it spans projects.
        (project_id, Some(source)) => {
            let source = daruma_domain::normalize_source_ref(source)
                .map_err(|e| ApiError::from(CoreError::validation(e)))?;
            let mut found = state
                .plans
                .list_by_source(project_id, &source)
                .await
                .map_err(ApiError::from)?;
            if let Some(statuses) = &status_filter {
                found.retain(|p| statuses.contains(&p.status));
            }
            found
        }
        (Some(project_id), None) => state
            .plans
            .list_by_project(project_id, status_filter.as_deref())
            .await
            .map_err(ApiError::from)?,
        (None, None) if all_projects => {
            let mut found = state.plans.list_all(None).await.map_err(ApiError::from)?;
            if let Some(statuses) = &status_filter {
                found.retain(|p| statuses.contains(&p.status));
            }
            found
        }
        (None, None) => {
            return Err(ApiError::from(CoreError::validation(
                "project_id is required (a project id, or `all` for every readable project)",
            )))
        }
    };
    plans.retain(|plan| auth.scope.projects.allows(Some(plan.project_id)));
    if let Some(channel) = q.channel.as_deref().map(str::trim) {
        plans.retain(|p| {
            p.source_ref.as_deref().is_some_and(|r| {
                r.split(':')
                    .next()
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case(channel))
            })
        });
    }
    plans.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.to_string().cmp(&b.id.to_string()))
    });
    let body = if wants_page(q.page, q.cursor.as_deref()) {
        let limit = page_collection_limit(q.limit, plans.len());
        json!(page_by_id(plans, q.cursor.as_deref(), limit, |plan| plan
            .id
            .to_string(),))
    } else {
        if let Some(limit) = collection_limit(q.limit) {
            plans.truncate(limit);
        }
        json!(plans)
    };
    if !q.source_chain.unwrap_or(false) {
        return Ok(Json(body));
    }
    let mut body = body;
    let rows = match body.get("items") {
        Some(items) => items,
        None => &body,
    };
    let starts: Vec<String> = rows
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["source_ref"].as_str().map(str::to_string))
        .collect();
    if !matches!(auth.scope.projects, ProjectFilter::All) {
        for source in &starts {
            project_scope::source_scope(&state, &auth, source).await?;
        }
    }
    let chains = state
        .plans
        .source_chains(&starts)
        .await
        .map_err(ApiError::from)?;
    let rows = match body.get_mut("items") {
        Some(items) => items.as_array_mut(),
        None => body.as_array_mut(),
    };
    for row in rows.into_iter().flatten() {
        if let Some(source_ref) = row["source_ref"].as_str().map(str::to_string) {
            let chain = chains.get(&source_ref).cloned().unwrap_or_default();
            row["source_chain"] = chain_json(&source_ref, chain);
        }
    }
    Ok(Json(body))
}

#[derive(Deserialize)]
struct AddPlanTaskBody {
    task_id: TaskId,
    #[serde(default)]
    position: Option<u32>,
    #[serde(default)]
    depends_on: Option<Vec<TaskId>>,
}

async fn add_plan_task(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<AddPlanTaskBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanWrite)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    let envs = state
        .commands
        .dispatch(
            Command::AddPlanTask {
                plan_id,
                task_id: body.task_id,
                position: body.position,
                depends_on: body.depends_on,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "plan_id": plan_id, "task_id": body.task_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

async fn remove_plan_task(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path((id_str, task_id_str)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanWrite)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    let task_id = parse_id(&task_id_str, "task id")?;
    let envs = state
        .commands
        .dispatch(
            Command::RemovePlanTask { plan_id, task_id },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "plan_id": plan_id, "task_id": task_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

/// `PATCH /v1/plans/{id}/tasks/{task_id}` — ADR-0007 Q1 amend path: patch the
/// plan-owned fields (title/description/project_id) of a plan member. The
/// patch must carry only plan-owned fields; execution-owned fields go through
/// their own routes.
#[derive(Deserialize)]
struct AmendPlanTaskBody {
    patch: TaskPatch,
}

async fn amend_plan_task(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path((id_str, task_id_str)): Path<(String, String)>,
    Json(body): Json<AmendPlanTaskBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanWrite)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    let task_id = parse_id(&task_id_str, "task id")?;
    let envs = state
        .commands
        .dispatch(
            Command::AmendPlanTask {
                plan_id,
                task_id,
                patch: body.patch,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "plan_id": plan_id, "task_id": task_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct ReorderPlanBody {
    order: Vec<TaskId>,
}

async fn reorder_plan(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<ReorderPlanBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanWrite)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    let envs = state
        .commands
        .dispatch(
            Command::ReorderPlan {
                plan_id,
                order: body.order,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "plan_id": plan_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

async fn archive_plan(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanWrite)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    let envs = state
        .commands
        .dispatch_authenticated(
            Command::ArchivePlan { id: plan_id },
            actor_from(&auth, None),
            auth.agent_id,
            auth.scope.capabilities.has(Capability::Admin),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "plan_id": plan_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

async fn delete_plan(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanWrite)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    let envs = state
        .commands
        .dispatch_authenticated(
            Command::DeletePlan { id: plan_id },
            actor_from(&auth, None),
            auth.agent_id,
            auth.scope.capabilities.has(Capability::Admin),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "plan_id": plan_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct SetPlanStatusBody {
    status: PlanStatus,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    override_reason: Option<String>,
}

/// `POST /v1/plans/{id}/status` — transition a plan into a different
/// lifecycle state (Draft / Active / Completed / Abandoned). Emits
/// `PlanStatusChanged`. Quick-fix surface for §3.5 — separate from the
/// metadata-only `PATCH /v1/plans/{id}` so status changes get their own
/// event semantics.
async fn set_plan_status(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<SetPlanStatusBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanWrite)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    let outcome = state
        .commands
        .dispatch_authenticated_with_warnings(
            Command::SetPlanStatus {
                plan_id,
                status: body.status,
                force: body.force,
                override_reason: body.override_reason,
            },
            actor_from(&auth, None),
            auth.agent_id,
            auth.scope.capabilities.has(Capability::Admin),
        )
        .await
        .map_err(ApiError::from)?;
    let last = outcome.events.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "plan_id": plan_id }),
        warnings: outcome.warnings,
        client_command_id: None,
    }))
}

#[derive(Deserialize, Default)]
struct NextTaskQuery {
    run_id: Option<String>,
    claim_ttl_secs: Option<u64>,
}

#[derive(Deserialize, Default)]
struct DrainNextBody {
    run_id: Option<RunId>,
    claim_ttl_secs: Option<u32>,
    session_id: Option<AgentSessionId>,
    #[serde(default, deserialize_with = "deserialize_expected_task_id")]
    expected_task_id: Option<TaskId>,
}

fn deserialize_expected_task_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<TaskId>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(serde::de::Error::custom)
}

async fn get_next_task(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Query(q): Query<NextTaskQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanRead)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    require_plan_scope(&state, &auth, plan_id).await?;
    let run_id = q
        .run_id
        .as_deref()
        .map(|s| parse_id(s, "run id"))
        .transpose()?
        .unwrap_or_else(RunId::new);
    let claim_ttl = q
        .claim_ttl_secs
        .filter(|ttl| *ttl > 0)
        .map(std::time::Duration::from_secs);

    let resolver = NextTaskResolver {
        plans: state.plans.as_ref() as &dyn PlanRepository,
        tasks: state.tasks.as_ref(),
        claims: state.claims.as_ref(),
        relations: Some(state.relations.as_ref()),
    };
    let result = resolver
        .next(plan_id, run_id, auth.agent_id, claim_ttl)
        .await
        .map_err(ApiError::from)?;

    Ok(Json(result.map(|n| {
        serde_json::json!({
            "task_id": n.task_id,
            "position": n.position,
            "claim_expires_at": n.claim_expires_at,
        })
    })))
}

/// Atomically resolve + claim the next ready task in one plan, coupling the
/// claim with an `in_progress` transition. Returns the task JSON on success, or
/// `None` when the plan has no unclaimed ready task. Shared by single-plan
/// `drain_next` and the project-wide ready drain.
/// Implicit lifecycle transition: the agent's own write moves the task, so
/// status follows what the agent did instead of what it remembered to set.
/// Work-start writes (claim, `intent`/`progress` comment, run step start,
/// evidence, git_context) take `todo → in_progress`; an `outcome` comment takes
/// `todo | in_progress → in_review`. Same `SetStatus … force` as drain:
/// relation blockers are acked, lifecycle rules stay hard. A blocked rule (or
/// any other refusal) leaves the status as it is and comes back as a warning —
/// the write that triggered it already persisted and stands. Callers without
/// `TaskWrite` never move status this way.
async fn advance_task_implicitly(
    state: &AppState,
    auth: &AuthContext,
    task_id: TaskId,
    from: &[daruma_domain::Status],
    to: daruma_domain::Status,
) -> Vec<MutationWarning> {
    if !auth.scope.capabilities.has(Capability::TaskWrite) {
        return Vec::new();
    }
    let current = match state.tasks.get(task_id).await {
        Ok(Some(task)) => task.status,
        _ => return Vec::new(),
    };
    if !from.contains(&current) {
        return Vec::new();
    }
    match state
        .commands
        .dispatch_with_warnings(
            Command::SetStatus {
                id: task_id,
                status: to,
                force: true,
                override_reason: None,
                comment: None,
            },
            actor_from(auth, None),
        )
        .await
    {
        Ok(outcome) => outcome.warnings,
        Err(err) => vec![MutationWarning {
            code: "implicit_status_blocked".into(),
            message: format!(
                "task stays {}: implicit move to {} refused: {err}",
                current.as_str(),
                to.as_str()
            ),
            details: json!({ "task_id": task_id, "status": current, "target": to }),
        }],
    }
}

/// `todo → in_progress` on a work-start write; see [`advance_task_implicitly`].
async fn start_task_implicitly(
    state: &AppState,
    auth: &AuthContext,
    task_id: TaskId,
) -> Vec<MutationWarning> {
    advance_task_implicitly(
        state,
        auth,
        task_id,
        &[daruma_domain::Status::Todo],
        daruma_domain::Status::InProgress,
    )
    .await
}

async fn drain_one_plan(
    state: &AppState,
    auth: &AuthContext,
    plan_id: PlanId,
    run_id: RunId,
    ttl_secs: u32,
    session_id: Option<AgentSessionId>,
    expected_task_id: Option<TaskId>,
) -> Result<Option<serde_json::Value>, ApiError> {
    let ttl = std::time::Duration::from_secs(ttl_secs as u64);

    // Bound retries by the plan's task count: each Busy means a competing agent
    // just claimed that candidate, and the claim-aware resolver will skip it on
    // the next pass — so at most one full sweep of the plan is ever needed.
    let max_attempts = if expected_task_id.is_some() {
        1
    } else {
        state
            .plans
            .list_tasks_ordered(plan_id)
            .await
            .map_err(ApiError::from)?
            .len()
            .max(1)
    };

    let resolver = NextTaskResolver {
        plans: state.plans.as_ref() as &dyn PlanRepository,
        tasks: state.tasks.as_ref(),
        claims: state.claims.as_ref(),
        relations: Some(state.relations.as_ref()),
    };

    for _ in 0..max_attempts {
        let candidate = match expected_task_id {
            Some(id) => DrainCandidate::Expected(ExpectedTask {
                id,
                allowed_projects: match &auth.scope.projects {
                    ProjectFilter::All => None,
                    ProjectFilter::Only { projects } => Some(projects),
                },
            }),
            None => {
                let Some(next) = resolver
                    .next_for_session(plan_id, run_id, auth.agent_id, Some(ttl), session_id)
                    .await
                    .map_err(ApiError::from)?
                else {
                    return Ok(None);
                };
                DrainCandidate::Resolved(next)
            }
        };

        let (next, outcome) = state
            .commands
            .try_acquire_claim_for_run(
                actor_from(auth, None),
                auth.agent_id,
                run_id,
                plan_id,
                candidate,
                chrono::Duration::seconds(ttl_secs as i64),
                session_id,
            )
            .await
            .map_err(ApiError::from)?;
        let (expires_at, claim_id, claim_event) = match outcome {
            RecordedClaimOutcome::Busy { .. } => continue,
            RecordedClaimOutcome::Acquired {
                expires_at,
                claim_id,
                event,
            } => (expires_at, claim_id, event),
        };
        let last = Some(&claim_event);

        // Couple the claim with a status transition (beads-style): move a ready
        // task into `in_progress` so the resolver's status filter and dashboards
        // reflect that it is being worked. The claim holder is the de-facto
        // assignee (recorded in `agent_claims`).
        if let Some(task) = state
            .tasks
            .get(next.task_id)
            .await
            .map_err(ApiError::from)?
        {
            if task.status != daruma_domain::Status::InProgress && !task.status.is_terminal() {
                let status_result = state
                    .commands
                    .dispatch(
                        Command::SetStatus {
                            id: next.task_id,
                            status: daruma_domain::Status::InProgress,
                            // Drain acks relation blockers (it picked a ready
                            // task itself); rules stay hard — no reason, so no
                            // rule override.
                            force: true,
                            override_reason: None,
                            comment: None,
                        },
                        actor_from(auth, None),
                    )
                    .await;
                if let Err(err) = status_result {
                    // Gate compensation (docs/LIFECYCLE_RULES_SPEC.md §3,
                    // invariant 7): the claim was acquired BEFORE the gated
                    // transition; release it so a rule-blocked task does not
                    // stay claimed with no work happening. Best-effort — the
                    // claim TTL remains the fallback.
                    let _ = state
                        .commands
                        .handler()
                        .release_claim(
                            actor_from(auth, None),
                            auth.agent_id,
                            next.task_id,
                            claim_id,
                        )
                        .await;
                    return Err(ApiError::from(err));
                }
            }
        }

        return Ok(Some(serde_json::json!({
            "task_id": next.task_id,
            "plan_id": plan_id,
            "run_id": run_id,
            "position": next.position,
            "claim_expires_at": expires_at,
            "claim": {
                "agent_id": auth.agent_id,
                "claim_id": claim_id,
                "event_id": last.map(|e| e.id),
                "event_seq": last.map(|e| e.seq),
            }
        })));
    }

    // Exhausted: every ready candidate was taken by a competing agent.
    Ok(None)
}

async fn start_drain_run(
    state: &AppState,
    auth: &AuthContext,
    plan_id: PlanId,
) -> Result<RunId, ApiError> {
    state
        .commands
        .dispatch_authenticated(
            Command::StartRun {
                plan_id,
                agent_id: auth.agent_id,
                parent_run_id: None,
            },
            actor_from(auth, None),
            auth.agent_id,
            auth.scope.capabilities.has(Capability::Admin),
        )
        .await
        .map_err(ApiError::from)?
        .into_iter()
        .find_map(|envelope| match envelope.payload {
            Event::RunStarted { run } => Some(run.id),
            _ => None,
        })
        .ok_or_else(|| ApiError::from(CoreError::storage("expected RunStarted event")))
}

/// Abort a run that this very drain call opened (`start_drain_run`) when the
/// call hands out no task — nothing ready, or an error. Otherwise the run stays
/// `Active` with no caller holding its id, and plan auto-close skips any plan
/// with an active run. Best-effort: the drain's own result is returned either
/// way; a caller-supplied run is never touched.
async fn abort_implicit_drain_run(
    state: &AppState,
    auth: &AuthContext,
    run_id: RunId,
    reason: &str,
) {
    if let Err(err) = state
        .commands
        .dispatch_authenticated(
            Command::AbortRun {
                run_id,
                reason: reason.to_string(),
            },
            actor_from(auth, None),
            auth.agent_id,
            auth.scope.capabilities.has(Capability::Admin),
        )
        .await
    {
        tracing::warn!(error = %err, run_id = %run_id, "implicit drain run abort failed");
    }
}

async fn drain_next_task(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<DrainNextBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanRead)
        .map_err(ApiError::from_missing_cap)?;
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    require_plan_scope(&state, &auth, plan_id).await?;
    let (run_id, implicit_run) = match body.run_id {
        Some(run_id) => {
            state
                .claims
                .validate_run_assignment(auth.agent_id, run_id, plan_id)
                .await
                .map_err(ApiError::from)?;
            (run_id, false)
        }
        None => {
            let run = start_drain_run(&state, &auth, plan_id).await;
            // A plan that stopped accepting runs cannot have a claimable head.
            if body.expected_task_id.is_some()
                && matches!(&run, Err(ApiError(CoreError::Validation(message))) if message == "plan must be Active to start a run")
            {
                return Err(ApiError::from(selection_changed()));
            }
            (run?, true)
        }
    };
    let ttl_secs = body.claim_ttl_secs.unwrap_or(300);

    let task = match drain_one_plan(
        &state,
        &auth,
        plan_id,
        run_id,
        ttl_secs,
        body.session_id,
        body.expected_task_id,
    )
    .await
    {
        Ok(Some(task)) => task,
        Ok(None) => {
            if implicit_run {
                abort_implicit_drain_run(&state, &auth, run_id, "drain_next: no ready task").await;
            }
            return Ok(Json(serde_json::Value::Null));
        }
        Err(err) => {
            if implicit_run {
                abort_implicit_drain_run(&state, &auth, run_id, "drain_next: error").await;
            }
            return Err(err);
        }
    };
    let project_id = state
        .plans
        .get(plan_id)
        .await
        .map_err(ApiError::from)?
        .map(|p| p.project_id);
    let warning = drain_open_tasks_warning(&state, &auth, project_id, &task).await?;
    Ok(Json(with_warnings(task, warning)))
}

#[derive(Deserialize)]
struct ProjectReadyQuery {
    project_id: String,
    session_id: Option<String>,
}

/// `GET /v1/ready?project_id=` — the project-wide ready pool: tasks across all
/// active plans whose dependencies are satisfied and that no other agent holds.
async fn project_ready(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ProjectReadyQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanRead)
        .map_err(ApiError::from_missing_cap)?;
    let project_id = parse_id(q.project_id, "project id")?;
    require_project_scope(&auth, Some(project_id))?;

    let plans = state
        .plans
        .list_by_project(project_id, Some(&[PlanStatus::Active]))
        .await
        .map_err(ApiError::from)?;

    let session_id = selection_session(&state, &auth, q.session_id).await?;
    let resolver = NextTaskResolver {
        plans: state.plans.as_ref() as &dyn PlanRepository,
        tasks: state.tasks.as_ref(),
        claims: state.claims.as_ref(),
        relations: Some(state.relations.as_ref()),
    };
    let mut candidates = Vec::new();
    let mut ready = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for plan in &plans {
        match project_scope::plan(&state, &auth, plan.id).await {
            Ok(()) => {
                let (candidate, observation) = resolver
                    .observe_for_session(plan.id, RunId::new(), auth.agent_id, None, session_id)
                    .await
                    .map_err(ApiError::from)?;
                candidates.push(json!({"plan_id": plan.id, "task_id": candidate.map(|next| next.task_id), "selection_observation": observation}));
            }
            Err(ApiError(CoreError::Forbidden(_))) => continue,
            Err(err) => return Err(err),
        }
        let waves =
            plan_readiness::plan_fanout(&state.plans, &state.tasks, &state.relations, plan.id)
                .await
                .map_err(ApiError::from)?;
        if let Some(wave0) = waves.first() {
            for task_id in &wave0.tasks {
                // Wave 0 is graph readiness only; like the drain resolver,
                // an inbox task still waits for the owner's triage, so it is
                // not ready for an agent.
                let inbox = state
                    .tasks
                    .get(*task_id)
                    .await
                    .map_err(ApiError::from)?
                    .is_some_and(|task| task.status == daruma_domain::Status::Inbox);
                if !inbox
                    && seen.insert(*task_id)
                    && state
                        .claims
                        .is_claimed_by_other(*task_id, auth.agent_id)
                        .await
                        .map_err(ApiError::from)?
                        .is_none()
                {
                    ready.push(serde_json::json!({ "task_id": task_id, "plan_id": plan.id }));
                }
            }
        }
    }

    Ok(Json(serde_json::json!({
        "ready": ready,
        "selection_candidates": candidates,
        "selection_scope": "visible_plans",
        "selection_context": selection_context(auth.agent_id, session_id),
        "semantics": "graph_preview",
        "content_policy": "not_evaluated",
        "snapshot_consistency": "not_atomic"
    })))
}

/// `POST /v1/ready/drain?project_id=` — atomically claim the next ready task
/// across the project's active plans. N agents calling this concurrently each
/// get a distinct task.
async fn project_ready_drain(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ProjectReadyQuery>,
    Json(body): Json<DrainNextBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::PlanRead)
        .map_err(ApiError::from_missing_cap)?;
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    if body.expected_task_id.is_some() {
        return Err(ApiError::from(CoreError::validation(
            "expected_task_id requires a plan drain",
        )));
    }
    let project_id = parse_id(q.project_id, "project id")?;
    require_project_scope(&auth, Some(project_id))?;
    let ttl_secs = body.claim_ttl_secs.unwrap_or(300);

    let supplied_run = match body.run_id {
        Some(run_id) => Some((
            run_id,
            state
                .claims
                .resolve_run_assignment(auth.agent_id, run_id)
                .await
                .map_err(ApiError::from)?,
        )),
        None => None,
    };

    let plans = state
        .plans
        .list_by_project(project_id, Some(&[PlanStatus::Active]))
        .await
        .map_err(ApiError::from)?;

    if let Some((_, plan_id)) = supplied_run {
        if !plans.iter().any(|plan| plan.id == plan_id) {
            return Err(ApiError::from(CoreError::conflict(
                "run plan does not belong to the requested project",
            )));
        }
    }

    for plan in &plans {
        let (run_id, implicit_run) = match supplied_run {
            Some((run_id, run_plan_id)) if run_plan_id == plan.id => (run_id, false),
            Some(_) => continue,
            None => (start_drain_run(&state, &auth, plan.id).await?, true),
        };
        match drain_one_plan(
            &state,
            &auth,
            plan.id,
            run_id,
            ttl_secs,
            body.session_id,
            None,
        )
        .await
        {
            Ok(Some(task)) => {
                let warning =
                    drain_open_tasks_warning(&state, &auth, Some(project_id), &task).await?;
                return Ok(Json(with_warnings(task, warning)));
            }
            // This plan had nothing for us: drop the run opened for it before
            // trying the next plan.
            Ok(None) => {
                if implicit_run {
                    abort_implicit_drain_run(&state, &auth, run_id, "ready_drain: no ready task")
                        .await;
                }
            }
            Err(err) => {
                if implicit_run {
                    abort_implicit_drain_run(&state, &auth, run_id, "ready_drain: error").await;
                }
                return Err(err);
            }
        }
    }
    Ok(Json(serde_json::Value::Null))
}

/// `GET /v1/doctor?project_id=` — reconcile parallel-agent state. Reports tasks
/// stuck `in_progress` with **no live claim** (an agent likely crashed mid-task,
/// leaving its TTL claim to lapse): they are reclaimable but invisible to the
/// resolver's status filter until reopened. Git-history cross-ref
/// (committed-but-open) is intentionally an orchestrator-side concern — the
/// tracker stays VCS-agnostic (see ADR parallel-agent-isolation).
async fn project_doctor(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ProjectReadyQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunRead)
        .map_err(ApiError::from_missing_cap)?;
    let project_id = parse_id(q.project_id, "project id")?;

    let in_progress = state
        .tasks
        .list_by_project_filtered(Some(project_id), &[daruma_domain::Status::InProgress])
        .await
        .map_err(ApiError::from)?;

    let mut stale = Vec::new();
    for task in &in_progress {
        if state
            .claims
            .is_claimed(task.id)
            .await
            .map_err(ApiError::from)?
            .is_none()
        {
            stale.push(serde_json::json!({
                "task_id": task.id,
                "title": task.title,
                "reason": "in_progress with no live claim (likely abandoned; reclaimable)",
            }));
        }
    }

    Ok(Json(serde_json::json!({
        "in_progress_total": in_progress.len(),
        "stale_in_progress": stale,
    })))
}

#[derive(Deserialize)]
struct SuggestFilesQuery {
    task_id: String,
}

/// `GET /v1/leases/suggest?task_id=` — suggest path globs to reserve for a task
/// by extracting path-like tokens from its title + description. A lightweight
/// heuristic (no code index): tokens containing `/` or a known source extension.
async fn suggest_files(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<SuggestFilesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let task_id = parse_id(q.task_id, "task id")?;
    let task = state
        .tasks
        .get(task_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("task {task_id}"))))?;

    let text = format!("{} {}", task.title, task.description);
    let paths = suggest_paths_from_text(&text);
    Ok(Json(
        serde_json::json!({ "task_id": task_id, "suggested_paths": paths }),
    ))
}

/// Extract path-like tokens (contain `/` or end in a common source extension).
fn suggest_paths_from_text(text: &str) -> Vec<String> {
    const EXTS: &[&str] = &[
        ".rs", ".ts", ".tsx", ".js", ".jsx", ".py", ".go", ".sql", ".toml", ".md", ".css", ".html",
    ];
    let mut out = Vec::new();
    for raw in text
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '`' | '"' | '\''))
    {
        let tok = raw.trim_matches(|c: char| matches!(c, '.' | ':' | '#' | '*'));
        if tok.is_empty() || tok.len() > 200 {
            continue;
        }
        let looks_pathy = tok.contains('/') || EXTS.iter().any(|e| tok.ends_with(e));
        if looks_pathy && !out.contains(&tok.to_string()) {
            out.push(tok.to_string());
        }
    }
    out
}

// ── Run handlers (W3.1) ───────────────────────────────────────────────────────

#[derive(Deserialize)]
struct StartRunBody {
    plan_id: PlanId,
    /// Defaults to the authenticated agent.
    #[serde(default)]
    agent_id: Option<AgentId>,
    #[serde(default)]
    parent_run_id: Option<RunId>,
}

async fn start_run(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<StartRunBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let envs = state
        .commands
        .dispatch_authenticated(
            Command::StartRun {
                plan_id: body.plan_id,
                agent_id: body.agent_id.unwrap_or(auth.agent_id),
                parent_run_id: body.parent_run_id,
            },
            actor_from(&auth, None),
            auth.agent_id,
            auth.scope.capabilities.has(Capability::Admin),
        )
        .await
        .map_err(ApiError::from)?;
    let run_id = envs
        .iter()
        .find_map(|e| match &e.payload {
            Event::RunStarted { run } => Some(run.id),
            _ => None,
        })
        .ok_or_else(|| ApiError::from(CoreError::storage("expected RunStarted event")))?;
    let last = envs.last();
    Ok((
        StatusCode::CREATED,
        Json(MutationResponse {
            success: true,
            event_id: last.map(|e| e.id),
            event_seq: last.map(|e| e.seq),
            data: serde_json::json!({ "run_id": run_id }),
            warnings: vec![],
            client_command_id: None,
        }),
    ))
}

#[derive(Deserialize)]
struct RunStartStepBody {
    task_id: TaskId,
}

async fn run_start_step(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<RunStartStepBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let run_id = parse_id(id_str, "run id")?;
    let envs = state
        .commands
        .dispatch(
            Command::RunStartStep {
                run_id,
                task_id: body.task_id,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let warnings = start_task_implicitly(&state, &auth, body.task_id).await;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "run_id": run_id, "task_id": body.task_id }),
        warnings,
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct RunFinishStepBody {
    task_id: TaskId,
    outcome: RunOutcome,
}

async fn run_finish_step(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<RunFinishStepBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let run_id = parse_id(id_str, "run id")?;
    let envs = state
        .commands
        .dispatch(
            Command::RunFinishStep {
                run_id,
                task_id: body.task_id,
                outcome: body.outcome,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({
            "run_id": run_id,
            "task_id": body.task_id,
            "already_finished": envs.is_empty(),
        }),
        warnings: vec![],
        client_command_id: None,
    }))
}

async fn complete_run(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let run_id = parse_id(id_str, "run id")?;
    let envs = state
        .commands
        .dispatch_authenticated(
            Command::CompleteRun { run_id },
            actor_from(&auth, None),
            auth.agent_id,
            auth.scope.capabilities.has(Capability::Admin),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    // An owner retry of an already completed run appends nothing (pass
    // completion contract, postcondition 4).
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "run_id": run_id, "already_completed": envs.is_empty() }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct FailRunBody {
    reason: String,
}

async fn fail_run(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<FailRunBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let run_id = parse_id(id_str, "run id")?;
    let envs = state
        .commands
        .dispatch_authenticated(
            Command::FailRun {
                run_id,
                reason: body.reason,
            },
            actor_from(&auth, None),
            auth.agent_id,
            auth.scope.capabilities.has(Capability::Admin),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "run_id": run_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct AbortRunBody {
    reason: String,
}

async fn abort_run(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<AbortRunBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let run_id = parse_id(id_str, "run id")?;
    let envs = state
        .commands
        .dispatch_authenticated(
            Command::AbortRun {
                run_id,
                reason: body.reason,
            },
            actor_from(&auth, None),
            auth.agent_id,
            auth.scope.capabilities.has(Capability::Admin),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "run_id": run_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct SendSignalBody {
    kind: SignalKind,
}

async fn send_run_signal(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<SendSignalBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let run_id = parse_id(id_str, "run id")?;
    let envs = state
        .commands
        .dispatch(
            Command::SendRunSignal {
                run_id,
                kind: body.kind,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "run_id": run_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct AppendRunNoteBody {
    body: String,
}

async fn append_run_note(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<AppendRunNoteBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let run_id = parse_id(id_str, "run id")?;
    let envs = state
        .commands
        .dispatch(
            Command::AppendRunNote {
                run_id,
                body: body.body,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;

    // Project the emitted event into the response so MCP / clients can
    // immediately return the canonical note id + timestamp.
    let note = envs
        .into_iter()
        .find_map(|e| {
            if let Event::RunNoteAppended {
                run_id,
                note_id,
                body,
                by_actor,
                at,
            } = e.payload
            {
                Some(daruma_domain::RunNote {
                    id: note_id,
                    run_id,
                    body,
                    author: by_actor,
                    created_at: at,
                })
            } else {
                None
            }
        })
        .ok_or_else(|| ApiError::from(CoreError::storage("expected RunNoteAppended event")))?;

    Ok((StatusCode::CREATED, Json(note)))
}

#[derive(Deserialize, Default)]
struct ListRunNotesQuery {
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    after: Option<String>,
}

async fn list_run_notes(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Query(q): Query<ListRunNotesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunRead)
        .map_err(ApiError::from_missing_cap)?;
    let run_id = parse_id(id_str, "run id")?;
    let limit = q.limit.unwrap_or(50);
    let after = q
        .after
        .as_deref()
        .map(|s| parse_id(s, "after cursor"))
        .transpose()?;

    let notes = state
        .run_notes
        .list_for_run(run_id, limit, after)
        .await
        .map_err(ApiError::from)?;

    let next_cursor = notes.last().map(|n| n.id.to_string());
    Ok(Json(json!({
        "notes": notes,
        "next_cursor": next_cursor,
    })))
}

/// `GET /v1/runs/{id}` — fetch a single run projection.
async fn get_run(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunRead)
        .map_err(ApiError::from_missing_cap)?;
    let run_id = parse_id(id_str, "run id")?;
    let run = state
        .runs
        .get(run_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("run {run_id}"))))?;
    Ok(Json(json!({ "run": run })))
}

/// `GET /v1/plans/{id}/runs` — all runs of a plan, oldest first.
async fn list_plan_runs(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunRead)
        .map_err(ApiError::from_missing_cap)?;
    let plan_id = parse_id(id_str, "plan id")?;
    require_plan_scope(&state, &auth, plan_id).await?;
    let runs = state
        .runs
        .list_by_plan(plan_id)
        .await
        .map_err(ApiError::from)?;
    if !matches!(auth.scope.projects, ProjectFilter::All) {
        for run in &runs {
            project_scope::run(&state, &auth, run.id).await?;
        }
    }
    Ok(Json(json!({ "runs": runs })))
}

/// `GET /v1/runs/{id}/timeline` — the run plus its ordered steps and notes.
///
/// Notes are pulled whole (fixed large limit, no client cursor) so the
/// timeline is a single self-contained `{run, steps, notes}` document.
async fn get_run_timeline(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunRead)
        .map_err(ApiError::from_missing_cap)?;
    let run_id = parse_id(id_str, "run id")?;

    let run = state
        .runs
        .get(run_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("run {run_id}"))))?;

    let steps = state
        .runs
        .list_steps(run_id)
        .await
        .map_err(ApiError::from)?;

    // Timeline shows the full note journal; `list_for_run` clamps to 500.
    let notes = state
        .run_notes
        .list_for_run(run_id, 500, None)
        .await
        .map_err(ApiError::from)?;

    Ok(Json(json!({
        "run": run,
        "steps": steps,
        "notes": notes,
    })))
}

#[derive(Deserialize)]
struct RespondSignalBody {
    choice: String,
}

async fn respond_run_signal(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<RespondSignalBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let run_id = parse_id(id_str, "run id")?;
    let envs = state
        .commands
        .dispatch(
            Command::RespondRunSignal {
                run_id,
                choice: body.choice,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "run_id": run_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

// ── Session handlers (W3.1) ───────────────────────────────────────────────────

#[derive(Deserialize)]
struct StartSessionBody {
    agent_id: AgentId,
    #[serde(default)]
    parent_agent_id: Option<AgentId>,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
}

async fn start_session(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<StartSessionBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::AgentDispatch)
        .map_err(ApiError::from_missing_cap)?;
    let envs = state
        .commands
        .dispatch(
            Command::StartAgentSession {
                agent_id: body.agent_id,
                parent_agent_id: body.parent_agent_id,
                metadata: body.metadata,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let session_id = envs
        .iter()
        .find_map(|e| match &e.payload {
            Event::AgentSessionStarted { session } => Some(session.id),
            _ => None,
        })
        .ok_or_else(|| ApiError::from(CoreError::storage("expected AgentSessionStarted event")))?;
    let session = state
        .sessions
        .get(session_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::storage("session missing after start")))?;
    let last = envs.last();
    Ok((
        StatusCode::CREATED,
        Json(MutationResponse {
            success: true,
            event_id: last.map(|e| e.id),
            event_seq: last.map(|e| e.seq),
            data: serde_json::to_value(&session).unwrap_or(serde_json::Value::Null),
            warnings: vec![],
            client_command_id: None,
        }),
    ))
}

/// Session GETs serve two audiences: dispatch agents (`AgentDispatch`) and
/// read-only operations viewers (`RunRead`, as on the neighbouring run/lease
/// GETs). Accept either so a viewer token doesn't 403 on pure reads.
fn require_session_read(auth: &AuthContext) -> Result<(), ApiError> {
    auth.require(Capability::AgentDispatch)
        .or_else(|_| auth.require(Capability::RunRead))
        .map_err(ApiError::from_missing_cap)
}

#[derive(Deserialize)]
struct ListSessionsQuery {
    agent_id: String,
}

async fn list_sessions(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ListSessionsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    require_session_read(&auth)?;
    let agent_id = parse_id(q.agent_id, "agent_id")?;
    let sessions = state
        .sessions
        .list_for_agent(agent_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "sessions": sessions })))
}

/// `GET /v1/sessions/active` — sessions with no `ended_at`: the set of agents
/// currently working (Agent Operations / VIZ-5). Not project-scoped: sessions
/// carry no project id in the domain.
async fn list_active_sessions(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    require_session_read(&auth)?;
    let sessions = state.sessions.list_active().await.map_err(ApiError::from)?;
    Ok(Json(json!({ "sessions": sessions })))
}

async fn get_session(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    require_session_read(&auth)?;
    let session_id = parse_id(id_str, "session id")?;
    let session = state
        .sessions
        .get(session_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(CoreError::not_found(format!("session {session_id}"))))?;
    Ok(Json(session))
}

async fn end_session(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::AgentDispatch)
        .map_err(ApiError::from_missing_cap)?;
    let session_id = parse_id(id_str, "session id")?;
    let envs = state
        .commands
        .dispatch(
            Command::EndAgentSession { id: session_id },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "session_id": session_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct UpdateSessionPlanBody {
    steps: Vec<AgentSessionPlanStep>,
}

async fn update_session_plan_steps(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<UpdateSessionPlanBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::AgentDispatch)
        .map_err(ApiError::from_missing_cap)?;
    let session_id = parse_id(id_str, "session id")?;
    let envs = state
        .commands
        .dispatch(
            Command::UpdateAgentSessionPlan {
                id: session_id,
                steps: body.steps,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "session_id": session_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct AttachSessionArtifactBody {
    kind: SessionArtifactKind,
    #[serde(rename = "ref")]
    reference: String,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
}

async fn attach_session_artifact(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<AttachSessionArtifactBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::AgentDispatch)
        .map_err(ApiError::from_missing_cap)?;
    let session_id = parse_id(id_str, "session id")?;
    let envs = state
        .commands
        .dispatch(
            Command::AttachSessionArtifact {
                session_id,
                kind: body.kind,
                reference: body.reference,
                metadata: body.metadata,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;

    let artifact = envs
        .iter()
        .find_map(|e| match &e.payload {
            Event::SessionArtifactAttached { artifact } => Some(artifact.clone()),
            _ => None,
        })
        .ok_or_else(|| {
            ApiError::from(CoreError::storage("expected SessionArtifactAttached event"))
        })?;

    Ok((StatusCode::CREATED, Json(artifact)))
}

async fn list_session_artifacts(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    require_session_read(&auth)?;
    let session_id = parse_id(id_str, "session id")?;
    let artifacts = state
        .sessions
        .list_artifacts(session_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(serde_json::json!({ "artifacts": artifacts })))
}

// ── Claim handlers (W3.1) ─────────────────────────────────────────────────────

#[derive(Deserialize)]
struct AcquireClaimBody {
    #[serde(default, rename = "agent_id")]
    _agent_id: Option<AgentId>,
    task_id: TaskId,
    ttl_secs: u32,
    #[serde(default)]
    session_id: Option<AgentSessionId>,
}

#[derive(Deserialize)]
struct ListClaimsQuery {
    #[serde(default)]
    project_id: Option<String>,
}

/// `GET /v1/claims` — live (non-expired) task claims, optionally scoped to a
/// project (Agent Operations / VIZ-5). Released claims are deleted and
/// expired ones swept, so this is exactly "who holds what right now".
async fn list_active_claims(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ListClaimsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunRead)
        .map_err(ApiError::from_missing_cap)?;
    let project_id = q
        .project_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| parse_id(s, "project id"))
        .transpose()?;
    let claims = state
        .claims
        .list_active(project_id)
        .await
        .map_err(ApiError::from)?;
    let mut visible = Vec::new();
    for claim in claims {
        let task = state
            .tasks
            .get(claim.task_id)
            .await
            .map_err(ApiError::from)?;
        if task.is_some_and(|task| project_visible(&auth, task.project_id)) {
            visible.push(claim);
        }
    }
    Ok(Json(json!({ "claims": visible })))
}

async fn acquire_claim(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<AcquireClaimBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;

    // Re-claiming a task the agent already holds is a renewal, not extra work.
    let project_id = state
        .tasks
        .get(body.task_id)
        .await
        .map_err(ApiError::from)?
        .and_then(|t| t.project_id);
    let warning = agent_open_tasks_warning(&state, auth.agent_id, project_id, Some(body.task_id))
        .await
        .map_err(ApiError::from)?;
    // Atomic exclusive acquire: another agent's live claim blocks us.
    match state
        .commands
        .handler()
        .try_acquire_claim(
            actor_from(&auth, None),
            auth.agent_id,
            body.task_id,
            chrono::Duration::seconds(body.ttl_secs as i64),
            body.session_id,
        )
        .await
        .map_err(ApiError::from)?
    {
        RecordedClaimOutcome::Busy { holder, expires_at } => Ok(Json(MutationResponse {
            success: false,
            event_id: None,
            event_seq: None,
            data: serde_json::json!({
                "acquired": false,
                "task_id": body.task_id,
                "holder": holder,
                "claim_expires_at": expires_at,
                "reason": "task already claimed by another agent",
            }),
            warnings: vec![],
            client_command_id: None,
        })),
        RecordedClaimOutcome::Acquired {
            expires_at,
            claim_id,
            event,
        } => {
            let last = Some(&event);
            let mut warnings: Vec<_> = warning.into_iter().collect();
            warnings.extend(start_task_implicitly(&state, &auth, body.task_id).await);
            Ok(Json(MutationResponse {
                success: true,
                event_id: last.map(|e| e.id),
                event_seq: last.map(|e| e.seq),
                data: serde_json::json!({
                    "acquired": true,
                    "agent_id": auth.agent_id,
                    "task_id": body.task_id,
                    "claim_id": claim_id,
                    "claim_expires_at": expires_at,
                }),
                warnings,
                client_command_id: None,
            }))
        }
    }
}

#[derive(Deserialize)]
struct ReleaseClaimPath {
    agent_id: String,
    task_id: String,
    claim_id: Option<String>,
}

async fn release_claim(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(path): Path<ReleaseClaimPath>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    // `me` = the authenticated holder, so callers need not know their own id.
    let agent_id = if path.agent_id == "me" {
        auth.agent_id
    } else {
        parse_id(path.agent_id, "agent id")?
    };
    let task_id = parse_id(path.task_id, "task id")?;
    if agent_id != auth.agent_id {
        return Err(ApiError::from(CoreError::forbidden(
            "claim release must be performed by the authenticated holder",
        )));
    }
    let actor = actor_from(&auth, None);
    let last = if let Some(raw) = path.claim_id {
        let claim_id = parse_id(raw, "claim id")?;
        let released = state
            .commands
            .handler()
            .release_claim(actor, agent_id, task_id, claim_id)
            .await
            .map_err(ApiError::from)?
            .ok_or_else(|| {
                ApiError::from(CoreError::coded_conflict(
                    "claim_changed",
                    "Claim generation is no longer current",
                ))
            })?;
        Some(released)
    } else {
        state
            .commands
            .dispatch(Command::ReleaseClaim { agent_id, task_id }, actor)
            .await
            .map_err(ApiError::from)?
            .pop()
    };
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.as_ref().map(|e| e.id),
        event_seq: last.as_ref().map(|e| e.seq),
        data: serde_json::json!({ "agent_id": agent_id, "task_id": task_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

// ── Work-lease handlers (parallel-agent file coordination) ────────────────────

#[derive(Deserialize)]
struct ReserveFilesBody {
    agent_id: AgentId,
    task_id: TaskId,
    #[serde(default)]
    project_id: Option<ProjectId>,
    /// Repo-relative path globs (legacy field; becomes `file://` targets).
    #[serde(default)]
    paths: Vec<String>,
    /// Resource URIs (`file://`, `artifact://`, `contract://`, `env://`).
    /// Merged with `paths`; at least one of the two must be non-empty.
    #[serde(default)]
    targets: Vec<String>,
    /// Lease mode: `exclusive` (default) | `shared_read` | `review` | `intent`.
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    ttl_secs: Option<u32>,
}

/// `POST /v1/leases` — atomically reserve file/path globs for a task. Returns
/// `reserved: false` with the conflicting path + holder when another agent
/// already owns an overlapping area.
async fn reserve_files(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<ReserveFilesBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let mut targets = body.paths.clone();
    targets.extend(body.targets.iter().cloned());
    if targets.is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "paths/targets must not be empty",
        )));
    }
    let mode = match body.mode.as_deref() {
        None => daruma_domain::LeaseMode::Exclusive,
        Some(raw) => daruma_domain::LeaseMode::parse(raw).ok_or_else(|| {
            ApiError::from(CoreError::validation(format!(
                "unknown lease mode `{raw}` — expected exclusive|shared_read|review|intent"
            )))
        })?,
    };
    let ttl_secs = body.ttl_secs.unwrap_or(300);

    match state
        .work_leases
        .try_reserve_targets(
            body.agent_id,
            body.task_id,
            body.project_id,
            targets,
            mode,
            chrono::Duration::seconds(ttl_secs as i64),
        )
        .await
        .map_err(ApiError::from)?
    {
        ReserveOutcome::Conflict {
            path,
            holder,
            holder_task,
        } => Ok(Json(MutationResponse {
            success: false,
            event_id: None,
            event_seq: None,
            data: serde_json::json!({
                "reserved": false,
                "task_id": body.task_id,
                "conflict_path": path,
                "holder": holder,
                "holder_task": holder_task,
                "reason": "path overlaps a lease held by another agent; negotiate via daruma_signal_send or take a different task",
            }),
            warnings: vec![],
            client_command_id: None,
        })),
        ReserveOutcome::Reserved { leases } => {
            // Project the reservation into the event log for audit + WS sync.
            let envs = state
                .commands
                .dispatch(
                    Command::ReserveFiles {
                        leases: leases.clone(),
                    },
                    actor_from(&auth, None),
                )
                .await
                .map_err(ApiError::from)?;
            let last = envs.last();
            Ok(Json(MutationResponse {
                success: true,
                event_id: last.map(|e| e.id),
                event_seq: last.map(|e| e.seq),
                data: serde_json::json!({ "reserved": true, "leases": leases }),
                warnings: vec![],
                client_command_id: None,
            }))
        }
    }
}

/// `DELETE /v1/leases/{agent_id}/{task_id}` — release all of an agent's leases
/// for a task (usually automatic on task completion).
async fn release_files(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path((agent_id_str, task_id_str)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunWrite)
        .map_err(ApiError::from_missing_cap)?;
    let agent_id = parse_id(agent_id_str, "agent id")?;
    let task_id = parse_id(&task_id_str, "task id")?;
    let envs = state
        .commands
        .dispatch(
            Command::ReleaseFiles {
                agent_id,
                task_id,
                lease_ids: None,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "agent_id": agent_id, "task_id": task_id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct ActiveWorkQuery {
    project_id: Option<String>,
}

/// `GET /v1/leases` — the backlog of active work with affected files,
/// optionally scoped to a project.
async fn active_work(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ActiveWorkQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::RunRead)
        .map_err(ApiError::from_missing_cap)?;
    let project_id = q
        .project_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| parse_id(s, "project id"))
        .transpose()?;
    let leases = state
        .work_leases
        .list_active(project_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(serde_json::json!({ "leases": leases })))
}

// ── Document handlers (PR1 §8) ────────────────────────────────────────────────

#[derive(Deserialize)]
struct CreateDocumentBody {
    new_doc: NewDocument,
}

/// `POST /v1/documents` — create a new document for a project.
async fn create_document(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Json(body): Json<CreateDocumentBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::DocumentWrite)
        .map_err(ApiError::from_missing_cap)?;
    let envs = state
        .commands
        .dispatch(
            Command::CreateDocument {
                new_doc: body.new_doc,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;

    // The CreateDocument command emits exactly one DocumentCreated; surface
    // the new id so callers don't have to fish it out of the event payload.
    let document_id = envs
        .iter()
        .find_map(|env| match &env.payload {
            Event::DocumentCreated { document } => Some(document.id),
            _ => None,
        })
        .ok_or_else(|| ApiError::from(CoreError::storage("expected DocumentCreated event")))?;
    let last = envs.last();
    Ok((
        StatusCode::CREATED,
        Json(MutationResponse {
            success: true,
            event_id: last.map(|e| e.id),
            event_seq: last.map(|e| e.seq),
            data: serde_json::json!({ "document_id": document_id }),
            warnings: vec![],
            client_command_id: None,
        }),
    ))
}

#[derive(Deserialize)]
struct ContextRootQuery {
    expected_version: Option<String>,
    #[serde(default, deserialize_with = "optional_root_task")]
    root_task_id: Option<TaskId>,
}

fn optional_root_task<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<TaskId>, D::Error> {
    let raw = String::deserialize(d)?;
    raw.parse().map(Some).map_err(serde::de::Error::custom)
}

fn plan_source_link(source_ref: &str) -> OwnerLink {
    let external = source_ref.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    });
    OwnerLink {
        owner: if external { "external" } else { "daruma" }.into(),
        kind: "source".into(),
        id: source_ref.into(),
        version: None,
        relation: "derived_from".into(),
        direction: LinkDirection::Outgoing,
        resolution: LinkResolution::Unverified,
    }
}

fn local_owner_link(
    kind: &str,
    id: &str,
    relation: &str,
    direction: LinkDirection,
    version: Option<String>,
    expected_version: Option<&str>,
) -> OwnerLink {
    let version = version.filter(|v| !v.trim().is_empty());
    // Only document revisions are owner-confirmed. Artifact tags come from the writer.
    let resolution = match (kind, version.as_deref(), expected_version) {
        ("document", Some(current), Some(pin)) if current != pin => LinkResolution::Stale,
        ("document", Some(_), _) => LinkResolution::Current,
        _ => LinkResolution::Unverified,
    };
    OwnerLink {
        owner: "daruma".into(),
        kind: kind.into(),
        id: id.into(),
        relation: relation.into(),
        direction,
        resolution,
        version,
    }
}

/// `GET /v1/documents/{id}` — fetch a single document.
async fn get_document(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Query(root): Query<ContextRootQuery>,
) -> Result<impl IntoResponse, ApiError> {
    use daruma_api_dto::query::{AccessVia, OwnerRef, ReadContext, RootRef};
    auth.require(Capability::DocumentRead)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(&id_str, "document id")?;
    let mut tx = state.plans.begin_read().await?;
    let doc = daruma_storage::DocumentRepo::get_on(&mut tx, id)
        .await?
        .ok_or_else(|| match (&auth.scope.projects, root.root_task_id) {
            (ProjectFilter::All, None) => {
                ApiError::from(CoreError::not_found(format!("document {id_str}")))
            }
            _ => project_access_denied(),
        })?;
    // The root grant covers local text. Archive reads also require the source project.
    if doc.content_state != daruma_domain::ContentState::Local {
        require_project_scope(&auth, Some(doc.project_id))?;
    }
    let context = if let Some(task) = root.root_task_id {
        auth.require(Capability::TaskRead)
            .map_err(ApiError::from_missing_cap)?;
        let anchor = doc.task_id.ok_or_else(project_access_denied)?;
        if !daruma_storage::PlanRepo::context_contains(
            &mut *tx,
            &auth,
            &task.to_string(),
            &anchor.to_string(),
        )
        .await?
        {
            return Err(project_access_denied());
        }
        let id = id.to_string();
        let version = sqlx::query_scalar(
            "SELECT CAST(MAX(version_number) AS TEXT) FROM entity_versions \
             WHERE entity_type = 'document' AND entity_id = ?",
        )
        .bind(&id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
        Some(ReadContext {
            root_ref: RootRef::Task(task),
            owner_ref: OwnerRef::Workspace,
            is_foreign: None,
            access_via: AccessVia::DocumentTask,
            owner_link: Some(content::context_link(
                local_owner_link(
                    "document",
                    &id,
                    "attached_to",
                    LinkDirection::Outgoing,
                    version,
                    root.expected_version.as_deref(),
                ),
                doc.owner_link.as_ref(),
                doc.content_state,
            )),
        })
    } else {
        require_project_scope(&auth, Some(doc.project_id))?;
        None
    };
    drop(tx);

    // Passive read-tracking (Audit primitives task A): record the read,
    // throttled per (document, actor) to ≤ once/hour so repeated fetches don't
    // churn the row. Best-effort — a tracking write must never fail the read.
    let reader = read_actor_label(&actor_from(&auth, None));
    if !doc.content.is_empty() {
        if let Err(e) = state
            .documents
            .mark_read(id, &reader, daruma_shared::time::now(), READ_THROTTLE)
            .await
        {
            tracing::warn!(error = %e, document_id = %id, "doc read-tracking update failed");
        }
    }
    let mut response = json!({ "document": doc });
    if let Some(context) = context {
        response["read_context"] = json!(context);
    }
    Ok(Json(response))
}

/// Throttle window for document read-tracking: a read by the same actor within
/// this window of the last is not re-counted (keeps the projection write rate low).
const READ_THROTTLE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Stable label for "who read this document": the agent's display name when
/// present, else the actor kind (`user` / `agent`). Mirrors the `ActorRef`
/// triple the rest of the system stores.
fn read_actor_label(actor: &Actor) -> String {
    let aref = daruma_domain::ActorRef::from_actor(actor);
    aref.name.unwrap_or(aref.kind)
}

#[derive(Deserialize)]
struct PatchDocumentBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    content: Option<String>,
    /// Lifecycle status (OSS task 019eb65b).
    #[serde(default)]
    status: Option<daruma_domain::DocumentStatus>,
    /// Task binding. Present-vs-absent matters: absent = leave the link
    /// alone, explicit `null` = unlink back to a project-level document.
    #[serde(default, deserialize_with = "deserialize_present")]
    task_id: Option<Option<TaskId>>,
}

/// Deserialize a field so an *absent* key stays `None` (via
/// `#[serde(default)]`) while a present key — including explicit `null` —
/// becomes `Some(inner)`. The standard double-`Option` PATCH trick.
fn deserialize_present<'de, T, D>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(de).map(Some)
}

/// `PATCH /v1/documents/{id}` — rename, replace the body, change lifecycle
/// status, and/or re-bind to a task. The commands dispatch sequentially;
/// whichever is requested via the body is emitted (several can be requested
/// in a single call). The body must specify at least one field.
async fn patch_document(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<PatchDocumentBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::DocumentWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(&id_str, "document id")?;
    if body.title.is_none()
        && body.content.is_none()
        && body.status.is_none()
        && body.task_id.is_none()
    {
        return Err(ApiError::from(CoreError::validation(
            "patch must set at least one of `title`, `content`, `status`, `task_id`",
        )));
    }

    let mut last_env: Option<daruma_events::EventEnvelope> = None;

    if let Some(title) = body.title {
        let envs = state
            .commands
            .dispatch(
                Command::RenameDocument {
                    document_id: id,
                    title,
                },
                actor_from(&auth, None),
            )
            .await
            .map_err(ApiError::from)?;
        last_env = envs.into_iter().last().or(last_env);
    }
    if let Some(content) = body.content {
        let envs = state
            .commands
            .dispatch(
                Command::ReplaceDocumentContent {
                    document_id: id,
                    content,
                },
                actor_from(&auth, None),
            )
            .await
            .map_err(ApiError::from)?;
        last_env = envs.into_iter().last().or(last_env);
    }
    if let Some(status) = body.status {
        let envs = state
            .commands
            .dispatch(
                Command::SetDocumentStatus {
                    document_id: id,
                    status,
                },
                actor_from(&auth, None),
            )
            .await
            .map_err(ApiError::from)?;
        last_env = envs.into_iter().last().or(last_env);
    }
    if let Some(task_id) = body.task_id {
        let envs = state
            .commands
            .dispatch(
                Command::LinkDocumentToTask {
                    document_id: id,
                    task_id,
                },
                actor_from(&auth, None),
            )
            .await
            .map_err(ApiError::from)?;
        last_env = envs.into_iter().last().or(last_env);
    }

    Ok(Json(MutationResponse {
        success: true,
        event_id: last_env.as_ref().map(|e| e.id),
        event_seq: last_env.as_ref().map(|e| e.seq),
        data: serde_json::json!({ "document_id": id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct AppendDocumentBody {
    content: String,
}

/// `POST /v1/documents/{id}/append` — append a markdown chunk.
async fn append_document(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
    Json(body): Json<AppendDocumentBody>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::DocumentWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(&id_str, "document id")?;
    let envs = state
        .commands
        .dispatch(
            Command::AppendDocumentContent {
                document_id: id,
                append: body.content,
            },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "document_id": id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

/// `POST /v1/documents/{id}/archive` — soft-archive a document.
async fn archive_document(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(id_str): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::DocumentWrite)
        .map_err(ApiError::from_missing_cap)?;
    let id = parse_id(&id_str, "document id")?;
    let envs = state
        .commands
        .dispatch(
            Command::ArchiveDocument { document_id: id },
            actor_from(&auth, None),
        )
        .await
        .map_err(ApiError::from)?;
    let last = envs.last();
    Ok(Json(MutationResponse {
        success: true,
        event_id: last.map(|e| e.id),
        event_seq: last.map(|e| e.seq),
        data: serde_json::json!({ "document_id": id }),
        warnings: vec![],
        client_command_id: None,
    }))
}

#[derive(Deserialize)]
struct ListDocumentsQuery {
    #[serde(default)]
    metadata_only: bool,
    #[serde(default)]
    kind: Option<DocumentKind>,
    /// Defaults to `false` — soft-archived documents are hidden unless the
    /// client opts in.
    #[serde(default)]
    include_archived: bool,
}

/// `GET /v1/projects/{project_id}/documents` — list documents for a project.
async fn list_project_documents(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Path(project_id_str): Path<String>,
    Query(q): Query<ListDocumentsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::DocumentRead)
        .map_err(ApiError::from_missing_cap)?;
    let project_id = parse_id(project_id_str, "project id")?;
    let docs = state
        .documents
        .list_project(project_id, q.kind, q.include_archived, q.metadata_only)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(docs))
}

#[cfg(test)]
mod tests {
    use super::{mcp_call_telemetry, mcp_response_telemetry, observe_regret, parse_status_filter};
    use daruma_mcp::{JsonRpcRequest, JsonRpcResponse};
    use serde_json::json;

    #[test]
    fn unknown_task_status_names_valid_values_and_readiness_route() {
        for (raw, readiness) in [("ready", true), ("blocked", true), ("open", false)] {
            let err = parse_status_filter(Some(raw)).unwrap_err().0.to_string();
            assert!(
                err.contains(&format!("unknown task status: {raw}")),
                "{err}"
            );
            assert!(err.contains("valid: inbox, todo, in_progress"), "{err}");
            assert_eq!(err.contains("daruma_plan_drain_next"), readiness, "{err}");
        }
        assert!(matches!(
            parse_status_filter(Some("todo,active")),
            Ok(Some(_))
        ));
    }

    fn read_call(token: &str, tool: &str, id: &str, view: Option<&str>) -> super::McpCallTelemetry {
        let mut args = json!({ "id": id });
        if let Some(v) = view {
            args["view"] = json!(v);
        }
        let request = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: "tools/call".into(),
            params: Some(json!({ "name": tool, "arguments": args })),
        };
        mcp_call_telemetry(&request, "default", token)
    }

    #[test]
    fn regret_flagged_on_detail_right_after_summary() {
        // Unique token/id keep this test isolated from the process-global map.
        let token = "regret-session-A";
        let summary = read_call(token, "daruma_plan_get", "pln_regret_a", Some("progress"));
        assert!(
            !observe_regret(&summary).regret,
            "summary seeds, is not regret"
        );

        let detail = read_call(token, "daruma_plan_get", "pln_regret_a", Some("detail"));
        let signal = observe_regret(&detail);
        assert!(
            signal.regret,
            "detail right after summary of same object is regret"
        );
        assert!(signal.regret_after_ms.is_some());
    }

    #[test]
    fn no_regret_on_detail_without_preceding_summary() {
        let token = "regret-session-B";
        let detail = read_call(token, "daruma_plan_get", "pln_regret_b", Some("detail"));
        let signal = observe_regret(&detail);
        assert!(!signal.regret, "cold detail read is not regret");
        assert!(signal.regret_after_ms.is_none());

        // A second cold detail (no summary in between) is still not regret.
        let again = read_call(token, "daruma_get", "tsk_regret_b", None);
        assert!(!observe_regret(&again).regret);
    }

    #[test]
    fn mcp_call_telemetry_extracts_metadata_only() {
        let request = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: "tools/call".into(),
            params: Some(json!({
                "name": "daruma_list",
                "arguments": {
                    "status": "active",
                    "project_id": "p1",
                    "limit": 10,
                    "view": "summary",
                    "sort": "created_at"
                }
            })),
        };
        let got = mcp_call_telemetry(&request, "default", "secret-token");
        assert_eq!(got.tool_name, "daruma_list");
        assert_eq!(got.status_filter.as_deref(), Some("active"));
        assert_eq!(got.limit, Some(10));
        assert_eq!(got.view.as_deref(), Some("summary"));
        assert_eq!(got.sort.as_deref(), Some("created_at"));
        assert!(got.scope_present);
    }

    #[test]
    fn mcp_response_telemetry_counts_wrapped_items() {
        let response = JsonRpcResponse::ok(
            json!(1),
            json!({
                "content": [{
                    "type": "text",
                    "text": "{\"items\":[{},{}],\"has_more\":true}"
                }]
            }),
        );
        let got = mcp_response_telemetry(&response);
        assert!(got.result_bytes > 0);
        assert_eq!(got.result_items, Some(2));
        assert!(got.has_more);
        assert!(!got.error);
    }
}
