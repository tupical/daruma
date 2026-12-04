//! HTTP handlers for WorkspaceGraph read endpoints (P3).

use axum::{
    extract::{Query, State},
    response::IntoResponse,
    Json,
};
use daruma_auth::{AuthContext, Capability};
use daruma_shared::{CoreError, ProjectId};
use serde::Deserialize;

use crate::{error::ApiError, state::AppState};

#[derive(Deserialize, Default)]
pub struct NodeIdQuery {
    pub node_id: Option<String>,
    pub kind: Option<String>,
    pub source_id: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct ContextQuery {
    pub view: Option<String>,
    pub cursor: Option<String>,
    pub budget: Option<usize>,
    #[serde(flatten)]
    pub node: NodeIdQuery,
    pub limit: Option<u32>,
}

#[derive(Deserialize, Default)]
pub struct RelatedQuery {
    #[serde(flatten)]
    pub node: NodeIdQuery,
    pub depth: Option<u32>,
    pub limit: Option<u32>,
}

#[derive(Deserialize, Default)]
pub struct ImpactQuery {
    #[serde(flatten)]
    pub node: NodeIdQuery,
    pub limit: Option<u32>,
}

#[derive(Deserialize, Default)]
pub struct SearchQuery {
    pub query: String,
    pub limit: Option<u32>,
    pub project_id: Option<String>,
}

fn kind_prefix(kind: &str) -> Option<&'static str> {
    match kind.to_ascii_lowercase().as_str() {
        "task" => Some("tsk"),
        "project" => Some("prj"),
        "plan" => Some("pln"),
        "document" => Some("doc"),
        "comment" => Some("cmt"),
        _ => None,
    }
}

fn normalize_source_id(kind: &str, source_id: &str) -> String {
    let Some(prefix) = kind_prefix(kind) else {
        return source_id.to_string();
    };
    let marker = format!("{prefix}_");
    if source_id.starts_with(&marker) {
        source_id.to_string()
    } else {
        format!("{marker}{source_id}")
    }
}

fn normalize_graph_node_id(node_id: &str) -> String {
    let Some((kind, source_id)) = node_id.split_once(':') else {
        return node_id.to_string();
    };
    if source_id.contains('_') {
        return node_id.to_string();
    }
    format!("{kind}:{}", normalize_source_id(kind, source_id))
}

fn resolve_node_id(q: &NodeIdQuery) -> Result<String, ApiError> {
    if let Some(id) = q.node_id.as_deref().filter(|s| !s.is_empty()) {
        return Ok(normalize_graph_node_id(id));
    }
    match (
        q.kind.as_deref().filter(|s| !s.is_empty()),
        q.source_id.as_deref().filter(|s| !s.is_empty()),
    ) {
        (Some(kind), Some(source_id)) => Ok(format!(
            "{}:{}",
            kind.to_ascii_lowercase(),
            normalize_source_id(kind, source_id)
        )),
        _ => Err(ApiError::from(CoreError::validation(
            "node_id or both kind and source_id are required",
        ))),
    }
}

fn parse_project_id(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    match raw {
        None | Some("") | Some("all") => Ok(None),
        Some(pid) => pid
            .parse::<ProjectId>()
            .map(|id| Some(id.to_string()))
            .map_err(|_| {
                ApiError::from(CoreError::validation(format!("invalid project id: {pid}")))
            }),
    }
}

fn default_limit(limit: Option<u32>) -> u32 {
    limit.unwrap_or(20).clamp(1, 200)
}

pub async fn status(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let _graph_guard = state.current_workspace_graph()
        .await
        .map_err(ApiError::from)?;
    let status = state
        .workspace_graph
        .status()
        .await
        .map_err(ApiError::from)?;
    Ok(Json(status))
}

pub async fn context(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ContextQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let node_id = resolve_node_id(&q.node)?;
    let limit = default_limit(q.limit);
    let _graph_guard = state.current_workspace_graph()
        .await
        .map_err(ApiError::from)?;
    if q.view.as_deref() == Some("summary") {
        let budget = q.budget.unwrap_or(8192);
        if !(512..=65536).contains(&budget) {
            return Err(ApiError::from(CoreError::validation(
                "budget must be 512..65536 bytes",
            )));
        }
        let after: [String; 3] = match q.cursor {
            None => Default::default(),
            Some(cursor) => serde_json::from_str(&cursor)
                .ok()
                .filter(|key: &[String; 3]| key[0] == node_id || key[1] == node_id)
                .ok_or_else(|| {
                    ApiError::from(CoreError::validation("invalid context cursor for root"))
                })?,
        };
        let rows = state
            .workspace_graph
            .compact_context(&node_id, &after, limit + 1)
            .await
            .map_err(ApiError::from)?;
        let envelope = |cursor: Option<String>| {
            serde_json::json!({
                "items": [], "has_more": cursor.is_some(), "next_cursor": cursor
            })
        };
        let mut page = envelope(None);
        let mut items = Vec::new();
        let mut items_bytes = 0;
        for (idx, item) in rows.iter().take(limit as usize).enumerate() {
            let owner = &item.node.metadata["owner"];
            let owner_id = owner
                .get("id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<daruma_shared::AgentId>().ok());
            let row = serde_json::json!({
                "id":item.node.id, "kind":item.node.kind,"title":item.node.title,
                "source_id":item.node.source_id, "project_id":item.node.project_id,
                "status":item.node.metadata["status"], "priority":item.node.metadata["priority"],
                "owner_ref":owner, "is_foreign":owner_id.zip(auth.actor().principal_id()).map(|(owner, caller)| owner != caller),
                "provenance":{"from_id":item.edge.from_id,"to_id":item.edge.to_id,"kind":item.edge.kind,
                              "source_event_seq":item.edge.source_event_seq}
            });
            let more = idx + 1 < rows.len();
            let next = more.then(|| {
                serde_json::json!([item.edge.from_id, item.edge.to_id, item.edge.kind]).to_string()
            });
            let candidate = envelope(next);
            let added = row.to_string().len() + usize::from(!items.is_empty());
            if candidate.to_string().len() + items_bytes + added > budget {
                if items.is_empty() {
                    return Err(ApiError::from(CoreError::validation(
                        "first context item exceeds budget",
                    )));
                }
                break;
            }
            items_bytes += added;
            items.push(row);
            page = candidate;
        }
        page["items"] = items.into();
        return Ok(Json(page).into_response());
    }
    if q.view.as_deref().is_some_and(|v| v != "detail") || q.cursor.is_some() || q.budget.is_some()
    {
        return Err(ApiError::from(CoreError::validation(
            "cursor and budget require view=summary",
        )));
    }
    let items = state
        .workspace_graph
        .context(&node_id, limit)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(items).into_response())
}

pub async fn related(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<RelatedQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let node_id = resolve_node_id(&q.node)?;
    let depth = q.depth.unwrap_or(1).clamp(1, 5);
    let limit = default_limit(q.limit);
    let _graph_guard = state.current_workspace_graph()
        .await
        .map_err(ApiError::from)?;
    let neighborhood = state
        .workspace_graph
        .related(&node_id, depth, limit)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(neighborhood))
}

/// Full-text search over the Daruma WorkspaceGraph projection.
///
/// Daruma owns the FTS implementation and project filtering. This route does
/// not delegate to Satori or use an embedding index. The MCP tool remains
/// available under the full profile; inventory uses the scoped task list.
pub async fn search(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<SearchQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let query = q.query.trim();
    if query.is_empty() {
        return Err(ApiError::from(CoreError::validation(
            "query must not be empty",
        )));
    }
    let limit = default_limit(q.limit);
    let project_id = parse_project_id(q.project_id.as_deref())?;
    let _graph_guard = state.current_workspace_graph()
        .await
        .map_err(ApiError::from)?;
    let hits = state
        .workspace_graph
        .search(query, limit, project_id.as_deref())
        .await
        .map_err(ApiError::from)?;
    Ok(Json(hits))
}

/// Downstream impact through Daruma's Blocks, PlanContains and ownership edges.
/// The traversal is implemented in the core graph repository, with no Satori delegation.
pub async fn impact(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ImpactQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let node_id = resolve_node_id(&q.node)?;
    let limit = default_limit(q.limit);
    let _graph_guard = state.current_workspace_graph()
        .await
        .map_err(ApiError::from)?;
    let neighborhood = state
        .workspace_graph
        .impact(&node_id, limit)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(neighborhood))
}
