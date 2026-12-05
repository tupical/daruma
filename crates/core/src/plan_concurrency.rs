//! Plan concurrency helpers — NextTaskResolver and parent-cycle detection.
//!
//! `NextTaskResolver` picks the next eligible task for an agent to work on
//! inside a Plan.  `detect_parent_cycle` guards the `parent_plan_id` chain
//! against cycles and excessive nesting depth.

use std::time::Duration;

use daruma_domain::{PlanStatus, Status, Task};
use daruma_shared::{
    time, AgentId, AgentSessionId, CoreError, PlanId, ProjectId, Result, RunId, TaskId, Timestamp,
};
use daruma_storage::{AgentClaimRepo, PlanRepo, RelationRepo, TaskRepo};
use sqlx::SqliteConnection;

use crate::relation_enforcement::list_active_blockers_in;
use crate::repos::PlanRepository;

/// Maximum allowed nesting depth for `parent_plan_id` chains (§3.1 §9).
pub const MAX_PARENT_DEPTH: u32 = 3;

// ── NextTask ──────────────────────────────────────────────────────────────────

/// The result of `NextTaskResolver::next` — the first eligible task in a plan.
pub struct NextTask {
    pub task_id: TaskId,
    pub position: u32,
    /// If a TTL was requested the caller should dispatch `Command::AcquireClaim`
    /// with this `expires_at`.  The resolver does **not** emit commands itself.
    pub claim_expires_at: Option<Timestamp>,
}

/// Counters describe only the prefix visited in this resolver invocation.
#[derive(Default, serde::Serialize)]
pub struct SelectionObservation {
    pub examined: u32,
    pub missing: u32,
    pub terminal_or_inbox: u32,
    pub dependencies: u32,
    pub relations: u32,
    pub other_claim: u32,
    pub sibling_claim: u32,
    pub stopped_at_candidate: bool,
    pub plan_active: bool,
}

// ── NextTaskResolver ──────────────────────────────────────────────────────────

/// Stateless resolver: given a plan and optional claim TTL, returns the first
/// task an agent should execute.
///
/// Algorithm:
/// 1. Load plan → status must be `Active`, else return `None`.
/// 2. List `plan_tasks` ordered by `position`.
/// 3. Skip terminal tasks (`Done` or `Cancelled`) and `Inbox` tasks: inbox
///    means "awaiting the owner's triage/decision", not "ready for an agent".
///    Without this the first inbox task by position is handed out on every
///    drain and hides every ready `todo` task after it.
/// 4. Skip tasks whose `depends_on` contains any non-Done task.
/// 5. Skip tasks with an active cross-task `Blocks` blocker (same
///    semantics as `can_start`) — without this, two agents can grab
///    tasks that block each other.
/// 6. Skip tasks already claimed by a *different* agent (claim-aware), and,
///    when the caller names a session, tasks held by the same agent's other
///    live session.
/// 7. Return the first survivor + (optionally) compute `claim_expires_at`.
pub struct NextTaskResolver<'a> {
    pub plans: &'a dyn PlanRepository,
    pub tasks: &'a TaskRepo,
    pub claims: &'a AgentClaimRepo,
    /// Cross-task `Blocks` relations. `None` only in legacy/unit contexts;
    /// production call sites must pass the relation repo so the resolver
    /// honors blockers that live outside `plan_tasks.depends_on`.
    pub relations: Option<&'a RelationRepo>,
}

/// The task the caller observed and its authenticated project scope.
#[derive(Clone, Copy)]
pub struct ExpectedTask<'a> {
    pub id: TaskId,
    pub allowed_projects: Option<&'a [ProjectId]>,
}

pub enum DrainCandidate<'a> {
    Resolved(NextTask),
    Expected(ExpectedTask<'a>),
}

pub fn selection_changed() -> CoreError {
    CoreError::coded_conflict(
        "selection_changed",
        "The expected task is no longer next. Refresh plan readiness.",
    )
}

impl NextTaskResolver<'_> {
    pub async fn next(
        &self,
        plan_id: PlanId,
        run_id: RunId,
        agent_id: AgentId,
        claim_ttl: Option<Duration>,
    ) -> Result<Option<NextTask>> {
        self.next_for_session(plan_id, run_id, agent_id, claim_ttl, None)
            .await
    }

    pub async fn next_for_session(
        &self,
        plan_id: PlanId,
        _run_id: RunId,
        agent_id: AgentId,
        claim_ttl: Option<Duration>,
        session_id: Option<AgentSessionId>,
    ) -> Result<Option<NextTask>> {
        Ok(self
            .observe_for_session(plan_id, _run_id, agent_id, claim_ttl, session_id)
            .await?
            .0)
    }

    /// The candidate and explanation are produced by the same resolver pass.
    pub async fn observe_for_session(
        &self,
        plan_id: PlanId,
        _run_id: RunId,
        agent_id: AgentId,
        claim_ttl: Option<Duration>,
        session_id: Option<AgentSessionId>,
    ) -> Result<(Option<NextTask>, SelectionObservation)> {
        self.observe(plan_id, agent_id, claim_ttl, session_id, None)
            .await
    }

    pub(crate) async fn expected_on(
        &self,
        conn: &mut SqliteConnection,
        plan_id: PlanId,
        agent_id: AgentId,
        session_id: Option<AgentSessionId>,
        expected: ExpectedTask<'_>,
    ) -> Result<NextTask> {
        let (next, _) = self
            .observe(
                plan_id,
                agent_id,
                None,
                session_id,
                Some((&mut *conn, expected)),
            )
            .await?;
        let next = next
            .filter(|next| next.task_id == expected.id)
            .ok_or_else(selection_changed)?;
        // An exact selection consumes an unclaimed task, even for the same bearer.
        if AgentClaimRepo::get_active_for_task_on(conn, next.task_id)
            .await?
            .is_some()
        {
            return Err(selection_changed());
        }
        Ok(next)
    }

    async fn observe(
        &self,
        plan_id: PlanId,
        agent_id: AgentId,
        claim_ttl: Option<Duration>,
        session_id: Option<AgentSessionId>,
        guarded: Option<(&mut SqliteConnection, ExpectedTask<'_>)>,
    ) -> Result<(Option<NextTask>, SelectionObservation)> {
        let (mut conn, expected) = match guarded {
            Some((conn, expected)) => (Some(conn), Some(expected)),
            None => (None, None),
        };
        let allowed_projects = expected.and_then(|expected| expected.allowed_projects);
        let require_scope = |project_id: Option<ProjectId>| {
            if allowed_projects
                .is_some_and(|projects| !project_id.is_some_and(|id| projects.contains(&id)))
            {
                Err(CoreError::forbidden("project access denied"))
            } else {
                Ok(())
            }
        };
        let now = time::now();
        let mut observation = SelectionObservation::default();
        // 1. Plan must be Active
        let plan = match conn.as_deref_mut() {
            Some(conn) => PlanRepo::get_on(conn, plan_id)
                .await?
                .ok_or_else(selection_changed)?,
            None => self
                .plans
                .get(plan_id)
                .await?
                .ok_or_else(|| CoreError::not_found(format!("plan {plan_id}")))?,
        };
        require_scope(Some(plan.project_id))?;

        if plan.status != PlanStatus::Active || (expected.is_some() && plan.archived_at.is_some()) {
            return Ok((None, observation));
        }
        observation.plan_active = true;

        // 2. Ordered task list
        let plan_tasks = match conn.as_deref_mut() {
            Some(conn) => PlanRepo::list_tasks_ordered_on(conn, plan_id).await?,
            None => self.plans.list_plan_tasks_ordered(plan_id).await?,
        };

        // 3+4. Filter
        for pt in &plan_tasks {
            observation.examined += 1;
            // Task must exist
            let task = match self.task_in(pt.task_id, conn.as_deref_mut()).await? {
                Some(t) => t,
                None => {
                    observation.missing += 1;
                    continue;
                }
            };
            require_scope(task.project_id)?;

            // Terminal tasks must never be offered for execution, and inbox
            // tasks still wait for the owner's triage — skip both.
            if task.status.is_terminal() || task.status == Status::Inbox {
                observation.terminal_or_inbox += 1;
                continue;
            }

            // All dependencies must be Done
            let mut deps_ok = true;
            for dep_id in &pt.depends_on {
                match self.task_in(*dep_id, conn.as_deref_mut()).await? {
                    Some(dep) if dep.status == Status::Done => require_scope(dep.project_id)?,
                    _ => {
                        deps_ok = false;
                        break;
                    }
                }
            }
            if !deps_ok {
                observation.dependencies += 1;
                continue;
            }

            // 5. Cross-task Blocks relations must be satisfied too (matches
            //    can_start): a candidate with a live blocker is not ready,
            //    even when its plan-level depends_on list is clear.
            if let Some(relations) = self.relations {
                if !list_active_blockers_in(relations, self.tasks, pt.task_id, conn.as_deref_mut())
                    .await?
                    .is_empty()
                {
                    observation.relations += 1;
                    continue;
                }
            }

            // 6. Skip tasks already claimed by a different agent so concurrent
            //    resolvers don't all return the same task.
            let other_claim = match conn.as_deref_mut() {
                Some(conn) => {
                    AgentClaimRepo::is_claimed_by_other_on(conn, pt.task_id, agent_id, now).await?
                }
                None => {
                    self.claims
                        .is_claimed_by_other(pt.task_id, agent_id)
                        .await?
                }
            };
            if other_claim.is_some() {
                observation.other_claim += 1;
                continue;
            }
            if let Some(session_id) = session_id {
                let sibling_claim = match conn.as_deref_mut() {
                    Some(conn) => {
                        AgentClaimRepo::is_claimed_by_sibling_session_on(
                            conn, pt.task_id, agent_id, session_id, now,
                        )
                        .await?
                    }
                    None => {
                        self.claims
                            .is_claimed_by_sibling_session(pt.task_id, agent_id, session_id)
                            .await?
                    }
                };
                if sibling_claim {
                    observation.sibling_claim += 1;
                    continue;
                }
            }

            // 7. Found candidate — compute optional claim expiry
            let claim_expires_at = claim_ttl.map(|ttl| {
                let secs = ttl.as_secs().min(i64::MAX as u64) as i64;
                time::now() + chrono::Duration::seconds(secs)
            });

            observation.stopped_at_candidate = true;
            return Ok((
                Some(NextTask {
                    task_id: pt.task_id,
                    position: pt.position,
                    claim_expires_at,
                }),
                observation,
            ));
        }

        Ok((None, observation))
    }

    async fn task_in(
        &self,
        id: TaskId,
        conn: Option<&mut SqliteConnection>,
    ) -> Result<Option<Task>> {
        match conn {
            Some(conn) => TaskRepo::get_on(conn, id).await,
            None => self.tasks.get(id).await,
        }
    }
}

// ── detect_parent_cycle ───────────────────────────────────────────────────────

/// Check that setting `candidate_parent` as the `parent_plan_id` of `plan_id`
/// would not create a cycle or exceed [`MAX_PARENT_DEPTH`].
///
/// Returns `Err(CoreError::Validation("cycle_detected"))` when:
/// - `candidate_parent == plan_id` (self-reference), or
/// - Walking upward from `candidate_parent` encounters `plan_id`, or
/// - The upward chain exceeds `MAX_PARENT_DEPTH` hops.
pub async fn detect_parent_cycle(
    plans: &dyn PlanRepository,
    plan_id: PlanId,
    candidate_parent: PlanId,
) -> Result<()> {
    // Immediate self-reference
    if candidate_parent == plan_id {
        return Err(CoreError::validation("cycle_detected"));
    }

    let mut current = candidate_parent;
    let mut hops = 0u32;

    loop {
        hops += 1;
        if hops > MAX_PARENT_DEPTH {
            return Err(CoreError::validation("cycle_detected"));
        }

        let plan = match plans.get(current).await? {
            Some(p) => p,
            None => break, // reached a non-existent ancestor → no cycle, within depth
        };

        match plan.parent_plan_id {
            None => break, // reached root → no cycle
            Some(parent) => {
                if parent == plan_id {
                    return Err(CoreError::validation("cycle_detected"));
                }
                current = parent;
            }
        }
    }

    Ok(())
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repos::PlanRepository;
    use async_trait::async_trait;
    use daruma_domain::{Plan, PlanStatus as PS, PlanTask};
    use daruma_events::EventEnvelope;
    use daruma_shared::{time, ProjectId};
    use std::{collections::HashMap, sync::Mutex};

    // ── Minimal stub ──────────────────────────────────────────────────────────

    #[derive(Default)]
    struct MemPlanRepo {
        plans: Mutex<HashMap<PlanId, Plan>>,
        tasks: Mutex<HashMap<PlanId, Vec<PlanTask>>>,
    }

    impl MemPlanRepo {
        fn insert(&self, plan: Plan) {
            self.plans.lock().unwrap().insert(plan.id, plan);
        }
    }

    #[async_trait]
    impl PlanRepository for MemPlanRepo {
        async fn list_children(&self, parent: PlanId) -> daruma_shared::Result<Vec<Plan>> {
            Ok(self
                .plans
                .lock()
                .unwrap()
                .values()
                .filter(|plan| plan.parent_plan_id == Some(parent))
                .cloned()
                .collect())
        }

        async fn get(&self, id: PlanId) -> Result<Option<Plan>> {
            Ok(self.plans.lock().unwrap().get(&id).cloned())
        }

        async fn list_plan_tasks_ordered(&self, plan_id: PlanId) -> Result<Vec<PlanTask>> {
            let mut v = self
                .tasks
                .lock()
                .unwrap()
                .get(&plan_id)
                .cloned()
                .unwrap_or_default();
            v.sort_by_key(|t| t.position);
            Ok(v)
        }

        async fn get_source(
            &self,
            _source_ref: &str,
        ) -> daruma_shared::Result<Option<daruma_domain::SourceNode>> {
            Ok(None)
        }

        async fn source_descendants(
            &self,
            source_ref: &str,
        ) -> daruma_shared::Result<(Vec<String>, usize)> {
            Ok((vec![source_ref.to_string()], 0))
        }

        async fn earliest_by_source_ref(
            &self,
            project_id: daruma_shared::ProjectId,
            source_ref: &str,
        ) -> daruma_shared::Result<Option<PlanId>> {
            Ok(self
                .plans
                .lock()
                .unwrap()
                .values()
                .filter(|p| {
                    p.project_id == project_id
                        && p.archived_at.is_none()
                        && p.source_ref.as_deref() == Some(source_ref)
                })
                .min_by_key(|p| (p.created_at, p.id.to_string()))
                .map(|p| p.id))
        }

        async fn list_plans_for_task(&self, _task_id: TaskId) -> Result<Vec<PlanId>> {
            Ok(vec![])
        }

        async fn apply_event(&self, _env: &EventEnvelope) -> Result<()> {
            Ok(())
        }
    }

    fn plan(id: PlanId, parent: Option<PlanId>, status: PS) -> Plan {
        let now = time::now();
        Plan {
            id,
            project_id: ProjectId::new(),
            parent_plan_id: parent,
            title: "t".into(),
            description: String::new(),
            goal: String::new(),
            success_criteria: vec![],
            status,
            owner: daruma_domain::Actor::user(),
            created_at: now,
            updated_at: now,
            archived_at: None,
            source_brief: None,
            source_ref: None,
        }
    }

    // ── detect_parent_cycle ───────────────────────────────────────────────────

    #[tokio::test]
    async fn no_cycle_flat_parent() {
        let repo = MemPlanRepo::default();
        let parent_id = PlanId::new();
        repo.insert(plan(parent_id, None, PS::Active));
        let new_id = PlanId::new();
        assert!(detect_parent_cycle(&repo, new_id, parent_id).await.is_ok());
    }

    #[tokio::test]
    async fn self_reference_is_cycle() {
        let repo = MemPlanRepo::default();
        let id = PlanId::new();
        let err = detect_parent_cycle(&repo, id, id).await.unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)));
    }

    #[tokio::test]
    async fn depth_at_max_is_ok() {
        // A → B → C  (MAX_PARENT_DEPTH = 3, new plan D → C is depth 3 = ok)
        let repo = MemPlanRepo::default();
        let a = PlanId::new();
        let b = PlanId::new();
        let c = PlanId::new();
        repo.insert(plan(a, None, PS::Active));
        repo.insert(plan(b, Some(a), PS::Active));
        repo.insert(plan(c, Some(b), PS::Active));
        let d = PlanId::new();
        assert!(detect_parent_cycle(&repo, d, c).await.is_ok());
    }

    #[tokio::test]
    async fn depth_exceeding_max_is_error() {
        // A → B → C → D, new plan E → D would exceed depth
        let repo = MemPlanRepo::default();
        let a = PlanId::new();
        let b = PlanId::new();
        let c = PlanId::new();
        let d = PlanId::new();
        repo.insert(plan(a, None, PS::Active));
        repo.insert(plan(b, Some(a), PS::Active));
        repo.insert(plan(c, Some(b), PS::Active));
        repo.insert(plan(d, Some(c), PS::Active));
        let e = PlanId::new();
        let err = detect_parent_cycle(&repo, e, d).await.unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)));
    }

    #[tokio::test]
    async fn traversal_cycle_detected() {
        // A (parent=B), B (parent=C), try: set C.parent = A
        let repo = MemPlanRepo::default();
        let a = PlanId::new();
        let b = PlanId::new();
        let c = PlanId::new();
        repo.insert(plan(a, Some(b), PS::Active));
        repo.insert(plan(b, Some(c), PS::Active));
        // c currently has no parent — setting c.parent = a would complete a cycle
        // detect_parent_cycle(repo, c, a): from a → parent=b → parent=c == plan_id → error
        let err = detect_parent_cycle(&repo, c, a).await.unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)));
    }

    // ── NextTaskResolver ──────────────────────────────────────────────────────

    struct ResolverFixture {
        plans: MemPlanRepo,
        tasks: TaskRepo,
        claims: AgentClaimRepo,
        plan_id: PlanId,
    }

    impl ResolverFixture {
        /// Active plan whose members carry `statuses` in position order.
        async fn new(statuses: &[Status]) -> (Self, Vec<TaskId>) {
            let db = daruma_storage::Db::memory().await.unwrap();
            db.migrate().await.unwrap();
            let pool = db.pool().clone();
            let tasks = TaskRepo::new(pool.clone());
            let claims = AgentClaimRepo::new(pool);
            let plans = MemPlanRepo::default();
            let plan_id = PlanId::new();
            plans.insert(plan(plan_id, None, PS::Active));

            let mut ids = Vec::new();
            let mut members = Vec::new();
            for (position, status) in statuses.iter().enumerate() {
                let task_id = TaskId::new();
                let mut new_task = daruma_domain::NewTask::new(format!("task {position}"));
                new_task.id = Some(task_id);
                new_task.status = Some(*status);
                tasks
                    .apply_event(&EventEnvelope::new(
                        daruma_domain::Actor::user(),
                        daruma_events::Event::TaskCreated { task: new_task },
                    ))
                    .await
                    .unwrap();
                members.push(PlanTask {
                    plan_id,
                    task_id,
                    position: position as u32,
                    depends_on: vec![],
                });
                ids.push(task_id);
            }
            plans.tasks.lock().unwrap().insert(plan_id, members);

            (
                Self {
                    plans,
                    tasks,
                    claims,
                    plan_id,
                },
                ids,
            )
        }

        async fn next(&self) -> Option<TaskId> {
            NextTaskResolver {
                plans: &self.plans,
                tasks: &self.tasks,
                claims: &self.claims,
                relations: None,
            }
            .next(self.plan_id, RunId::new(), AgentId::new(), None)
            .await
            .unwrap()
            .map(|next| next.task_id)
        }
    }

    #[tokio::test]
    async fn resolver_skips_inbox_and_returns_next_todo() {
        // An inbox task first by position waits for the owner's triage; it
        // must not hide the ready todo task behind it.
        let (fx, ids) = ResolverFixture::new(&[Status::Inbox, Status::Todo]).await;
        assert_eq!(fx.next().await, Some(ids[1]));
    }

    #[tokio::test]
    async fn resolver_returns_none_for_inbox_only_plan() {
        let (fx, _) = ResolverFixture::new(&[Status::Inbox]).await;
        assert_eq!(fx.next().await, None);
    }

    #[tokio::test]
    async fn resolver_skips_terminal_and_inbox_together() {
        let (fx, ids) =
            ResolverFixture::new(&[Status::Done, Status::Inbox, Status::Cancelled, Status::Todo])
                .await;
        assert_eq!(fx.next().await, Some(ids[3]));
    }
}
