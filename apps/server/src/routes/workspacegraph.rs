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
    pub expected_version: Option<String>,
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

impl ContextQuery {
    fn page_budget(&self) -> Result<usize, ApiError> {
        let budget = self.budget.unwrap_or(8192);
        if !(1024..=65536).contains(&budget) {
            return Err(CoreError::validation("budget must be 1024..65536 bytes").into());
        }
        Ok(budget)
    }
}

/// Traverse only projection relations whose writers check the endpoints. The graph
/// sidecar also contains caller-declared lineage and cannot confer a read grant.
async fn linked_context(
    state: &AppState,
    auth: &AuthContext,
    node: &str,
    q: &ContextQuery,
) -> Result<axum::response::Response, ApiError> {
    use daruma_api_dto::query::{AccessVia, LinkDirection, OwnerRef, ReadContext, RootRef};
    use serde_json::{json, Value};
    let budget = q.page_budget()?;
    let mut tx = state.plans.begin_read().await?;
    let (root, key) = if let Some(raw) = node.strip_prefix("task:") {
        let id = super::parse_id(raw, "task")?;
        super::readable_root_task(&mut tx, auth, id, raw).await?;
        (RootRef::Task(id), id.to_string())
    } else if let Some(raw) = node.strip_prefix("plan:") {
        auth.require(Capability::PlanRead)
            .map_err(ApiError::from_missing_cap)?;
        let id = super::parse_id(raw, "plan")?;
        let project: String = sqlx::query_scalar("SELECT project_id FROM plans WHERE id=?")
            .bind(daruma_shared::PlanId::to_string(&id))
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?
            .ok_or_else(super::project_access_denied)?;
        super::require_project_scope(auth, Some(super::parse_id(project, "project")?))?;
        (RootRef::Plan(id), id.to_string())
    } else {
        return Err(CoreError::validation("linked context requires a task or plan root").into());
    };
    let after = match &q.cursor {
        Some(cursor) => {
            let (bound, after): (RootRef, String) = serde_json::from_str(cursor)
                .map_err(|_| CoreError::validation("invalid linked cursor"))?;
            if bound != root {
                return Err(CoreError::validation("invalid linked cursor").into());
            }
            after
        }
        None => String::new(),
    };
    let limit = default_limit(q.limit) as usize;
    let nodes = daruma_storage::plan_repo::READ_CONTEXT_NODES;
    // UNION bounds cycles by (id, first edge). Never re-enter the root through a sibling.
    // Rank before attaching children so multiple paths cannot duplicate rows across pages.
    let sql = format!("{nodes},
        paths(id,relation,outgoing) AS (
            SELECT id,NULL,NULL FROM scoped_roots
            UNION SELECT b,coalesce(p.relation,e.relation),coalesce(p.outgoing,1)
                FROM paths p JOIN edges e ON e.a=p.id WHERE b<>?1
            UNION SELECT a,coalesce(p.relation,e.relation),coalesce(p.outgoing,0)
                FROM paths p JOIN edges e ON e.b=p.id WHERE a<>?1),
        linked AS (
            SELECT * FROM (
                SELECT *,row_number() OVER (PARTITION BY id ORDER BY relation,outgoing) AS rank
                FROM paths
            ) WHERE rank=1),
        items(id,kind,title,body,owner,version,source_ref,relation,outgoing) AS (
            SELECT t.id,'task',t.title,t.description,NULL,NULL,NULL,
                coalesce(r.relation,'self'),coalesce(r.outgoing,1)
                FROM linked r JOIN tasks t ON t.id=r.id
            UNION ALL SELECT p.id,'plan',p.title,p.description,p.owner_json,NULL,
                CASE WHEN ?10 OR json_type(?2)='null' OR p.project_id IN (SELECT value FROM json_each(?2))
                    THEN p.source_ref END,'self',1
                FROM linked r JOIN plans p ON p.id=r.id
            UNION ALL SELECT d.id,'document',d.title,'',NULL,
                (SELECT CAST(MAX(version_number) AS TEXT) FROM entity_versions
                 WHERE entity_type='document' AND entity_id=d.id),NULL,'attached_to',1
                FROM linked r JOIN documents d ON d.task_id=r.id WHERE ?5
                AND (d.content<>'' OR json_type(?2)='null' OR d.project_id IN (SELECT value FROM json_each(?2)))
            UNION ALL SELECT a.id,'artifact',a.title,'',NULL,a.version,NULL,'attached_to',1
                FROM linked r JOIN artifacts a ON a.task_id=r.id WHERE ?8 AND a.status!='deprecated'
                AND ((a.description<>'' AND a.role IS NULL) OR json_type(?2)='null' OR a.project_id IN (SELECT value FROM json_each(?2)))
            UNION ALL SELECT c.id,'comment','',c.body,NULL,NULL,NULL,'comment_on',1
                FROM linked r JOIN comments c ON c.task_id=r.id WHERE ?9)
         SELECT * FROM items WHERE id>?6 ORDER BY id LIMIT ?7");
    #[derive(sqlx::FromRow)]
    struct Item {
        id: String,
        kind: String,
        title: String,
        body: String,
        owner: Option<String>,
        version: Option<String>,
        source_ref: Option<String>,
        relation: String,
        outgoing: bool,
    }
    let rows = sqlx::query_as::<_, Item>(&sql)
        .bind(&key)
        .bind(daruma_storage::PlanRepo::root_projects_json(
            &auth.scope.projects,
        ))
        .bind(auth.require(Capability::PlanRead).is_ok())
        .bind(auth.require(Capability::TaskRelationRead).is_ok())
        .bind(auth.require(Capability::DocumentRead).is_ok())
        .bind(after)
        .bind((limit + 1) as i64)
        .bind(auth.require(Capability::ProjectRead).is_ok())
        .bind(auth.require(Capability::CommentRead).is_ok())
        .bind(matches!(root, RootRef::Task(_)))
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let mut page = json!({"items":[],"next_cursor":null,"has_more":false});
    let mut items = Vec::new();
    let mut size = 0;
    let count = rows.len();
    for (index, item) in rows.into_iter().take(limit).enumerate() {
        let id = &item.id;
        let kind = item.kind.as_str();
        let owner = match item.owner.as_deref() {
            Some(raw) => OwnerRef::from_stored(
                &serde_json::from_str(raw).map_err(|_| CoreError::storage("invalid plan owner"))?,
            ),
            None if kind == "document" => OwnerRef::Workspace,
            None => OwnerRef::Unknown,
        };
        let access_via = if id == &key {
            AccessVia::Root
        } else if kind == "document" {
            AccessVia::DocumentTask
        } else {
            AccessVia::LinkedContext
        };
        let mut context = ReadContext {
            root_ref: root.clone(),
            owner_ref: owner,
            is_foreign: owner.is_foreign(auth.user_principal().map(|u| u.as_uuid())),
            access_via,
            owner_link: if kind == "plan" && id != &key {
                item.source_ref.as_deref().map(super::plan_source_link)
            } else {
                Some(super::local_owner_link(
                    kind,
                    id,
                    &item.relation,
                    if item.outgoing {
                        LinkDirection::Outgoing
                    } else {
                        LinkDirection::Incoming
                    },
                    item.version,
                    q.expected_version.as_deref(),
                ))
            },
        };
        let mut row = json!({"id":id,"kind":kind,"title":item.title,"body":item.body});
        let content = match kind {
            "document" => {
                let doc =
                    daruma_storage::DocumentRepo::get_on(&mut tx, super::parse_id(id, "document")?)
                        .await?
                        .ok_or_else(|| CoreError::not_found("document"))?;
                Some((doc.content, doc.content_state, doc.owner_link))
            }
            "artifact" => {
                let a = daruma_storage::ArtifactRepo::get_on(&mut tx, id).await?;
                let body = match a.role_artifact {
                    Some(role) if a.content_state != daruma_domain::ContentState::Unavailable => {
                        role.payload.to_string()
                    }
                    _ => a.description,
                };
                Some((body, a.content_state, a.owner_link))
            }
            _ => None,
        };
        if let Some((body, state, link)) = content {
            context.owner_link = context
                .owner_link
                .map(|target| super::content::context_link(target, link.as_ref(), state));
            row["body"] = json!(body);
            row["content_state"] = json!(state);
            row["owner_link"] = json!(link);
        }
        row["read_context"] = json!(context);
        let more = index + 1 < count;
        let cursor = more.then(|| json!([root, id]).to_string());
        let candidate = json!({"items":[],"next_cursor":cursor,"has_more":more});
        size += row.to_string().len() + usize::from(index > 0);
        if size + candidate.to_string().len() > budget {
            if items.is_empty() {
                return Err(CoreError::validation("first context item exceeds budget").into());
            }
            break;
        }
        items.push(row);
        page = candidate;
    }
    page["items"] = Value::Array(items);
    Ok(Json(page).into_response())
}

pub async fn context(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    Query(q): Query<ContextQuery>,
) -> Result<impl IntoResponse, ApiError> {
    auth.require(Capability::TaskRead)
        .map_err(ApiError::from_missing_cap)?;
    let node_id = resolve_node_id(&q.node)?;
    if q.view.as_deref() == Some("linked") {
        return linked_context(&state, &auth, &node_id, &q).await;
    }
    let limit = default_limit(q.limit);
    let _graph_guard = state.current_workspace_graph()
        .await
        .map_err(ApiError::from)?;
    if q.view.as_deref() == Some("summary") {
        let budget = q.page_budget()?;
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
            // The Task graph projection labels the creation-event actor as owner.
            let owner = if item.node.kind == "Plan" {
                daruma_api_dto::query::OwnerRef::from_stored(&item.node.metadata["owner"])
            } else {
                daruma_api_dto::query::OwnerRef::Unknown
            };
            let row = serde_json::json!({
                "id":item.node.id, "kind":item.node.kind,"title":item.node.title,
                "source_id":item.node.source_id, "project_id":item.node.project_id,
                "status":item.node.metadata["status"], "priority":item.node.metadata["priority"],
                "owner_ref":owner, "is_foreign":owner.is_foreign(auth.user_principal().map(|id| id.as_uuid())),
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
