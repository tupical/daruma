//! Execute both REST and MCP reads through one authenticated SQLite snapshot.
use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use daruma_api_dto::query::*;
use futures::TryStreamExt;
use hmac::{Hmac, Mac};
use sha2::Sha256;

fn invalid(message: &'static str) -> ApiError {
    CoreError::validation(message).into()
}
fn unavailable(operation: &str) -> ApiError {
    CoreError::unprocessable("query_capability_unavailable", operation, Value::Null).into()
}

#[derive(Default)]
struct Params(Vec<String>);
impl Params {
    fn bind(&mut self, v: String) -> String {
        self.0.push(v);
        format!("?{}", self.0.len())
    }
}

fn utc_key(column: &str) -> String {
    // Daruma persists UTC RFC3339 with either suffix and variable fractional precision.
    format!("substr({column},1,19) || '.' || substr(substr(replace(replace({column},'+00:00',''),'Z',''),21) || '000000000',1,9)")
}
fn order(keys: &[Sort], alias: &str) -> Vec<(String, &'static str)> {
    keys.iter()
        .map(|k| {
            let col = match k.field {
                SortField::Id => format!("{alias}.id"),
                SortField::Priority => format!("{alias}.priority"),
                SortField::CreatedAt => utc_key(&format!("{alias}.created_at")),
            };
            (
                col,
                match k.direction {
                    Direction::Asc => "ASC",
                    Direction::Desc => "DESC",
                },
            )
        })
        .collect()
}
fn order_by(columns: &[(String, &str)]) -> String {
    columns
        .iter()
        .map(|(c, d)| format!("{c} {d}"))
        .collect::<Vec<_>>()
        .join(",")
}
fn read_context(root: &str, owner: &str, via: &str) -> String {
    format!(
        "'read_context',json_object('root_ref',json_object('task',substr({root}.id,5)),
        'owner_ref',json({owner}),'access_via','{via}')"
    )
}

// Normalize only the server-generated provenance before validating the public row DTO.
fn resolve_owners(row: &mut Value, caller: Option<uuid::Uuid>) {
    if let Some(context) = row.get_mut("read_context") {
        let owner = OwnerRef::from_stored(&context["owner_ref"]);
        context["owner_ref"] = json!(owner);
        context["is_foreign"] = json!(owner.is_foreign(caller));
    }
    for key in ["tasks", "plans"] {
        if let Some(children) = row.get_mut(key).and_then(Value::as_array_mut) {
            for child in children {
                resolve_owners(child, caller);
            }
        }
    }
}

fn projection(fields: &[SelectField], alias: &str) -> Result<String, ApiError> {
    let mut columns = Vec::new();
    for field in fields {
        let (key, col) = match field {
            SelectField::Id => ("id", "id"),
            SelectField::Title => ("title", "title"),
            SelectField::CreatedAt => ("created_at", "created_at"),
            SelectField::UpdatedAt => ("updated_at", "updated_at"),
            SelectField::Description => ("description", "description"),
            SelectField::ProjectId => ("project_id", "project_id"),
            SelectField::ReadContext => {
                // Task stores authorship and assignment, without a separate owner.
                columns.push(read_context(alias, "NULL", "root"));
                continue;
            }
            SelectField::SourceEventId => ("source_event_id", "source_event_id"),
            SelectField::Revision => ("revision", "updated_event_id"),
            SelectField::Status => ("status", "status"),
            SelectField::Priority => ("priority", "priority"),
            SelectField::Assignee => {
                columns.push(format!("'assignee',json(CASE WHEN {alias}.assignee_logical_agent_id IS NOT NULL THEN json_object('logical_agent_id',{alias}.assignee_logical_agent_id) END)"));
                continue;
            }
        };
        columns.push(format!("'{key}',{alias}.{col}"));
    }
    Ok(format!("json_object({})", columns.join(",")))
}

// IDs in plan membership JSON are serialized UUIDs. Relation columns use the
// formatted Daruma ID. WasBlocking is historical and has no current target.
const DEPENDENCIES: &str = "SELECT from_task AS id FROM task_relations WHERE to_task=r.id AND kind='blocks'
    UNION SELECT 'tsk_' || dep.value FROM plan_tasks pt,json_each(pt.depends_on_json) dep WHERE pt.task_id=r.id";
fn needs_dependencies(expr: &Expression) -> bool {
    match expr {
        Expression::Leaf(leaf) => matches!(
            leaf.field,
            FilterField::DependenciesNone | FilterField::DependenciesSatisfied
        ),
        Expression::And { and: v } | Expression::Or { or: v } => v.iter().any(needs_dependencies),
        Expression::Not { not } => needs_dependencies(not),
    }
}
fn predicate(
    expr: &Expression,
    params: &mut Params,
    now: &str,
    agents: &VerifiedQueryAgents,
) -> Result<String, ApiError> {
    match expr {
        Expression::Not { not } => Ok(format!("NOT ({})", predicate(not, params, now, agents)?)),
        Expression::And { and: children } | Expression::Or { or: children } => {
            let op = if matches!(expr, Expression::And { .. }) {
                " AND "
            } else {
                " OR "
            };
            let children = children
                .iter()
                .map(|c| predicate(c, params, now, agents))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!("({})", children.join(op)))
        }
        Expression::Leaf(Leaf { field, op, value }) => {
            let col = match field {
                FilterField::Status => "r.status".into(),FilterField::Priority => "r.priority".into(),
                FilterField::Id => "r.id".into(),FilterField::ProjectId => "r.project_id".into(),
                FilterField::CreatedAt => utc_key("r.created_at"),
                FilterField::ClaimActive => format!("EXISTS (SELECT 1 FROM agent_claims c WHERE c.task_id=r.id AND c.expires_at >= {})",params.bind(now.to_owned())),
                FilterField::Assignee => "r.assignee_logical_agent_id".into(),
                FilterField::DependenciesNone => format!("(NOT EXISTS(SELECT 1 FROM ({DEPENDENCIES})))"),
                FilterField::DependenciesSatisfied => format!("(NOT EXISTS(SELECT 1 FROM ({DEPENDENCIES}) d JOIN tasks t ON t.id=d.id WHERE t.status <> 'done'))"),
                FilterField::ReadinessUnblocked => return Err(unavailable("task start evaluator")),
            };
            if *op == Operator::IsNull {
                return Ok(format!("{col} IS NULL"));
            }
            let value = value
                .as_ref()
                .ok_or_else(|| invalid("missing filter value"))?;
            let bound = match value {
                QueryValue::List(values) => {
                    return Ok(format!(
                        "COALESCE({col} IN (SELECT value FROM json_each({})),0)",
                        params.bind(json!(values).to_string())
                    ))
                }
                QueryValue::Text(s) if *field == FilterField::CreatedAt => s
                    .parse::<daruma_shared::Timestamp>()
                    .map_err(|_| invalid("invalid timestamp"))?
                    .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
                    .trim_end_matches('Z')
                    .to_owned(),
                QueryValue::Text(s) => s.clone(),
                QueryValue::Bool(b) => u8::from(*b).to_string(),
                QueryValue::Agent(selector) => {
                    let aliases = agents
                        .aliases(selector)
                        .ok_or_else(|| unavailable("verified logical agent identity"))?;
                    return Ok(format!(
                        "COALESCE({col} IN (SELECT value FROM json_each({})),0)",
                        params.bind(json!(aliases).to_string())
                    ));
                }
            };
            let cmp = match op {
                Operator::Eq => "=",
                Operator::Lt => "<",
                Operator::Lte => "<=",
                Operator::Gt => ">",
                Operator::Gte => ">=",
                _ => return Err(invalid("invalid operator")),
            };
            Ok(format!(
                "COALESCE(CAST({col} AS TEXT) {cmp} {},0)",
                params.bind(bound)
            ))
        }
    }
}

fn scoped(project: &str, ids: &[ProjectId], params: &mut Params) -> String {
    let ids = ids.iter().map(ToString::to_string).collect::<Vec<_>>();
    format!(
        "{project} IN (SELECT value FROM json_each({}))",
        params.bind(json!(ids).to_string())
    )
}

fn cursor_mac(binding: &[u8], payload: &[u8]) -> Hmac<Sha256> {
    // A restart invalidates outstanding continuations. Cursors grant no authority.
    static SECRET: OnceLock<uuid::Uuid> = OnceLock::new();
    let mut mac =
        Hmac::<Sha256>::new_from_slice(SECRET.get_or_init(uuid::Uuid::new_v4).as_bytes()).unwrap();
    mac.update(binding);
    mac.update(payload);
    mac
}
fn continuation(binding: &[u8], keys: &[String]) -> String {
    let payload = json!(keys).to_string();
    let mac = cursor_mac(binding, payload.as_bytes())
        .finalize()
        .into_bytes();
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(&payload),
        URL_SAFE_NO_PAD.encode(mac)
    )
}
fn resume(
    cursor: &str,
    binding: &[u8],
    columns: &[(String, &str)],
    params: &mut Params,
) -> Result<String, ApiError> {
    let err = || invalid("invalid_cursor");
    let (payload, sig) = cursor.split_once('.').ok_or_else(err)?;
    let payload = URL_SAFE_NO_PAD.decode(payload).map_err(|_| err())?;
    cursor_mac(binding, &payload)
        .verify_slice(&URL_SAFE_NO_PAD.decode(sig).map_err(|_| err())?)
        .map_err(|_| err())?;
    let keys: Vec<String> = serde_json::from_slice(&payload).map_err(|_| err())?;
    if keys.len() != columns.len() {
        return Err(err());
    }
    let mut same = Vec::new();
    let mut branches = Vec::new();
    for ((col, dir), key) in columns.iter().zip(keys) {
        let v = params.bind(key);
        let cmp = if *dir == "ASC" { ">" } else { "<" };
        let mut branch = same.clone();
        branch.push(format!("{col} {cmp} {v}"));
        branches.push(branch.join(" AND "));
        same.push(format!("{col} = {v}"));
    }
    Ok(format!("({})", branches.join(" OR ")))
}

pub(super) async fn execute(
    auth: axum::Extension<AuthContext>,
    State(state): State<AppState>,
    agents: Option<axum::Extension<VerifiedQueryAgents>>,
    Json(request): Json<QueryRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let hash = request.query_hash();
    let q = request.normalized();
    let tasks = q.resource == Resource::Tasks;
    let required = if tasks {
        Capability::TaskRead
    } else {
        Capability::ProjectRead
    };
    auth.require(required).map_err(ApiError::from_missing_cap)?;
    let mut params = Params::default();
    let project = if tasks { "r.project_id" } else { "r.id" };
    let mut conditions = Vec::new();
    if let ProjectFilter::Only { projects } = &auth.scope.projects {
        conditions.push(scoped(project, projects, &mut params));
    }
    match &q.scope {
        Scope::ProjectIds(raw) => {
            let ids = raw
                .iter()
                .map(|s| parse_id::<ProjectId>(s, "project"))
                .collect::<Result<Vec<_>, _>>()?;
            for id in &ids {
                require_project_scope(&auth, Some(*id))?;
            }
            conditions.push(scoped(project, &ids, &mut params));
        }
        Scope::Inbox(_) => {
            require_project_scope(&auth, None)?;
            conditions.push("r.project_id IS NULL".into());
        }
        Scope::AllVisible(_) => {}
    }
    let db = state.projects.pool();
    let mut tx = db
        .begin()
        .await
        .map_err(|_| CoreError::storage("query_incomplete"))?;
    let agents = agents.map(|ext| ext.0).unwrap_or_default();
    if q.assignment_inputs().0 {
        let installed:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pragma_table_info('tasks') WHERE name='assignee_logical_agent_id' AND upper(type)='TEXT')")
            .fetch_one(&mut *tx).await.map_err(|_|CoreError::storage("query_incomplete"))?;
        if !installed {
            return Err(unavailable("durable assignment projection"));
        }
    }
    if q.filter.as_ref().is_some_and(needs_dependencies) {
        for cap in [Capability::TaskRelationRead, Capability::PlanRead] {
            auth.require(cap).map_err(ApiError::from_missing_cap)?;
        }
        let root = if conditions.is_empty() {
            "1".into()
        } else {
            conditions.join(" AND ")
        };
        let sql=format!("SELECT EXISTS(SELECT 1 FROM tasks r WHERE ({root}) AND (
            EXISTS(SELECT 1 FROM ({DEPENDENCIES}) d LEFT JOIN tasks t ON t.id=d.id WHERE t.id IS NULL)
            OR EXISTS(SELECT 1 FROM plan_tasks pt LEFT JOIN plans p ON p.id=pt.plan_id WHERE pt.task_id=r.id AND
                (json_type(pt.depends_on_json)<>'array' OR p.id IS NULL))))");
        let mut check = sqlx::query_scalar::<_, bool>(&sql);
        for v in &params.0 {
            check = check.bind(v);
        }
        if check
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| CoreError::storage("query_incomplete"))?
        {
            return Err(unavailable("verified dependency context"));
        }
    }
    let now = daruma_shared::time::now();
    if let Some(filter) = &q.filter {
        conditions.push(predicate(filter, &mut params, &now.to_rfc3339(), &agents)?);
    }
    let fields = q.select.as_deref().expect("normalized projection");
    let mut item = projection(fields, "r")?;
    if let Some(include) = &q.include {
        if let Some(child) = &include.tasks {
            auth.require(Capability::TaskRead)
                .map_err(ApiError::from_missing_cap)?;
            let selected = projection(&child.select, "t")?;
            let sort = order_by(&order(&child.sort, "t"));
            let limit = child.limit;
            item=format!("json_set({item},'$.tasks',json((SELECT CASE WHEN count(*)>0 THEN json_group_array(json(child)) END FROM (SELECT {selected} child FROM tasks t WHERE t.project_id=r.id ORDER BY {sort} LIMIT {limit}))))");
        }
        if let Some(plans) = &include.plans {
            auth.require(Capability::PlanRead)
                .map_err(ApiError::from_missing_cap)?;
            let mut columns = Vec::new();
            for field in &plans.select {
                let key = match field {
                    PlanField::Id => "id",
                    PlanField::ProjectId => "project_id",
                    PlanField::Title => "title",
                    PlanField::Description => "description",
                    PlanField::Status => "status",
                    PlanField::ReadContext => {
                        columns.push(read_context("r", "p.owner_json", "plan_membership"));
                        continue;
                    }
                    PlanField::ArchivedAt => "archived_at",
                };
                columns.push(format!("'{key}',p.{key}"));
            }
            // The authenticated root and stored membership are read in the same snapshot.
            let allowed = params.bind(daruma_storage::PlanRepo::root_projects_json(
                &auth.scope.projects,
            ));
            let memberships = daruma_storage::PlanRepo::readable_memberships_sql(&allowed);
            let cols = columns.join(",");
            item=format!("json_set({item},'$.plans',json((SELECT CASE WHEN count(*)>32 OR min(ok)=0 THEN 'null' ELSE json_group_array(json(child)) END FROM
                (SELECT json_object({cols}) child, (p.id IS NOT NULL) ok
                 FROM ({memberships}) pt LEFT JOIN plans p ON pt.plan_id=p.id WHERE pt.task_id=r.id ORDER BY pt.plan_id LIMIT 33))))");
        }
    }
    let columns = order(q.sort.as_deref().expect("normalized sort"), "r");
    let limit = request.limit.unwrap_or(50) as usize;
    let cursor = request.cursor;
    let db_id: String = sqlx::query_scalar("SELECT server_id FROM server_identity WHERE id=1")
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| CoreError::storage("query_incomplete"))?;
    let binding = json!([
        db_id,
        auth.token_id,
        auth.scope,
        auth.principal_id,
        agents,
        hash
    ])
    .to_string();
    if let Some(cursor) = cursor {
        conditions.push(resume(&cursor, binding.as_bytes(), &columns, &mut params)?);
    }
    let table = if tasks { "tasks" } else { "projects" };
    let condition = if conditions.is_empty() {
        "1".to_string()
    } else {
        conditions.join(" AND ")
    };
    let keys = columns
        .iter()
        .map(|(c, _)| c.as_str())
        .collect::<Vec<_>>()
        .join(",");
    // Apply scope, predicate and keyset before hydrating any projected task or plan.
    let ordering = order_by(&columns);
    let sql=format!("WITH page AS MATERIALIZED (SELECT r.id,json_array({keys}) AS continuation
        FROM {table} r WHERE {condition} ORDER BY {ordering} LIMIT {})
        SELECT {item},page.continuation FROM page JOIN {table} r ON r.id=page.id ORDER BY {ordering}",limit+1);
    let mut query = sqlx::query_as::<_, (String, String)>(&sql);
    for value in params.0 {
        query = query.bind(value);
    }
    let mut rows = Vec::with_capacity(limit + 1);
    let mut total_bytes = 0;
    {
        let mut result = query.fetch(&mut *tx);
        while let Some(row) = result
            .try_next()
            .await
            .map_err(|_| CoreError::storage("query_incomplete"))?
        {
            if rows.len() < limit {
                total_bytes += row.0.len();
                if total_bytes > 1024 * 1024 {
                    return Err(CoreError::unprocessable(
                        "query_budget_exceeded",
                        "response exceeds 1 MiB",
                        Value::Null,
                    )
                    .into());
                }
            }
            rows.push(row);
        }
    }
    tx.commit()
        .await
        .map_err(|_| CoreError::storage("query_incomplete"))?;
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    let next_cursor = if has_more {
        let keys: Vec<String> = serde_json::from_str(&rows[limit - 1].1)
            .map_err(|_| CoreError::storage("invalid stored sort key"))?;
        Some(continuation(binding.as_bytes(), &keys))
    } else {
        None
    };
    let caller = auth.user_principal().map(|id| id.as_uuid());
    let bytes = if tasks {
        encode_page::<TaskRow>(rows, hash, next_cursor, now, caller)?
    } else {
        encode_page::<ProjectRow>(rows, hash, next_cursor, now, caller)?
    };
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        bytes,
    ))
}

fn encode_page<T: ProjectedRow + serde::de::DeserializeOwned + Serialize>(
    rows: Vec<(String, String)>,
    hash: String,
    next_cursor: Option<String>,
    now: daruma_shared::Timestamp,
    caller: Option<uuid::Uuid>,
) -> Result<Vec<u8>, ApiError> {
    let mut items: Vec<T> = Vec::with_capacity(rows.len());
    for (row, _) in rows {
        let mut value: Value = serde_json::from_str(&row)
            .map_err(|_| CoreError::storage("invalid stored query row"))?;
        if value.get("plans") == Some(&Value::Null) {
            return Err(unavailable("verified or bounded plan context"));
        }
        resolve_owners(&mut value, caller);
        let typed = serde_json::from_value(value)
            .map_err(|_| CoreError::storage("invalid stored query row"))?;
        items.push(typed);
    }
    let has_more = next_cursor.is_some();
    let page = QueryResponse {
        resource: T::RESOURCE,
        query_contract: QueryContract::V1,
        semantics_version: SemanticsVersion::TaskStartV1,
        query_hash: hash,
        items,
        has_more,
        next_cursor,
        complete: true,
        evaluated_at: now,
        consistency: QueryConsistency::RequestSnapshot,
    };
    let bytes = serde_json::to_vec(&page).map_err(|_| CoreError::storage("query_incomplete"))?;
    if bytes.len() > 1024 * 1024 {
        return Err(CoreError::unprocessable(
            "query_budget_exceeded",
            "response exceeds 1 MiB",
            Value::Null,
        )
        .into());
    }
    Ok(bytes)
}
