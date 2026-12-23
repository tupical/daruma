//! Version 1 of the shared REST and MCP query contract.
use serde::{Deserialize, Serialize};

/// Version and resource are explicit so older servers cannot silently ignore a query.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(try_from = "RawQueryRequest")]
pub struct QueryRequest {
    pub query_version: QueryVersion,
    pub resource: Resource,
    pub scope: Scope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Expression>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select: Option<Vec<SelectField>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Include>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<Vec<Sort>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawQueryRequest {
    query_version: QueryVersion,
    resource: Resource,
    scope: Scope,
    #[serde(default, deserialize_with = "selected")]
    filter: Option<Expression>,
    #[serde(default, deserialize_with = "selected")]
    select: Option<Vec<SelectField>>,
    #[serde(default, deserialize_with = "selected")]
    include: Option<Include>,
    #[serde(default, deserialize_with = "selected")]
    sort: Option<Vec<Sort>>,
    #[serde(default, deserialize_with = "selected")]
    limit: Option<u16>,
    #[serde(default, deserialize_with = "selected")]
    cursor: Option<String>,
}

impl TryFrom<RawQueryRequest> for QueryRequest {
    type Error = &'static str;
    fn try_from(mut raw: RawQueryRequest) -> Result<Self, Self::Error> {
        let scope_valid = match &raw.scope {
            Scope::Inbox(v) | Scope::AllVisible(v) => *v,
            Scope::ProjectIds(ids) => {
                !ids.is_empty()
                    && ids.len() <= 100
                    && ids
                        .iter()
                        .all(|id| id.parse::<daruma_shared::ProjectId>().is_ok())
            }
        };
        if !scope_valid
            || raw.limit.is_some_and(|n| !(1..=200).contains(&n))
            || raw
                .select
                .as_ref()
                .is_some_and(|fields| fields.is_empty() || fields.len() > 16)
            || raw
                .sort
                .as_ref()
                .is_some_and(|keys| keys.is_empty() || keys.len() > 2)
            || raw
                .cursor
                .as_ref()
                .is_some_and(|c| c.is_empty() || c.len() > 4096)
        {
            return Err("invalid query scope or bounds");
        }
        fn duplicates<T: PartialEq>(values: &[T]) -> bool {
            values
                .iter()
                .enumerate()
                .any(|(i, v)| values[..i].contains(v))
        }
        let duplicate_sort =
            |keys: &[Sort]| duplicates(&keys.iter().map(|key| &key.field).collect::<Vec<_>>());
        if raw.select.as_deref().is_some_and(duplicates)
            || raw.sort.as_deref().is_some_and(duplicate_sort)
        {
            return Err("duplicate selection or sort key");
        }
        if raw.resource == Resource::Projects
            && (matches!(raw.scope, Scope::Inbox(_))
                || raw.filter.is_some()
                || raw.select.as_ref().is_some_and(|fields| {
                    fields.iter().any(|field| {
                        !matches!(
                            field,
                            SelectField::Id
                                | SelectField::Title
                                | SelectField::Description
                                | SelectField::CreatedAt
                                | SelectField::UpdatedAt
                        )
                    })
                })
                || raw
                    .sort
                    .as_ref()
                    .is_some_and(|keys| keys.iter().any(|key| key.field == SortField::Priority)))
        {
            return Err("unsupported project field");
        }
        if let Some(expr) = &raw.filter {
            let (mut nodes, mut leaves) = (0, 0);
            if !expr.within_budget(1, &mut nodes, &mut leaves) {
                return Err("query too complex");
            }
        }
        if let Some(include) = &raw.include {
            if (include.plans.is_some() && raw.resource != Resource::Tasks)
                || (include.tasks.is_some() && raw.resource != Resource::Projects)
                || (include.plans.is_none() && include.tasks.is_none())
                || include.plans.as_ref().is_some_and(|p| {
                    duplicates(&p.select) || p.select.is_empty() || p.select.len() > 8
                })
                || include.tasks.as_ref().is_some_and(|t| {
                    duplicates(&t.select)
                        || duplicate_sort(&t.sort)
                        || t.select.is_empty()
                        || t.select.len() > 16
                        || t.sort.is_empty()
                        || t.sort.len() > 2
                        || !(1..=200).contains(&t.limit)
                })
            {
                return Err("invalid related projection");
            }
        }
        if let Scope::ProjectIds(ids) = &mut raw.scope {
            let canonical = ids
                .iter()
                .map(|s| s.parse::<daruma_shared::ProjectId>().map(|x| x.to_string()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| "invalid project ID")?;
            if duplicates(&canonical) {
                return Err("duplicate project ID");
            }
            *ids = canonical;
        }
        Ok(Self {
            query_version: raw.query_version,
            resource: raw.resource,
            scope: raw.scope,
            filter: raw.filter,
            select: raw.select,
            include: raw.include,
            sort: raw.sort,
            limit: raw.limit,
            cursor: raw.cursor,
        })
    }
}

impl QueryRequest {
    /// The host resolves these labels from authenticated context before the SQLite read.
    pub fn assignment_inputs(&self) -> (bool, Vec<&AgentSelector>) {
        fn collect<'a>(
            expr: &'a Expression,
            used: &mut bool,
            selectors: &mut Vec<&'a AgentSelector>,
        ) {
            match expr {
                Expression::And { and: v } | Expression::Or { or: v } => {
                    for child in v {
                        collect(child, used, selectors);
                    }
                }
                Expression::Not { not } => collect(not, used, selectors),
                Expression::Leaf(leaf) if leaf.field == FilterField::Assignee => {
                    *used = true;
                    if let Some(QueryValue::Agent(selector)) = &leaf.value {
                        selectors.push(selector);
                    }
                }
                _ => {}
            }
        }
        let mut used = self
            .select
            .iter()
            .flatten()
            .any(|f| *f == SelectField::Assignee)
            || self
                .include
                .as_ref()
                .and_then(|i| i.tasks.as_ref())
                .is_some_and(|t| t.select.contains(&SelectField::Assignee));
        let mut selectors = Vec::new();
        if let Some(filter) = &self.filter {
            collect(filter, &mut used, &mut selectors);
        }
        (used, selectors)
    }

    /// Canonical semantics exclude page size and cursor, which may change between reads.
    pub fn normalized(&self) -> Self {
        let mut q = self.clone();
        q.limit = None;
        q.cursor = None;
        q.select.get_or_insert_with(|| match q.resource {
            Resource::Tasks => vec![
                SelectField::Id,
                SelectField::Title,
                SelectField::Status,
                SelectField::Priority,
                SelectField::ProjectId,
                SelectField::Revision,
            ],
            Resource::Projects => vec![SelectField::Id, SelectField::Title],
        });
        fn stable(keys: &mut Vec<Sort>) {
            if !keys.iter().any(|k| k.field == SortField::Id) {
                keys.push(Sort {
                    field: SortField::Id,
                    direction: Direction::Asc,
                });
            }
        }
        stable(q.sort.get_or_insert_with(|| {
            vec![Sort {
                field: SortField::CreatedAt,
                direction: Direction::Asc,
            }]
        }));
        if let Some(tasks) = q.include.as_mut().and_then(|i| i.tasks.as_mut()) {
            stable(&mut tasks.sort);
        }
        q
    }
    pub fn query_hash(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut v = serde_json::json!(self.normalized());
        v.sort_all_objects();
        format!("{:x}", Sha256::digest(v.to_string().as_bytes()))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(try_from = "u8", into = "u8")]
pub struct QueryVersion;
impl TryFrom<u8> for QueryVersion {
    type Error = &'static str;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unsupported query version")
        }
    }
}
impl From<QueryVersion> for u8 {
    fn from(_: QueryVersion) -> Self {
        1
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Resource {
    Tasks,
    Projects,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Scope {
    ProjectIds(Vec<String>),
    Inbox(bool),
    AllVisible(bool),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged, deny_unknown_fields)]
pub enum Expression {
    And {
        #[serde(deserialize_with = "non_empty")]
        and: Vec<Expression>,
    },
    Or {
        #[serde(deserialize_with = "non_empty")]
        or: Vec<Expression>,
    },
    Not {
        not: Box<Expression>,
    },
    Leaf(Leaf),
}

impl Expression {
    fn within_budget(&self, depth: usize, nodes: &mut usize, leaves: &mut usize) -> bool {
        *nodes += 1;
        if depth > 6 || *nodes > 128 {
            return false;
        }
        match self {
            Expression::And { and } | Expression::Or { or: and } => {
                and.len() <= 16
                    && and
                        .iter()
                        .all(|expr| expr.within_budget(depth + 1, nodes, leaves))
            }
            Expression::Not { not } => not.within_budget(depth + 1, nodes, leaves),
            Expression::Leaf(_) => {
                *leaves += 1;
                *leaves <= 64
            }
        }
    }
}

fn non_empty<'de, D>(deserializer: D) -> Result<Vec<Expression>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let values = Vec::<Expression>::deserialize(deserializer)?;
    if values.is_empty() {
        return Err(serde::de::Error::custom(
            "expression list must not be empty",
        ));
    }
    Ok(values)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(try_from = "RawLeaf")]
pub struct Leaf {
    pub field: FilterField,
    pub op: Operator,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<QueryValue>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum QueryValue {
    Bool(bool),
    Text(String),
    List(Vec<String>),
    Agent(AgentSelector),
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentSelector {
    #[serde(rename = "self")]
    Acting(bool),
    LogicalAgentId(LogicalAgentId),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLeaf {
    field: FilterField,
    op: Operator,
    #[serde(default, deserialize_with = "selected")]
    value: Option<QueryValue>,
}

impl TryFrom<RawLeaf> for Leaf {
    type Error = &'static str;
    fn try_from(mut raw: RawLeaf) -> Result<Self, Self::Error> {
        if !raw.field.operators().contains(&raw.op) {
            return Err("unsupported field/operator combination");
        }
        let normalize = |s: &mut String| -> Result<(), &'static str> {
            match raw.field {
                FilterField::Id => {
                    *s = s
                        .parse::<daruma_shared::TaskId>()
                        .map_err(|_| "invalid task id")?
                        .to_string()
                }
                FilterField::ProjectId => {
                    *s = s
                        .parse::<daruma_shared::ProjectId>()
                        .map_err(|_| "invalid project id")?
                        .to_string()
                }
                FilterField::CreatedAt => {
                    *s = s
                        .parse::<daruma_shared::Timestamp>()
                        .map_err(|_| "invalid timestamp")?
                        .to_rfc3339()
                }
                FilterField::Priority => {
                    serde_json::from_value::<daruma_domain::task::Priority>(serde_json::json!(s))
                        .map_err(|_| "invalid priority")?;
                }
                FilterField::Status => {
                    serde_json::from_value::<daruma_domain::task::Status>(serde_json::json!(s))
                        .map_err(|_| "invalid status")?;
                }
                _ => return Err("expected typed selector or boolean"),
            }
            Ok(())
        };
        match (&raw.op, &mut raw.value) {
            (Operator::IsNull, None) => {}
            (Operator::In, Some(QueryValue::List(items))) if (1..=100).contains(&items.len()) => {
                for v in items {
                    normalize(v)?;
                }
            }
            (Operator::In | Operator::IsNull, _) => return Err("invalid set or null test"),
            (_, Some(QueryValue::Text(v))) => normalize(v)?,
            (Operator::Eq, Some(QueryValue::Bool(_)))
                if matches!(
                    raw.field,
                    FilterField::DependenciesNone
                        | FilterField::DependenciesSatisfied
                        | FilterField::ReadinessUnblocked
                        | FilterField::ClaimActive
                ) => {}
            (
                Operator::Eq,
                Some(QueryValue::Agent(
                    AgentSelector::Acting(true) | AgentSelector::LogicalAgentId(_),
                )),
            ) if raw.field == FilterField::Assignee => {}
            _ => return Err("invalid predicate value"),
        }
        Ok(Self {
            field: raw.field,
            op: raw.op,
            value: raw.value,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Operator {
    Eq,
    In,
    IsNull,
    Lt,
    Lte,
    Gt,
    Gte,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub enum FilterField {
    #[serde(rename = "id")]
    Id,
    #[serde(rename = "project_id")]
    ProjectId,
    #[serde(rename = "status")]
    Status,
    #[serde(rename = "priority")]
    Priority,
    #[serde(rename = "created_at")]
    CreatedAt,
    #[serde(rename = "assignee")]
    Assignee,
    #[serde(rename = "claim.active")]
    ClaimActive,
    #[serde(rename = "dependencies.none")]
    DependenciesNone,
    #[serde(rename = "dependencies.satisfied")]
    DependenciesSatisfied,
    #[serde(rename = "readiness.unblocked")]
    ReadinessUnblocked,
}

impl FilterField {
    pub const ALL: &'static [Self] = &[
        Self::Id,
        Self::ProjectId,
        Self::Status,
        Self::Priority,
        Self::CreatedAt,
        Self::Assignee,
        Self::ClaimActive,
        Self::DependenciesNone,
        Self::DependenciesSatisfied,
        Self::ReadinessUnblocked,
    ];
    pub fn operators(&self) -> &'static [Operator] {
        use Operator::*;
        match self {
            Self::Id | Self::Status | Self::Priority => &[Eq, In],
            Self::ProjectId => &[Eq, In, IsNull],
            Self::Assignee => &[Eq, IsNull],
            Self::CreatedAt => &[Eq, Lt, Lte, Gt, Gte],
            Self::ClaimActive
            | Self::DependenciesNone
            | Self::DependenciesSatisfied
            | Self::ReadinessUnblocked => &[Eq],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LogicalAgentId(pub uuid::Uuid);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogicalAgentRef {
    pub logical_agent_id: LogicalAgentId,
}

/// Server-side request extension. Only the authenticated host constructs it.
#[derive(Clone, Default, serde::Serialize)]
pub struct VerifiedQueryAgents {
    pub acting: Option<uuid::Uuid>,
    pub groups: std::collections::BTreeMap<uuid::Uuid, Vec<uuid::Uuid>>,
}
impl VerifiedQueryAgents {
    pub fn aliases(&self, selector: &AgentSelector) -> Option<&Vec<uuid::Uuid>> {
        let id = match selector {
            AgentSelector::Acting(true) => self.acting?,
            AgentSelector::LogicalAgentId(id) => id.0,
            _ => return None,
        };
        self.groups.get(&id)
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Sort {
    pub field: SortField,
    pub direction: Direction,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Include {
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub plans: Option<PlanProjection>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub tasks: Option<TaskProjection>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PlanProjection {
    pub select: Vec<PlanField>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PlanField {
    Description,
    ReadContext,
    Id,
    ProjectId,
    Title,
    Status,
    ArchivedAt,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TaskProjection {
    pub select: Vec<SelectField>,
    pub sort: Vec<Sort>,
    pub limit: u16,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SelectField {
    SourceEventId,
    ReadContext,
    Id,
    ProjectId,
    Title,
    Description,
    Status,
    Priority,
    CreatedAt,
    UpdatedAt,
    Assignee,
    Revision,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SortField {
    Id,
    CreatedAt,
    Priority,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Asc,
    Desc,
}

/// A complete page evaluated against one request snapshot; it is not a cross-page snapshot.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct QueryResponse<T> {
    pub query_contract: QueryContract,
    pub resource: Resource,
    pub semantics_version: SemanticsVersion,
    pub query_hash: String,
    pub items: Vec<T>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub complete: bool,
    pub evaluated_at: daruma_shared::Timestamp,
    pub consistency: QueryConsistency,
}

impl<T: ProjectedRow + serde::Serialize> serde::Serialize for QueryResponse<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.validate_page().map_err(serde::ser::Error::custom)?;
        Self::serialize(self, serializer)
    }
}
impl<'de, T: ProjectedRow + Deserialize<'de>> Deserialize<'de> for QueryResponse<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let page = Self::deserialize(deserializer)?;
        page.validate_page().map_err(serde::de::Error::custom)?;
        Ok(page)
    }
}
pub trait ProjectedRow {
    const RESOURCE: Resource;
}
impl ProjectedRow for ProjectRow {
    const RESOURCE: Resource = Resource::Projects;
}
impl ProjectedRow for TaskRow {
    const RESOURCE: Resource = Resource::Tasks;
}
impl<T: ProjectedRow> QueryResponse<T> {
    fn validate_page(&self) -> Result<(), &'static str> {
        if !self.complete
            || self.items.len() > 200
            || self.query_hash.len() != 64
            || !self
                .query_hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("invalid complete page or SHA-256 query hash");
        }
        if self.resource != T::RESOURCE {
            return Err("resource does not match projection");
        }
        if self.has_more != self.next_cursor.is_some() || self.next_cursor.as_deref() == Some("") {
            return Err("has_more requires exactly one nonempty continuation cursor");
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub enum QueryContract {
    #[serde(rename = "daruma_query_v1")]
    V1,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub enum SemanticsVersion {
    #[serde(rename = "task_start_v1")]
    TaskStartV1,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub enum QueryConsistency {
    #[serde(rename = "request_snapshot")]
    RequestSnapshot,
}

/// Output of a trusted resolver, never an authority supplied in a query.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReadContext {
    pub root_ref: RootRef,
    pub owner_ref: OwnerRef,
    #[serde(deserialize_with = "Option::deserialize")]
    pub is_foreign: Option<bool>,
    pub access_via: AccessVia,
    /// Versioned target or source reference, when available for this item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_link: Option<OwnerLink>,
}

/// Direction of the first edge from the read root toward the item.
/// Outgoing leaves the root, incoming points back to it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LinkDirection {
    Incoming,
    Outgoing,
}

/// What the owner confirmed about the target version during this read.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LinkResolution {
    Current,
    Stale,
    Unverified,
    Unavailable,
}

/// A reference to a target in its owner's namespace. It grants no access.
/// Relation and direction describe the link as seen from the read root.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct OwnerLink {
    pub owner: String,
    pub kind: String,
    pub id: String,
    pub version: Option<String>,
    pub relation: String,
    pub direction: LinkDirection,
    pub resolution: LinkResolution,
}

impl OwnerLink {
    fn validate(&self) -> Result<(), &'static str> {
        if matches!(
            self.resolution,
            LinkResolution::Current | LinkResolution::Stale
        ) && self
            .version
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            return Err("current and stale owner links require a version");
        }
        Ok(())
    }
}

impl Serialize for OwnerLink {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.validate().map_err(serde::ser::Error::custom)?;
        Self::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for OwnerLink {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let link = Self::deserialize(deserializer)?;
        link.validate().map_err(serde::de::Error::custom)?;
        Ok(link)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnerRef {
    User { id: uuid::Uuid },
    Workspace,
    Unknown,
}

impl OwnerRef {
    pub fn from_stored(owner: &serde_json::Value) -> Self {
        match owner["kind"].as_str() {
            Some("workspace") => Self::Workspace,
            Some("user") => owner["id"]
                .as_str()
                .and_then(|id| id.parse().ok())
                .map(|id| Self::User { id })
                .unwrap_or(Self::Unknown),
            _ => Self::Unknown,
        }
    }

    pub fn is_foreign(self, caller: Option<uuid::Uuid>) -> Option<bool> {
        match self {
            Self::User { id } => caller.map(|caller| caller != id),
            Self::Workspace | Self::Unknown => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RootRef {
    Task(daruma_shared::TaskId),
    Plan(daruma_shared::PlanId),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AccessVia {
    Root,
    PlanMembership,
    PlanKnowledge,
    KnowledgeIncident,
    DocumentTask,
    LinkedContext,
    Dependency,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProjectRow {
    #[serde(
        default,
        deserialize_with = "selected_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<daruma_shared::ProjectId>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    #[serde(
        default,
        deserialize_with = "selected_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub created_at: Option<daruma_shared::Timestamp>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<daruma_shared::Timestamp>,
    #[serde(
        default,
        deserialize_with = "selected_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub tasks: Option<Option<Vec<TaskRow>>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TaskRow {
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_context: Option<ReadContext>,
    #[serde(
        default,
        deserialize_with = "selected_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<daruma_shared::TaskId>,
    #[serde(
        default,
        deserialize_with = "selected_nullable_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_id: Option<Option<daruma_shared::ProjectId>>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub status: Option<daruma_domain::task::Status>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub priority: Option<daruma_domain::task::Priority>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub created_at: Option<daruma_shared::Timestamp>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<daruma_shared::Timestamp>,
    #[serde(
        default,
        deserialize_with = "selected_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub assignee: Option<Option<LogicalAgentRef>>,
    #[serde(
        default,
        deserialize_with = "selected_nullable_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub revision: Option<Option<daruma_shared::EventId>>,
    #[serde(
        default,
        deserialize_with = "selected_nullable_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_event_id: Option<Option<daruma_shared::EventId>>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub plans: Option<Vec<PlanRow>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PlanRow {
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_context: Option<ReadContext>,
    #[serde(
        default,
        deserialize_with = "selected_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<daruma_shared::PlanId>,
    #[serde(
        default,
        deserialize_with = "selected_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_id: Option<daruma_shared::ProjectId>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    #[serde(
        default,
        deserialize_with = "selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub status: Option<daruma_domain::plan::PlanStatus>,
    #[serde(
        default,
        deserialize_with = "selected_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub archived_at: Option<Option<daruma_shared::Timestamp>>,
}

fn selected_id<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let value = String::deserialize(deserializer)?;
    value.parse().map(Some).map_err(serde::de::Error::custom)
}

fn selected_nullable_id<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    Option::<String>::deserialize(deserializer)?
        .map(|value| value.parse().map_err(serde::de::Error::custom))
        .transpose()
        .map(Some)
}

fn selected<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn selected_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn response_requires_known_contract_and_consistency() {
        let input = r#"{"query_contract":"daruma_query_v1","resource":"tasks","semantics_version":"task_start_v1","query_hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","items":[],"next_cursor":null,"has_more":false,"complete":true,"evaluated_at":"2026-01-01T00:00:00Z","consistency":"request_snapshot"}"#;
        let page: QueryResponse<TaskRow> = serde_json::from_str(input).unwrap();
        assert_eq!(
            serde_json::from_str::<QueryResponse<TaskRow>>(&serde_json::to_string(&page).unwrap())
                .unwrap(),
            page
        );
        assert!(serde_json::from_str::<QueryResponse<TaskRow>>(
            &input.replace("request_snapshot", "eventual")
        )
        .is_err());
        assert!(serde_json::from_str::<QueryResponse<TaskRow>>(
            &input.replace("daruma_query_v1", "daruma_query_v2")
        )
        .is_err());
    }
    #[test]
    fn rejects_invalid_operator_for_boolean_field() {
        let request = r#"{"query_version":1,"resource":"tasks","scope":{"all_visible":true},"filter":{"field":"claim.active","op":"lt","value":true}}"#;
        assert!(serde_json::from_str::<QueryRequest>(request).is_err());
    }
    #[test]
    fn rejects_duplicate_keys_in_assignee_selector() {
        let input = r#"{"field":"assignee","op":"eq","value":{"self":false,"self":true}}"#;
        assert!(serde_json::from_str::<Leaf>(input).is_err());
        let request = format!(
            r#"{{"query_version":1,"resource":"tasks","scope":{{"all_visible":true}},"filter":{input}}}"#
        );
        assert!(serde_json::from_str::<QueryRequest>(&request).is_err());
    }
    #[test]
    fn rejects_duplicate_filter_fields() {
        let query = r#"{"query_version":1,"resource":"tasks","scope":{"all_visible":true},"filter":{"field":"status","field":"priority","op":"eq","value":"p1"}}"#;
        assert!(serde_json::from_str::<QueryRequest>(query).is_err());
    }
    #[test]
    fn rejects_task_only_projection_on_projects() {
        let input = r#"{"query_version":1,"resource":"projects","scope":{"all_visible":true},"select":["assignee"]}"#;
        assert!(serde_json::from_str::<QueryRequest>(input).is_err());
    }
    #[test]
    fn rejects_expression_budget_overflow() {
        let leaf = serde_json::json!({"field":"claim.active","op":"eq","value":true});
        let query = |filter| {
            serde_json::json!({"query_version":1,"resource":"tasks","scope":{"all_visible":true},"filter":filter}).to_string()
        };
        assert!(serde_json::from_str::<QueryRequest>(&query(
            serde_json::json!({"and":vec![leaf.clone(); 16]})
        ))
        .is_ok());
        assert!(serde_json::from_str::<QueryRequest>(&query(
            serde_json::json!({"and":vec![leaf.clone(); 17]})
        ))
        .is_err());
        let mut deep = leaf;
        for _ in 0..6 {
            deep = serde_json::json!({"not":deep});
        }
        assert!(serde_json::from_str::<QueryRequest>(&query(deep)).is_err());
        assert!(serde_json::from_str::<QueryRequest>(&query(
            serde_json::json!({"field":"status","op":"in","value":vec!["todo"; 101]})
        ))
        .is_err());
    }
    #[test]
    fn per_project_latest_is_a_nested_bounded_projection() {
        let query = r#"{"query_version":1,"resource":"projects","scope":{"all_visible":true},"select":["id","title"],"include":{"tasks":{"select":["created_at"],"sort":[{"field":"created_at","direction":"desc"},{"field":"id","direction":"asc"}],"limit":1}}}"#;
        let parsed: QueryRequest = serde_json::from_str(query).unwrap();
        assert_eq!(parsed.include.unwrap().tasks.unwrap().limit, 1);
        let invalid = query.replace("\"projects\"", "\"tasks\"");
        assert!(serde_json::from_str::<QueryRequest>(&invalid).is_err());
    }
    #[test]
    fn rejects_invalid_scope_and_request_bounds() {
        for fragment in [
            r#""scope":{"all_visible":false}"#,
            r#""scope":{"project_ids":[]}"#,
            r#""scope":{"project_ids":["bad"]}"#,
            r#""scope":{"inbox":true},"limit":0"#,
            r#""scope":{"inbox":true},"limit":201"#,
            r#""scope":{"inbox":true},"cursor":"""#,
        ] {
            let query = format!(r#"{{"query_version":1,"resource":"tasks",{fragment}}}"#);
            assert!(
                serde_json::from_str::<QueryRequest>(&query).is_err(),
                "{query}"
            );
        }
    }
    #[test]
    fn rejects_unknown_select_and_sort_fields() {
        for query in [
            r#"{"query_version":1,"resource":"tasks","scope":{"all_visible":true},"select":["invented"]}"#,
            r#"{"query_version":1,"resource":"tasks","scope":{"all_visible":true},"sort":[{"field":"invented","direction":"asc"}]}"#,
        ] {
            assert!(serde_json::from_str::<QueryRequest>(query).is_err());
        }
        assert!(serde_json::from_str::<QueryRequest>(r#"{"query_version":1,"resource":"tasks","scope":{"all_visible":true},"select":["id","title"],"sort":[{"field":"created_at","direction":"desc"}]}"#).is_ok());
    }
    #[test]
    fn null_predicate_round_trips_without_value() {
        let leaf: Leaf = serde_json::from_str(r#"{"field":"project_id","op":"is_null"}"#).unwrap();
        let encoded = serde_json::to_string(&leaf).unwrap();
        assert!(!encoded.contains("value"));
        assert_eq!(serde_json::from_str::<Leaf>(&encoded).unwrap(), leaf);
    }
    #[test]
    fn validates_field_operator_and_value_together() {
        for invalid in [
            r#"{"field":"status","op":"lt","value":"todo"}"#,
            r#"{"field":"status","op":"eq","value":"active"}"#,
            r#"{"field":"status","op":"in","value":[]}"#,
            r#"{"field":"priority","op":"eq","value":"p4"}"#,
            r#"{"field":"id","op":"eq","value":"not-an-id"}"#,
            r#"{"field":"assignee","op":"eq","value":{"self":false}}"#,
            r#"{"field":"project_id","op":"is_null","value":true}"#,
            r#"{"field":"project_id","op":"is_null","value":null}"#,
        ] {
            assert!(serde_json::from_str::<Leaf>(invalid).is_err(), "{invalid}");
        }
        for valid in [
            r#"{"field":"status","op":"in","value":["todo","done"]}"#,
            r#"{"field":"assignee","op":"eq","value":{"self":true}}"#,
            r#"{"field":"project_id","op":"is_null"}"#,
            r#"{"field":"created_at","op":"gt","value":"2026-01-01T00:00:00Z"}"#,
        ] {
            assert!(serde_json::from_str::<Leaf>(valid).is_ok(), "{valid}");
        }
    }
    #[test]
    fn rejects_empty_boolean_groups() {
        for input in [r#"{"and":[]}"#, r#"{"or":[]}"#] {
            assert!(serde_json::from_str::<Expression>(input).is_err());
        }
        assert!(serde_json::from_str::<Expression>(
            r#"{"and":[{"field":"claim.active","op":"eq","value":true}]}"#
        )
        .is_ok());
    }
    #[test]
    fn rejects_expression_with_multiple_variants_or_extra_keys() {
        for filter in [
            r#"{"and":[],"not":{"field":"claim.active","op":"eq","value":true}}"#,
            r#"{"not":{"field":"claim.active","op":"eq","value":true},"extra":1}"#,
            r#"{"field":"claim.active","op":"eq","value":true,"extra":1}"#,
        ] {
            assert!(
                serde_json::from_str::<Expression>(filter).is_err(),
                "{filter}"
            );
        }
    }
    #[test]
    fn accepts_boolean_eq_and_rejects_non_boolean_values() {
        for value in ["true", "false"] {
            let request = format!(r#"{{"field":"dependencies.none","op":"eq","value":{value}}}"#);
            assert!(serde_json::from_str::<Leaf>(&request).is_ok());
        }
        for value in ["null", "1", "\"true\""] {
            let request = format!(r#"{{"field":"dependencies.none","op":"eq","value":{value}}}"#);
            assert!(serde_json::from_str::<Leaf>(&request).is_err());
        }
    }
    #[test]
    fn rejects_unknown_operator() {
        let request = r#"{"query_version":1,"resource":"tasks","scope":{"all_visible":true},"filter":{"field":"status","op":"invented","value":"todo"}}"#;
        assert!(serde_json::from_str::<QueryRequest>(request).is_err());
    }
    #[test]
    fn rejects_unknown_filter_field() {
        let request = r#"{"query_version":1,"resource":"tasks","scope":{"all_visible":true},"filter":{"field":"invented","op":"eq","value":true}}"#;
        assert!(serde_json::from_str::<QueryRequest>(request).is_err());
    }
}

#[cfg(test)]
mod owner_link_tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn read_context_round_trips_with_and_without_owner_link() {
        let id = uuid::Uuid::new_v4();
        let mut context = json!({"owner_ref":{"kind":"user","id":id},"root_ref":{"task":id},
            "is_foreign":false,"access_via":"plan_knowledge"});
        let legacy: ReadContext = serde_json::from_value(context.clone()).unwrap();
        assert_eq!(serde_json::to_value(legacy).unwrap(), context);

        context["owner_link"] = json!({"owner":"kioku","kind":"knowledge","id":"k-1",
            "version":"v2","relation":"plan_knowledge","direction":"outgoing","resolution":"current"});
        let linked: ReadContext = serde_json::from_value(context.clone()).unwrap();
        assert_eq!(serde_json::to_value(linked).unwrap(), context);
        context["unexpected"] = json!(true);
        assert!(serde_json::from_value::<ReadContext>(context).is_err());
    }

    #[test]
    fn confirmed_resolutions_require_a_version() {
        let mut link = json!({"owner":"daruma","kind":"artifact","id":"a",
            "relation":"self","direction":"outgoing"});
        for resolution in ["current", "stale"] {
            link["resolution"] = json!(resolution);
            link.as_object_mut().unwrap().remove("version");
            assert!(serde_json::from_value::<OwnerLink>(link.clone()).is_err());
            link["version"] = Value::Null;
            assert!(serde_json::from_value::<OwnerLink>(link.clone()).is_err());
            link["version"] = json!("v1");
            let mut parsed: OwnerLink = serde_json::from_value(link.clone()).unwrap();
            parsed.version = None;
            assert!(serde_json::to_value(parsed).is_err());
        }
        link["version"] = Value::Null;
        for resolution in ["unverified", "unavailable"] {
            link["resolution"] = json!(resolution);
            let parsed: OwnerLink = serde_json::from_value(link.clone()).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), link);
        }
        link["resolution"] = json!("denied");
        assert!(serde_json::from_value::<OwnerLink>(link).is_err());
    }
}
