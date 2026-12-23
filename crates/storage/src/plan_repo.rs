//! Plan projection repository — materialises plan/plan-task events into the
//! `plans` and `plan_tasks` SQLite tables.

use crate::parse_ts;
use daruma_domain::{
    Actor, Plan, PlanProgress, PlanProgressSummary, PlanStatus, PlanTask, SourceNode,
    SOURCE_CHAIN_MAX,
};
use daruma_events::{Event, EventEnvelope};
use daruma_shared::{CoreError, PlanId, ProjectId, Result, TaskId, Timestamp};
use sqlx::{Row, SqlitePool};

/// Bind the canonical task/plan root, directly accessible projects (JSON null for All),
/// PlanRead, and TaskRelationRead. UNION visits each reachable ID once, even in cycles.
pub const READ_CONTEXT_NODES: &str = "WITH RECURSIVE
    roots(id,project_id) AS (
        SELECT id,project_id FROM tasks WHERE id=?1
        UNION ALL SELECT id,project_id FROM plans WHERE id=?1 AND ?3),
    scoped_roots(id) AS (
        SELECT id FROM roots WHERE json_type(?2)='null' OR project_id IN (SELECT value FROM json_each(?2))),
    edges(a,b,relation) AS (
        SELECT pt.plan_id,pt.task_id,'plan_task' FROM plan_tasks pt JOIN tasks t ON t.id=pt.task_id
        JOIN plans p ON p.id=pt.plan_id WHERE ?3
        UNION ALL SELECT rel.from_task,rel.to_task,rel.kind FROM task_relations rel
        JOIN tasks a ON a.id=rel.from_task JOIN tasks b ON b.id=rel.to_task WHERE ?4 AND rel.kind IN ('blocks','relates_to','duplicates')),
    reachable(id) AS (
        SELECT id FROM scoped_roots
        UNION SELECT b FROM edges JOIN reachable ON a=id
        UNION SELECT a FROM edges JOIN reachable ON b=id)";

/// Read/write access to the `plans` and `plan_tasks` projection tables.
pub struct PlanRepo {
    pub(crate) pool: SqlitePool,
}

impl PlanRepo {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn begin_read(&self) -> Result<sqlx::Transaction<'_, sqlx::Sqlite>> {
        self.pool
            .begin()
            .await
            .map_err(|e| CoreError::storage(e.to_string()))
    }

    // ── plan queries ─────────────────────────────────────────────────────────

    pub async fn get(&self, id: PlanId) -> Result<Option<Plan>> {
        Self::get_on(&self.pool, id).await
    }

    pub async fn get_on<'e>(
        executor: impl sqlx::SqliteExecutor<'e>,
        id: PlanId,
    ) -> Result<Option<Plan>> {
        let row = sqlx::query(
            "SELECT id, project_id, parent_plan_id, title, description, goal, \
             success_criteria_json, status, owner_json, created_at, updated_at, archived_at, source_brief, source_ref \
             FROM plans WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(executor)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        row.as_ref().map(row_to_plan).transpose()
    }

    pub async fn list_by_project(
        &self,
        project_id: ProjectId,
        status_filter: Option<&[PlanStatus]>,
    ) -> Result<Vec<Plan>> {
        let rows = match status_filter {
            None => {
                sqlx::query(
                    "SELECT id, project_id, parent_plan_id, title, description, goal, \
                     success_criteria_json, status, owner_json, created_at, updated_at, archived_at, source_brief, source_ref \
                     FROM plans WHERE project_id = ? ORDER BY created_at ASC",
                )
                .bind(project_id.to_string())
                .fetch_all(&self.pool)
                .await
            }
            Some([]) => {
                return Err(CoreError::validation(
                    "plan status filter must not be empty",
                ));
            }
            Some([single]) => {
                sqlx::query(
                    "SELECT id, project_id, parent_plan_id, title, description, goal, \
                     success_criteria_json, status, owner_json, created_at, updated_at, archived_at, source_brief, source_ref \
                     FROM plans WHERE project_id = ? AND status = ? ORDER BY created_at ASC",
                )
                .bind(project_id.to_string())
                .bind(plan_status_str(*single))
                .fetch_all(&self.pool)
                .await
            }
            Some(many) => {
                let placeholders = std::iter::repeat("?")
                    .take(many.len())
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT id, project_id, parent_plan_id, title, description, goal, \
                     success_criteria_json, status, owner_json, created_at, updated_at, archived_at, source_brief, source_ref \
                     FROM plans WHERE project_id = ? AND status IN ({placeholders}) ORDER BY created_at ASC"
                );
                let mut q = sqlx::query(&sql).bind(project_id.to_string());
                for s in many {
                    q = q.bind(plan_status_str(*s));
                }
                q.fetch_all(&self.pool).await
            }
        }
        .map_err(|e| CoreError::storage(e.to_string()))?;

        rows.iter().map(row_to_plan).collect()
    }

    pub async fn list_all(&self, status_filter: Option<PlanStatus>) -> Result<Vec<Plan>> {
        let rows = match status_filter {
            Some(s) => {
                sqlx::query(
                    "SELECT id, project_id, parent_plan_id, title, description, goal, \
                     success_criteria_json, status, owner_json, created_at, updated_at, archived_at, source_brief, source_ref \
                     FROM plans WHERE status = ? ORDER BY created_at ASC",
                )
                .bind(plan_status_str(s))
                .fetch_all(&self.pool)
                .await
            }
            None => {
                sqlx::query(
                    "SELECT id, project_id, parent_plan_id, title, description, goal, \
                     success_criteria_json, status, owner_json, created_at, updated_at, archived_at, source_brief, source_ref \
                     FROM plans ORDER BY created_at ASC",
                )
                .fetch_all(&self.pool)
                .await
            }
        }
        .map_err(|e| CoreError::storage(e.to_string()))?;

        rows.iter().map(row_to_plan).collect()
    }

    pub async fn list_children(&self, parent_plan_id: PlanId) -> Result<Vec<Plan>> {
        let rows = sqlx::query(
            "SELECT id, project_id, parent_plan_id, title, description, goal, \
             success_criteria_json, status, owner_json, created_at, updated_at, archived_at, source_brief, source_ref \
             FROM plans WHERE parent_plan_id = ? ORDER BY created_at ASC",
        )
        .bind(parent_plan_id.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        rows.iter().map(row_to_plan).collect()
    }

    /// Verify root scope and typed reachability on the connection used to read the target.
    pub async fn context_contains<'e>(
        executor: impl sqlx::SqliteExecutor<'e>,
        auth: &daruma_auth::AuthContext,
        root: &str,
        target: &str,
    ) -> Result<bool> {
        use daruma_auth::Capability;
        if auth.require(Capability::TaskRead).is_err() {
            return Ok(false);
        }
        let sql =
            format!("{READ_CONTEXT_NODES} SELECT EXISTS(SELECT 1 FROM reachable WHERE id=?5)");
        sqlx::query_scalar(&sql)
            .bind(root)
            .bind(Self::root_projects_json(&auth.scope.projects))
            .bind(auth.require(Capability::PlanRead).is_ok())
            .bind(auth.require(Capability::TaskRelationRead).is_ok())
            .bind(target)
            .fetch_one(executor)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))
    }

    /// Stored task-to-plan edges reachable through a directly readable root.
    /// The parameter is a JSON array of canonical project IDs, or JSON null for All.
    pub fn readable_memberships_sql(projects_param: &str) -> String {
        format!(
            "SELECT pt.task_id,pt.plan_id,pt.position FROM plan_tasks pt
            JOIN tasks root ON root.id=pt.task_id WHERE json_type({projects_param})='null'
            OR root.project_id IN (SELECT value FROM json_each({projects_param}))"
        )
    }

    pub fn root_projects_json(scope: &daruma_auth::ProjectFilter) -> String {
        match scope {
            daruma_auth::ProjectFilter::All => "null".into(),
            daruma_auth::ProjectFilter::Only { projects } => {
                serde_json::json!(projects.iter().map(ToString::to_string).collect::<Vec<_>>())
                    .to_string()
            }
        }
    }

    /// Every plan that contains this task, ordered by membership position then
    /// plan creation time. Backed by `idx_plan_tasks_task` (migration 0008),
    /// so the join is bounded even at 10k+ tasks / plan_tasks rows.
    pub async fn list_plans_for_task(&self, task_id: TaskId) -> Result<Vec<Plan>> {
        Self::list_plans_for_task_on(&self.pool, task_id).await
    }

    pub async fn list_plans_for_task_on<'e>(
        executor: impl sqlx::SqliteExecutor<'e>,
        task_id: TaskId,
    ) -> Result<Vec<Plan>> {
        let rows = sqlx::query(
            "SELECT p.id, p.project_id, p.parent_plan_id, p.title, p.description, p.goal, \
             p.success_criteria_json, p.status, p.owner_json, p.created_at, p.updated_at, p.archived_at, p.source_brief, p.source_ref \
             FROM plans p \
             JOIN plan_tasks pt ON pt.plan_id = p.id \
             WHERE pt.task_id = ? \
             ORDER BY pt.position ASC, p.created_at ASC",
        )
        .bind(task_id.to_string())
        .fetch_all(executor)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        rows.iter().map(row_to_plan).collect()
    }

    /// Earliest non-archived plan (by `created_at`, then id) in the project
    /// carrying exactly this normalised `source_ref` — the root a repeated
    /// source attaches to (ADR-0009). Served by `idx_plans_source_ref`.
    pub async fn earliest_by_source_ref(
        &self,
        project_id: ProjectId,
        source_ref: &str,
    ) -> Result<Option<PlanId>> {
        let id: Option<String> = sqlx::query_scalar(
            "SELECT id FROM plans WHERE project_id = ? AND source_ref = ? AND archived_at IS NULL \
             ORDER BY created_at ASC, id ASC LIMIT 1",
        )
        .bind(project_id.to_string())
        .bind(source_ref)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
        id.map(|id| {
            id.parse::<PlanId>()
                .map_err(|e| CoreError::serde(e.to_string()))
        })
        .transpose()
    }

    // ── source chain (ADR-0009) ──────────────────────────────────────────────

    pub async fn get_source(&self, source_ref: &str) -> Result<Option<SourceNode>> {
        sqlx::query(
            "SELECT ref, label, occurred_at, note, upstream_ref, created_at, created_by \
             FROM sources WHERE ref = ?",
        )
        .bind(source_ref)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?
        .as_ref()
        .map(row_to_source)
        .transpose()
    }

    /// The chain from `source_ref` upwards, nearest first, at most
    /// [`SOURCE_CHAIN_MAX`] nodes. Empty when the node is not stored.
    pub async fn source_chain(&self, source_ref: &str) -> Result<Vec<SourceNode>> {
        let mut chains = self.source_chains(&[source_ref.to_string()]).await?;
        Ok(chains.remove(source_ref).unwrap_or_default())
    }

    /// [`Self::source_chain`] for many start refs in one query, keyed by
    /// start ref (refs without a stored node are absent).
    pub async fn source_chains(
        &self,
        source_refs: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<SourceNode>>> {
        let starts =
            serde_json::to_string(source_refs).map_err(|e| CoreError::serde(e.to_string()))?;
        let rows = sqlx::query(
            "WITH RECURSIVE chain(start, ref, depth) AS ( \
               SELECT DISTINCT value, value, 0 FROM json_each(?) \
               UNION ALL \
               SELECT c.start, s.upstream_ref, c.depth + 1 FROM chain c JOIN sources s ON s.ref = c.ref \
               WHERE s.upstream_ref IS NOT NULL AND c.depth + 1 < ? \
             ) \
             SELECT c.start, s.ref, s.label, s.occurred_at, s.note, s.upstream_ref, s.created_at, s.created_by \
             FROM chain c JOIN sources s ON s.ref = c.ref ORDER BY c.start, c.depth",
        )
        .bind(starts)
        .bind(SOURCE_CHAIN_MAX as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
        let mut chains: std::collections::HashMap<String, Vec<SourceNode>> = Default::default();
        for row in &rows {
            let start: String = row
                .try_get("start")
                .map_err(|e| CoreError::storage(e.to_string()))?;
            chains.entry(start).or_default().push(row_to_source(row)?);
        }
        Ok(chains)
    }

    /// Plans (oldest first) whose source chain contains `source_ref`
    /// anywhere — their `source_ref` is the node or one below it — in one
    /// project or all.
    pub async fn list_by_source(
        &self,
        project_id: Option<ProjectId>,
        source_ref: &str,
    ) -> Result<Vec<Plan>> {
        let rows = sqlx::query(
            "WITH RECURSIVE down(ref, depth) AS ( \
               SELECT ?, 0 \
               UNION \
               SELECT s.ref, d.depth + 1 FROM down d JOIN sources s ON s.upstream_ref = d.ref \
               WHERE d.depth + 1 < ? \
             ) \
             SELECT id, project_id, parent_plan_id, title, description, goal, \
             success_criteria_json, status, owner_json, created_at, updated_at, archived_at, source_brief, source_ref \
             FROM plans WHERE source_ref IN (SELECT ref FROM down) \
             AND (? IS NULL OR project_id = ?) ORDER BY created_at ASC",
        )
        .bind(source_ref)
        .bind(SOURCE_CHAIN_MAX as i64)
        .bind(project_id.map(|p| p.to_string()))
        .bind(project_id.map(|p| p.to_string()))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
        rows.iter().map(row_to_plan).collect()
    }

    /// Draft, active or completed non-archived plans in the project that a
    /// new plan may continue (`plan_choice_required`), most recently updated
    /// first: their `source_ref` is one of `chain_refs` (the incoming chain,
    /// nearest up to the top) or lies below `chain_refs[0]`, or one of their
    /// tasks carries `branch` (and `repo`, when given) in its git context.
    /// The age window for completed plans is the caller's.
    pub async fn continuation_candidates(
        &self,
        project_id: ProjectId,
        chain_refs: &[String],
        repo: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Vec<Plan>> {
        let chain =
            serde_json::to_string(chain_refs).map_err(|e| CoreError::serde(e.to_string()))?;
        let rows = sqlx::query(
            "WITH RECURSIVE down(ref, depth) AS ( \
               SELECT value, 0 FROM json_each(?) WHERE key = 0 \
               UNION \
               SELECT s.ref, d.depth + 1 FROM down d JOIN sources s ON s.upstream_ref = d.ref \
               WHERE d.depth + 1 < ? \
             ) \
             SELECT p.id, p.project_id, p.parent_plan_id, p.title, p.description, p.goal, \
             p.success_criteria_json, p.status, p.owner_json, p.created_at, p.updated_at, p.archived_at, p.source_brief, p.source_ref \
             FROM plans p WHERE p.project_id = ? AND p.archived_at IS NULL \
             AND p.status IN ('draft', 'active', 'completed') \
             AND (p.source_ref IN (SELECT value FROM json_each(?)) \
               OR p.source_ref IN (SELECT ref FROM down) \
               OR (? IS NOT NULL AND EXISTS ( \
                 SELECT 1 FROM plan_tasks pt JOIN tasks t ON t.id = pt.task_id \
                 WHERE pt.plan_id = p.id \
                 AND json_extract(t.git_context, '$.branch') = ? \
                 AND (? IS NULL OR json_extract(t.git_context, '$.repo') = ?)))) \
             ORDER BY p.updated_at DESC, p.id DESC",
        )
        .bind(&chain)
        .bind(SOURCE_CHAIN_MAX as i64)
        .bind(project_id.to_string())
        .bind(&chain)
        .bind(branch)
        .bind(branch)
        .bind(repo)
        .bind(repo)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
        rows.iter().map(row_to_plan).collect()
    }

    /// `source_ref` and every node whose chain passes through it, with the
    /// longest distance below it; traversal bounded by [`SOURCE_CHAIN_MAX`].
    pub async fn source_descendants(&self, source_ref: &str) -> Result<(Vec<String>, usize)> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "WITH RECURSIVE down(ref, depth) AS ( \
               SELECT ?, 0 \
               UNION ALL \
               SELECT s.ref, d.depth + 1 FROM down d JOIN sources s ON s.upstream_ref = d.ref \
               WHERE d.depth + 1 < ? \
             ) \
             SELECT ref, MAX(depth) FROM down GROUP BY ref",
        )
        .bind(source_ref)
        .bind(SOURCE_CHAIN_MAX as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
        let depth = rows.iter().map(|(_, d)| *d as usize).max().unwrap_or(0);
        Ok((rows.into_iter().map(|(r, _)| r).collect(), depth))
    }

    // ── plan mutations ───────────────────────────────────────────────────────

    pub async fn insert(&self, plan: &Plan) -> Result<()> {
        self.upsert_plan(plan).await
    }

    pub async fn update_status(&self, plan_id: PlanId, status: PlanStatus) -> Result<()> {
        sqlx::query("UPDATE plans SET status = ?, updated_at = ? WHERE id = ?")
            .bind(plan_status_str(status))
            .bind(daruma_shared::time::now().to_rfc3339())
            .bind(plan_id.to_string())
            .execute(&self.pool)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        Ok(())
    }

    pub async fn archive(&self, plan_id: PlanId, at: Timestamp) -> Result<()> {
        sqlx::query(
            "UPDATE plans SET status = 'abandoned', archived_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(at.to_rfc3339())
        .bind(at.to_rfc3339())
        .bind(plan_id.to_string())
        .execute(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
        Ok(())
    }

    // ── plan_tasks queries ───────────────────────────────────────────────────

    pub async fn list_tasks_ordered(&self, plan_id: PlanId) -> Result<Vec<PlanTask>> {
        Self::list_tasks_ordered_on(&self.pool, plan_id).await
    }

    pub async fn list_tasks_ordered_on<'e>(
        executor: impl sqlx::SqliteExecutor<'e>,
        plan_id: PlanId,
    ) -> Result<Vec<PlanTask>> {
        let rows = sqlx::query(
            "SELECT plan_id, task_id, position, depends_on_json \
             FROM plan_tasks WHERE plan_id = ? ORDER BY position ASC",
        )
        .bind(plan_id.to_string())
        .fetch_all(executor)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        rows.iter().map(row_to_plan_task).collect()
    }

    /// Compute derived progress for a plan — reads from `plan_tasks × tasks`
    /// and child `plans`.
    pub async fn get_progress(&self, plan_id: PlanId) -> Result<PlanProgress> {
        // task counts
        let row = sqlx::query(
            "SELECT COUNT(pt.task_id) AS tasks_total, \
             COALESCE(SUM(CASE WHEN t.status = 'done' THEN 1 ELSE 0 END), 0) AS tasks_done \
             FROM plan_tasks pt LEFT JOIN tasks t ON pt.task_id = t.id \
             WHERE pt.plan_id = ?",
        )
        .bind(plan_id.to_string())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        let tasks_total: i64 = row
            .try_get("tasks_total")
            .map_err(|e| CoreError::storage(e.to_string()))?;
        let tasks_done: i64 = row
            .try_get("tasks_done")
            .map_err(|e| CoreError::storage(e.to_string()))?;

        // sub-plan counts
        let row2 = sqlx::query(
            "SELECT COUNT(*) AS sub_plans_total, \
             COALESCE(SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END), 0) AS sub_plans_done \
             FROM plans WHERE parent_plan_id = ?",
        )
        .bind(plan_id.to_string())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        let sub_plans_total: i64 = row2
            .try_get("sub_plans_total")
            .map_err(|e| CoreError::storage(e.to_string()))?;
        let sub_plans_done: i64 = row2
            .try_get("sub_plans_done")
            .map_err(|e| CoreError::storage(e.to_string()))?;

        let total = (tasks_total + sub_plans_total) as f32;
        let done = (tasks_done + sub_plans_done) as f32;
        let completion_pct = if total > 0.0 {
            (done / total * 100.0).min(100.0)
        } else {
            0.0
        };

        Ok(PlanProgress {
            tasks_total: tasks_total as u32,
            tasks_done: tasks_done as u32,
            sub_plans_total: sub_plans_total as u32,
            sub_plans_done: sub_plans_done as u32,
            completion_pct,
        })
    }

    /// Latest activity that can change this plan's detail/progress response.
    ///
    /// This is one fixed aggregate query: it does not load plan-task rows and
    /// then issue one task read per member. Membership event timestamps remain
    /// in the append-only log, so remove/reorder activity cannot disappear.
    pub async fn latest_activity_at(&self, plan_id: PlanId) -> Result<Option<Timestamp>> {
        let stored_plan_id = plan_id.to_string();
        let event_plan_id = plan_id.as_uuid().to_string();
        let latest: Option<String> = sqlx::query_scalar(
            "SELECT MAX(activity_at) FROM ( \
                 SELECT updated_at AS activity_at FROM plans WHERE id = ? \
                 UNION ALL \
                 SELECT t.updated_at AS activity_at \
                   FROM plan_tasks pt JOIN tasks t ON t.id = pt.task_id \
                  WHERE pt.plan_id = ? \
                 UNION ALL \
                 SELECT updated_at AS activity_at FROM plans WHERE parent_plan_id = ? \
                 UNION ALL \
                 SELECT occurred_at AS activity_at FROM events \
                  WHERE kind IN ('plan_task_added', 'plan_task_removed', \
                                 'plan_task_amended', 'plan_reordered') \
                    AND json_extract(payload_json, '$.plan_id') = ? \
             )",
        )
        .bind(&stored_plan_id)
        .bind(&stored_plan_id)
        .bind(&stored_plan_id)
        .bind(&event_plan_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        latest.as_deref().map(parse_ts).transpose()
    }

    /// Status breakdown for direct plan members — used by executor tooling.
    pub async fn get_progress_summary(&self, plan_id: PlanId) -> Result<PlanProgressSummary> {
        let row = sqlx::query(
            "SELECT COUNT(pt.task_id) AS total, \
             COALESCE(SUM(CASE WHEN t.status = 'done' THEN 1 ELSE 0 END), 0) AS done, \
             COALESCE(SUM(CASE WHEN t.status = 'in_progress' THEN 1 ELSE 0 END), 0) AS in_progress, \
             COALESCE(SUM(CASE WHEN t.status IN ('inbox', 'todo') THEN 1 ELSE 0 END), 0) AS todo \
             FROM plan_tasks pt LEFT JOIN tasks t ON pt.task_id = t.id \
             WHERE pt.plan_id = ?",
        )
        .bind(plan_id.to_string())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        let total: i64 = row
            .try_get("total")
            .map_err(|e| CoreError::storage(e.to_string()))?;
        let done: i64 = row
            .try_get("done")
            .map_err(|e| CoreError::storage(e.to_string()))?;
        let in_progress: i64 = row
            .try_get("in_progress")
            .map_err(|e| CoreError::storage(e.to_string()))?;
        let todo: i64 = row
            .try_get("todo")
            .map_err(|e| CoreError::storage(e.to_string()))?;

        Ok(PlanProgressSummary {
            total: total as u32,
            done: done as u32,
            in_progress: in_progress as u32,
            todo: todo as u32,
            next_ready: None,
        })
    }

    // ── plan_tasks mutations ─────────────────────────────────────────────────

    pub async fn add_task(
        &self,
        plan_id: PlanId,
        task_id: TaskId,
        position: u32,
        depends_on: &[TaskId],
    ) -> Result<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        Self::add_task_tx(&mut tx, plan_id, task_id, position, depends_on).await?;
        tx.commit()
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        Ok(())
    }

    async fn add_task_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        plan_id: PlanId,
        task_id: TaskId,
        position: u32,
        depends_on: &[TaskId],
    ) -> Result<()> {
        let depends_on_json =
            serde_json::to_string(depends_on).map_err(|e| CoreError::serde(e.to_string()))?;
        sqlx::query(
            "INSERT OR REPLACE INTO plan_tasks (plan_id, task_id, position, depends_on_json) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(plan_id.to_string())
        .bind(task_id.to_string())
        .bind(position as i64)
        .bind(depends_on_json)
        .execute(&mut **tx)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        // Plan ownership supplies project scope only while it is unambiguous.
        // A later attachment to a plan in another project must not overwrite
        // an existing value or guess for a still-NULL legacy task.
        sqlx::query(
            "UPDATE tasks \
             SET project_id = (SELECT project_id FROM plans WHERE id = ?) \
             WHERE id = ? AND project_id IS NULL \
               AND 1 = ( \
                   SELECT COUNT(DISTINCT p.project_id) \
                   FROM plan_tasks pt JOIN plans p ON p.id = pt.plan_id \
                   WHERE pt.task_id = ? \
               )",
        )
        .bind(plan_id.to_string())
        .bind(task_id.to_string())
        .bind(task_id.to_string())
        .execute(&mut **tx)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        Ok(())
    }

    pub async fn remove_task(&self, plan_id: PlanId, task_id: TaskId) -> Result<()> {
        sqlx::query("DELETE FROM plan_tasks WHERE plan_id = ? AND task_id = ?")
            .bind(plan_id.to_string())
            .bind(task_id.to_string())
            .execute(&self.pool)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        Ok(())
    }

    /// Replace the full task order. Each task_id in `order` gets its position
    /// updated to its index; tasks not present are left unchanged.
    pub async fn reorder(&self, plan_id: PlanId, order: &[TaskId]) -> Result<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;

        for (pos, task_id) in order.iter().enumerate() {
            sqlx::query("UPDATE plan_tasks SET position = ? WHERE plan_id = ? AND task_id = ?")
                .bind(pos as i64)
                .bind(plan_id.to_string())
                .bind(task_id.to_string())
                .execute(&mut *tx)
                .await
                .map_err(|e| CoreError::storage(e.to_string()))?;
        }

        tx.commit()
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        Ok(())
    }

    // ── ADR-0007 plan-only intake: invariant guard ──────────────────────────
    //
    // ADR-0007 lands the "every task ∈ ≥1 plan" invariant in two halves. The
    // *data guarantee* for all EXISTING tasks is migration 0050 (synthetic
    // wrapper plans). The helpers below are the *storage-level guarded API*
    // form of the invariant for tasks going forward — a get-or-create intake
    // plan, an idempotent attach, and an invariant check. They deliberately do
    // NOT auto-fire inside `apply_event`: this stage keeps the still-existing
    // `CreateTask` path (and the whole command/API layer) behaving exactly as
    // before. Wiring these into the create path (or the `MaterializePlan`
    // command that replaces it) is the next task in the ADR-0007 series
    // ("Уточнённая разбивка" item 2, `core`). Migration and these helpers agree
    // on the same marker + sentinel ids, so they target the same intake plans.

    /// `plans.source_brief` marker identifying a synthetic intake wrapper plan
    /// (ADR-0007 Q2). Kept identical to migration 0050.
    pub const INTAKE_MARKER: &'static str = "daruma:legacy-intake";
    /// Sentinel host project for the global (project-less) intake plan.
    /// Kept identical to migration 0050.
    pub const GLOBAL_INTAKE_PROJECT_ID: &'static str = "prj_00000000-0000-7000-8000-0000000da0a1";
    /// Sentinel global intake plan. Kept identical to migration 0050.
    pub const GLOBAL_INTAKE_PLAN_ID: &'static str = "pln_00000000-0000-7000-8000-0000000da0a2";

    /// Get-or-create the synthetic intake plan for `project_id`
    /// (`None` = the global, project-less bucket). Idempotent: an existing
    /// intake plan (matched by [`INTAKE_MARKER`](Self::INTAKE_MARKER)) is
    /// returned rather than duplicated.
    pub async fn ensure_intake_plan(&self, project_id: Option<ProjectId>) -> Result<PlanId> {
        match project_id {
            None => {
                // Global bucket: fixed sentinel project + plan. `plans.project_id`
                // is NOT NULL, so the global plan needs a host project row.
                let now = daruma_shared::time::now().to_rfc3339();
                sqlx::query(
                    "INSERT OR IGNORE INTO projects \
                     (id, title, description, created_at, updated_at, slug, tenant_id, triage_enabled) \
                     VALUES (?, ?, '', ?, ?, ?, ?, 0)",
                )
                .bind(Self::GLOBAL_INTAKE_PROJECT_ID)
                .bind("(legacy global intake)")
                .bind(&now)
                .bind(&now)
                .bind("p-legacy-global-intake")
                .bind(daruma_domain::DEFAULT_TENANT_ID)
                .execute(&self.pool)
                .await
                .map_err(|e| CoreError::storage(e.to_string()))?;

                let plan_id = Self::GLOBAL_INTAKE_PLAN_ID
                    .parse::<PlanId>()
                    .map_err(|e| CoreError::serde(e.to_string()))?;
                let project = Self::GLOBAL_INTAKE_PROJECT_ID
                    .parse::<ProjectId>()
                    .map_err(|e| CoreError::serde(e.to_string()))?;
                if self.get(plan_id).await?.is_none() {
                    self.upsert_plan(&self.intake_plan(plan_id, project, "Legacy global intake"))
                        .await?;
                }
                Ok(plan_id)
            }
            Some(pid) => {
                if let Some(existing) = sqlx::query(
                    "SELECT id FROM plans WHERE project_id = ? AND source_brief = ? \
                     ORDER BY created_at ASC LIMIT 1",
                )
                .bind(pid.to_string())
                .bind(Self::INTAKE_MARKER)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| CoreError::storage(e.to_string()))?
                {
                    let id: String = existing
                        .try_get("id")
                        .map_err(|e| CoreError::storage(e.to_string()))?;
                    return id
                        .parse::<PlanId>()
                        .map_err(|e| CoreError::serde(e.to_string()));
                }
                let plan_id = PlanId::new();
                self.upsert_plan(&self.intake_plan(plan_id, pid, "Legacy intake"))
                    .await?;
                Ok(plan_id)
            }
        }
    }

    /// Attach a task to its project's intake plan so the ADR-0007 invariant
    /// (task ∈ ≥1 plan) holds. Idempotent and a no-op when the task already
    /// belongs to any plan — in that case the task's existing plan is returned
    /// untouched. Returns the plan the task ends up a member of.
    pub async fn attach_task_to_intake(
        &self,
        task_id: TaskId,
        project_id: Option<ProjectId>,
    ) -> Result<PlanId> {
        if let Some(row) = sqlx::query("SELECT plan_id FROM plan_tasks WHERE task_id = ? LIMIT 1")
            .bind(task_id.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?
        {
            let existing: String = row
                .try_get("plan_id")
                .map_err(|e| CoreError::storage(e.to_string()))?;
            return existing
                .parse::<PlanId>()
                .map_err(|e| CoreError::serde(e.to_string()));
        }

        let plan_id = self.ensure_intake_plan(project_id).await?;
        let position: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM plan_tasks WHERE plan_id = ?")
            .bind(plan_id.to_string())
            .fetch_one(&self.pool)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        self.add_task(plan_id, task_id, position as u32, &[])
            .await?;
        Ok(plan_id)
    }

    /// Invariant check (ADR-0007): task ids that belong to no plan. An empty
    /// result means the invariant "every task ∈ ≥1 plan" holds.
    pub async fn planless_task_ids(&self) -> Result<Vec<TaskId>> {
        let rows = sqlx::query(
            "SELECT id FROM tasks t \
             WHERE NOT EXISTS (SELECT 1 FROM plan_tasks pt WHERE pt.task_id = t.id) \
             ORDER BY created_at ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
        rows.iter()
            .map(|r| {
                let id: String = r
                    .try_get("id")
                    .map_err(|e| CoreError::storage(e.to_string()))?;
                id.parse::<TaskId>()
                    .map_err(|e| CoreError::serde(e.to_string()))
            })
            .collect()
    }

    /// Build a synthetic intake [`Plan`] carrying the [`INTAKE_MARKER`](Self::INTAKE_MARKER).
    /// Matches the row shape migration 0050 inserts.
    fn intake_plan(&self, id: PlanId, project_id: ProjectId, title: &str) -> Plan {
        let now = daruma_shared::time::now();
        Plan {
            id,
            project_id,
            parent_plan_id: None,
            title: title.to_string(),
            description: String::new(),
            goal: "legacy intake migration".to_string(),
            success_criteria: Vec::new(),
            status: PlanStatus::Draft,
            owner: Actor::user(),
            created_at: now,
            updated_at: now,
            archived_at: None,
            source_brief: Some(Self::INTAKE_MARKER.to_string()),
            source_ref: None,
        }
    }

    // ── event application ────────────────────────────────────────────────────

    pub async fn apply_event(&self, envelope: &EventEnvelope) -> Result<()> {
        let occurred_at = envelope.occurred_at;

        match &envelope.payload {
            Event::PlanCreated { .. }
            | Event::PlanStatusChanged { .. }
            | Event::PlanTaskAdded { .. }
            | Event::SourceUpserted { .. }
            | Event::PlanSourceSet { .. } => {
                let mut tx = self
                    .pool
                    .begin()
                    .await
                    .map_err(|e| CoreError::storage(e.to_string()))?;
                Self::apply_materialize_tx(&mut tx, envelope).await?;
                tx.commit()
                    .await
                    .map_err(|e| CoreError::storage(e.to_string()))?;
            }
            Event::PlanUpdated { plan_id, patch } => {
                if let Some(mut plan) = self.get(*plan_id).await? {
                    let former_parent = plan.parent_plan_id;
                    patch.clone().apply(&mut plan);
                    if former_parent != plan.parent_plan_id {
                        if let Some(former_parent) = former_parent {
                            let occurred_at = occurred_at.to_rfc3339();
                            sqlx::query(
                                "UPDATE plans \
                                 SET updated_at = CASE WHEN updated_at < ? THEN ? ELSE updated_at END \
                                 WHERE id = ?",
                            )
                            .bind(&occurred_at)
                            .bind(&occurred_at)
                            .bind(former_parent.to_string())
                            .execute(&self.pool)
                            .await
                            .map_err(|e| CoreError::storage(e.to_string()))?;
                        }
                    }
                    self.upsert_plan(&plan).await?;
                }
            }

            Event::PlanGoalChanged { plan_id, to, .. } => {
                sqlx::query("UPDATE plans SET goal = ?, updated_at = ? WHERE id = ?")
                    .bind(to)
                    .bind(occurred_at.to_rfc3339())
                    .bind(plan_id.to_string())
                    .execute(&self.pool)
                    .await
                    .map_err(|e| CoreError::storage(e.to_string()))?;
            }

            Event::PlanTaskRemoved { plan_id, task_id } => {
                self.remove_task(*plan_id, *task_id).await?;
            }

            Event::PlanReordered { plan_id, order } => {
                self.reorder(*plan_id, order).await?;
            }

            Event::PlanArchived { plan_id, at } => {
                self.archive(*plan_id, *at).await?;
            }

            Event::PlanDeleted { plan_id, at } => {
                let mut tx = self
                    .pool
                    .begin()
                    .await
                    .map_err(|e| CoreError::storage(e.to_string()))?;
                let at = at.to_rfc3339();
                sqlx::query(
                    "UPDATE plans \
                     SET updated_at = CASE WHEN updated_at < ? THEN ? ELSE updated_at END \
                     WHERE id = (SELECT parent_plan_id FROM plans WHERE id = ?)",
                )
                .bind(&at)
                .bind(&at)
                .bind(plan_id.to_string())
                .execute(&mut *tx)
                .await
                .map_err(|e| CoreError::storage(e.to_string()))?;
                sqlx::query("DELETE FROM plan_tasks WHERE plan_id = ?")
                    .bind(plan_id.to_string())
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| CoreError::storage(e.to_string()))?;
                sqlx::query("DELETE FROM plans WHERE id = ?")
                    .bind(plan_id.to_string())
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| CoreError::storage(e.to_string()))?;
                tx.commit()
                    .await
                    .map_err(|e| CoreError::storage(e.to_string()))?;
            }

            _ => {}
        }

        Ok(())
    }

    pub async fn apply_materialize_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        envelope: &EventEnvelope,
    ) -> Result<()> {
        let occurred_at = envelope.occurred_at;
        match &envelope.payload {
            Event::PlanCreated { plan } => {
                Self::upsert_plan_on(&mut **tx, plan).await?;
            }

            Event::PlanStatusChanged { plan_id, to, .. } => {
                sqlx::query("UPDATE plans SET status = ?, updated_at = ? WHERE id = ?")
                    .bind(plan_status_str(*to))
                    .bind(occurred_at.to_rfc3339())
                    .bind(plan_id.to_string())
                    .execute(&mut **tx)
                    .await
                    .map_err(|e| CoreError::storage(e.to_string()))?;
            }

            Event::PlanTaskAdded {
                plan_id,
                task_id,
                position,
                depends_on,
            } => {
                Self::add_task_tx(tx, *plan_id, *task_id, *position, depends_on).await?;
            }

            // Fill-only: a replayed or repeated upsert never overwrites a
            // set field (the handler already refused conflicting links).
            Event::SourceUpserted { source } => {
                let created_by = source
                    .created_by
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|e| CoreError::serde(e.to_string()))?;
                sqlx::query(
                    "INSERT INTO sources \
                     (ref, label, occurred_at, note, upstream_ref, created_at, created_by) \
                     VALUES (?, ?, ?, ?, ?, ?, ?) \
                     ON CONFLICT(ref) DO UPDATE SET \
                       label = COALESCE(sources.label, excluded.label), \
                       occurred_at = COALESCE(sources.occurred_at, excluded.occurred_at), \
                       note = COALESCE(sources.note, excluded.note), \
                       upstream_ref = COALESCE(sources.upstream_ref, excluded.upstream_ref)",
                )
                .bind(&source.source_ref)
                .bind(&source.label)
                .bind(&source.occurred_at)
                .bind(&source.note)
                .bind(&source.upstream_ref)
                .bind(source.created_at.to_rfc3339())
                .bind(created_by)
                .execute(&mut **tx)
                .await
                .map_err(|e| CoreError::storage(e.to_string()))?;
            }

            Event::PlanSourceSet {
                plan_id,
                source_ref,
                at,
            } => {
                sqlx::query(
                    "UPDATE plans SET source_ref = ?, updated_at = ? \
                     WHERE id = ? AND source_ref IS NULL",
                )
                .bind(source_ref)
                .bind(at.to_rfc3339())
                .bind(plan_id.to_string())
                .execute(&mut **tx)
                .await
                .map_err(|e| CoreError::storage(e.to_string()))?;
            }

            _ => {}
        }
        Ok(())
    }

    // ── private helpers ──────────────────────────────────────────────────────

    async fn upsert_plan(&self, plan: &Plan) -> Result<()> {
        Self::upsert_plan_on(&self.pool, plan).await
    }

    async fn upsert_plan_on<'e>(
        executor: impl sqlx::SqliteExecutor<'e>,
        plan: &Plan,
    ) -> Result<()> {
        let owner_json =
            serde_json::to_string(&plan.owner).map_err(|e| CoreError::serde(e.to_string()))?;
        let sc_json = serde_json::to_string(&plan.success_criteria)
            .map_err(|e| CoreError::serde(e.to_string()))?;
        let parent_plan_id = plan.parent_plan_id.map(|p| p.to_string());
        let archived_at = plan.archived_at.map(|t| t.to_rfc3339());

        sqlx::query(
            "INSERT OR REPLACE INTO plans \
             (id, project_id, parent_plan_id, title, description, goal, \
              success_criteria_json, status, owner_json, created_at, updated_at, archived_at, source_brief, source_ref) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(plan.id.to_string())
        .bind(plan.project_id.to_string())
        .bind(parent_plan_id)
        .bind(&plan.title)
        .bind(&plan.description)
        .bind(&plan.goal)
        .bind(sc_json)
        .bind(plan_status_str(plan.status))
        .bind(owner_json)
        .bind(plan.created_at.to_rfc3339())
        .bind(plan.updated_at.to_rfc3339())
        .bind(archived_at)
        .bind(plan.source_brief.clone())
        .bind(plan.source_ref.clone())
        .execute(executor)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        Ok(())
    }
}

// ── row mapping ───────────────────────────────────────────────────────────────

fn row_to_source(row: &sqlx::sqlite::SqliteRow) -> Result<SourceNode> {
    let get = |col: &str| -> Result<Option<String>> {
        row.try_get(col)
            .map_err(|e| CoreError::storage(e.to_string()))
    };
    let created_at = get("created_at")?.unwrap_or_default();
    Ok(SourceNode {
        source_ref: get("ref")?.unwrap_or_default(),
        label: get("label")?,
        occurred_at: get("occurred_at")?,
        note: get("note")?,
        upstream_ref: get("upstream_ref")?,
        created_at: parse_ts(&created_at)?,
        created_by: get("created_by")?
            .map(|json| serde_json::from_str(&json))
            .transpose()
            .map_err(|e| CoreError::serde(e.to_string()))?,
    })
}

fn row_to_plan(row: &sqlx::sqlite::SqliteRow) -> Result<Plan> {
    let id: String = row
        .try_get("id")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let project_id: String = row
        .try_get("project_id")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let parent_plan_id: Option<String> = row
        .try_get("parent_plan_id")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let title: String = row
        .try_get("title")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let description: String = row
        .try_get("description")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let goal: String = row
        .try_get("goal")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let sc_json: String = row
        .try_get("success_criteria_json")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let status_s: String = row
        .try_get("status")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let owner_json: String = row
        .try_get("owner_json")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let created_at_s: String = row
        .try_get("created_at")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let updated_at_s: String = row
        .try_get("updated_at")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let archived_at_s: Option<String> = row
        .try_get("archived_at")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let source_brief: Option<String> = row
        .try_get("source_brief")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let source_ref: Option<String> = row
        .try_get("source_ref")
        .map_err(|e| CoreError::storage(e.to_string()))?;

    Ok(Plan {
        id: id
            .parse::<PlanId>()
            .map_err(|e| CoreError::serde(e.to_string()))?,
        project_id: project_id
            .parse::<ProjectId>()
            .map_err(|e| CoreError::serde(e.to_string()))?,
        parent_plan_id: parent_plan_id
            .map(|s| {
                s.parse::<PlanId>()
                    .map_err(|e| CoreError::serde(e.to_string()))
            })
            .transpose()?,
        title,
        description,
        goal,
        success_criteria: serde_json::from_str(&sc_json)
            .map_err(|e| CoreError::serde(e.to_string()))?,
        status: parse_plan_status(&status_s)?,
        owner: serde_json::from_str(&owner_json).map_err(|e| CoreError::serde(e.to_string()))?,
        created_at: parse_ts(&created_at_s)?,
        updated_at: parse_ts(&updated_at_s)?,
        archived_at: archived_at_s.map(|s| parse_ts(&s)).transpose()?,
        source_brief,
        source_ref,
    })
}

fn row_to_plan_task(row: &sqlx::sqlite::SqliteRow) -> Result<PlanTask> {
    let plan_id: String = row
        .try_get("plan_id")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let task_id: String = row
        .try_get("task_id")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let position: i64 = row
        .try_get("position")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let depends_on_json: String = row
        .try_get("depends_on_json")
        .map_err(|e| CoreError::storage(e.to_string()))?;

    let depends_on: Vec<TaskId> =
        serde_json::from_str(&depends_on_json).map_err(|e| CoreError::serde(e.to_string()))?;

    Ok(PlanTask {
        plan_id: plan_id
            .parse::<PlanId>()
            .map_err(|e| CoreError::serde(e.to_string()))?,
        task_id: task_id
            .parse::<TaskId>()
            .map_err(|e| CoreError::serde(e.to_string()))?,
        position: position as u32,
        depends_on,
    })
}

fn plan_status_str(s: PlanStatus) -> &'static str {
    match s {
        PlanStatus::Draft => "draft",
        PlanStatus::Active => "active",
        PlanStatus::Completed => "completed",
        PlanStatus::Abandoned => "abandoned",
    }
}

fn parse_plan_status(s: &str) -> Result<PlanStatus> {
    match s {
        "draft" => Ok(PlanStatus::Draft),
        "active" => Ok(PlanStatus::Active),
        "completed" => Ok(PlanStatus::Completed),
        "abandoned" => Ok(PlanStatus::Abandoned),
        other => Err(CoreError::serde(format!("unknown plan status: {other}"))),
    }
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Db;
    use daruma_domain::Actor;
    use daruma_events::{Event, EventEnvelope};
    use daruma_shared::{time, PlanId, ProjectId, TaskId};

    async fn make_repo() -> (Db, PlanRepo) {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = PlanRepo::new(db.pool().clone());
        (db, repo)
    }

    fn make_plan(id: PlanId, project_id: ProjectId) -> Plan {
        let now = time::now();
        Plan {
            id,
            project_id,
            parent_plan_id: None,
            title: "Test plan".to_string(),
            description: "desc".to_string(),
            goal: "goal".to_string(),
            success_criteria: vec!["c1".to_string()],
            status: PlanStatus::Draft,
            owner: Actor::user(),
            created_at: now,
            updated_at: now,
            archived_at: None,
            source_brief: None,
            source_ref: None,
        }
    }

    #[tokio::test]
    async fn plan_insert_and_get() {
        let (_db, repo) = make_repo().await;
        let project_id = ProjectId::new();
        let plan = make_plan(PlanId::new(), project_id);

        repo.insert(&plan).await.unwrap();

        let fetched = repo.get(plan.id).await.unwrap().expect("plan should exist");
        assert_eq!(fetched.id, plan.id);
        assert_eq!(fetched.title, "Test plan");
        assert_eq!(fetched.status, PlanStatus::Draft);
    }

    #[tokio::test]
    async fn plan_list_by_project_with_status_filter() {
        let (_db, repo) = make_repo().await;
        let project_id = ProjectId::new();

        let mut p1 = make_plan(PlanId::new(), project_id);
        p1.status = PlanStatus::Active;
        let p2 = make_plan(PlanId::new(), project_id);

        repo.insert(&p1).await.unwrap();
        repo.insert(&p2).await.unwrap();

        let active = repo
            .list_by_project(project_id, Some(&[PlanStatus::Active]))
            .await
            .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, p1.id);

        let all = repo.list_by_project(project_id, None).await.unwrap();
        assert_eq!(all.len(), 2);
    }

    #[tokio::test]
    async fn plan_list_children() {
        let (_db, repo) = make_repo().await;
        let project_id = ProjectId::new();
        let parent = make_plan(PlanId::new(), project_id);
        repo.insert(&parent).await.unwrap();

        let mut child = make_plan(PlanId::new(), project_id);
        child.parent_plan_id = Some(parent.id);
        repo.insert(&child).await.unwrap();

        let children = repo.list_children(parent.id).await.unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].id, child.id);
    }

    #[tokio::test]
    async fn plan_task_add_remove_reorder() {
        let (_db, repo) = make_repo().await;
        let plan_id = PlanId::new();
        let project_id = ProjectId::new();
        repo.insert(&make_plan(plan_id, project_id)).await.unwrap();

        let t1 = TaskId::new();
        let t2 = TaskId::new();
        let t3 = TaskId::new();

        repo.add_task(plan_id, t1, 0, &[]).await.unwrap();
        repo.add_task(plan_id, t2, 1, &[]).await.unwrap();
        repo.add_task(plan_id, t3, 2, &[]).await.unwrap();

        let tasks = repo.list_tasks_ordered(plan_id).await.unwrap();
        assert_eq!(tasks.len(), 3);
        assert_eq!(tasks[0].task_id, t1);

        // reorder: put t3 first
        repo.reorder(plan_id, &[t3, t1, t2]).await.unwrap();
        let reordered = repo.list_tasks_ordered(plan_id).await.unwrap();
        assert_eq!(reordered[0].task_id, t3);
        assert_eq!(reordered[1].task_id, t1);

        // remove t2
        repo.remove_task(plan_id, t2).await.unwrap();
        let after_remove = repo.list_tasks_ordered(plan_id).await.unwrap();
        assert_eq!(after_remove.len(), 2);
    }

    #[tokio::test]
    async fn plan_progress_computed() {
        let (_db, repo) = make_repo().await;
        let plan_id = PlanId::new();
        let project_id = ProjectId::new();
        repo.insert(&make_plan(plan_id, project_id)).await.unwrap();

        // no tasks yet
        let p = repo.get_progress(plan_id).await.unwrap();
        assert_eq!(p.tasks_total, 0);
        assert!((p.completion_pct - 0.0).abs() < f32::EPSILON);

        // add tasks (can't mark done without task table rows, but count should work)
        let t1 = TaskId::new();
        repo.add_task(plan_id, t1, 0, &[]).await.unwrap();

        let p2 = repo.get_progress(plan_id).await.unwrap();
        assert_eq!(p2.tasks_total, 1);
        assert_eq!(p2.tasks_done, 0);
    }

    #[tokio::test]
    async fn plan_apply_event_plan_created() {
        let (_db, repo) = make_repo().await;
        let project_id = ProjectId::new();
        let plan = make_plan(PlanId::new(), project_id);
        let plan_id = plan.id;

        let env = EventEnvelope::new(Actor::user(), Event::PlanCreated { plan });
        repo.apply_event(&env).await.unwrap();

        let fetched = repo.get(plan_id).await.unwrap().expect("plan should exist");
        assert_eq!(fetched.id, plan_id);
    }

    #[tokio::test]
    async fn plan_source_brief_survives_new_plan_intake() {
        use daruma_domain::NewPlan;

        let (_db, repo) = make_repo().await;
        let plan_id = PlanId::new();
        let mut new_plan = NewPlan::new("Plan", ProjectId::new(), Actor::user());
        new_plan.source_brief = Some("brief text".to_string());
        let plan = new_plan.into_plan(plan_id, time::now());

        let env = EventEnvelope::new(Actor::user(), Event::PlanCreated { plan });
        repo.apply_event(&env).await.unwrap();

        let fetched = repo.get(plan_id).await.unwrap().expect("plan should exist");
        assert_eq!(fetched.source_brief.as_deref(), Some("brief text"));
    }

    #[tokio::test]
    async fn plan_source_ref_projects_and_finds_earliest() {
        use daruma_domain::NewPlan;

        let (_db, repo) = make_repo().await;
        let project_id = ProjectId::new();
        let source = "https://gitlab.x/g/p/-/issues/1";
        let mut ids = Vec::new();
        for offset in [0, 1] {
            let id = PlanId::new();
            let mut new_plan = NewPlan::new("Plan", project_id, Actor::user());
            new_plan.source_ref = Some(source.to_string());
            let plan = new_plan.into_plan(id, time::now() + chrono::Duration::seconds(offset));
            let env = EventEnvelope::new(Actor::user(), Event::PlanCreated { plan });
            repo.apply_event(&env).await.unwrap();
            ids.push(id);
        }

        let fetched = repo.get(ids[1]).await.unwrap().unwrap();
        assert_eq!(fetched.source_ref.as_deref(), Some(source));
        assert_eq!(
            repo.earliest_by_source_ref(project_id, source)
                .await
                .unwrap(),
            Some(ids[0])
        );
        assert_eq!(
            repo.earliest_by_source_ref(ProjectId::new(), source)
                .await
                .unwrap(),
            None,
            "scoped to the project"
        );

        // An archived root no longer attracts children.
        let env = EventEnvelope::new(
            Actor::user(),
            Event::PlanArchived {
                plan_id: ids[0],
                at: time::now(),
            },
        );
        repo.apply_event(&env).await.unwrap();
        assert_eq!(
            repo.earliest_by_source_ref(project_id, source)
                .await
                .unwrap(),
            Some(ids[1])
        );
    }

    #[tokio::test]
    async fn plan_apply_event_status_changed() {
        let (_db, repo) = make_repo().await;
        let project_id = ProjectId::new();
        let plan = make_plan(PlanId::new(), project_id);
        let plan_id = plan.id;
        repo.insert(&plan).await.unwrap();

        let env = EventEnvelope::new(
            Actor::user(),
            Event::PlanStatusChanged {
                plan_id,
                from: PlanStatus::Draft,
                to: PlanStatus::Active,
            },
        );
        repo.apply_event(&env).await.unwrap();

        let fetched = repo.get(plan_id).await.unwrap().unwrap();
        assert_eq!(fetched.status, PlanStatus::Active);
    }

    #[tokio::test]
    async fn plan_apply_event_task_added_and_archived() {
        let (db, repo) = make_repo().await;
        let project_id = ProjectId::new();
        let plan = make_plan(PlanId::new(), project_id);
        let plan_id = plan.id;
        repo.insert(&plan).await.unwrap();

        let task_id = TaskId::new();
        insert_task(db.pool(), task_id, None).await;
        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::PlanTaskAdded {
                plan_id,
                task_id,
                position: 0,
                depends_on: vec![],
            },
        ))
        .await
        .unwrap();

        let tasks = repo.list_tasks_ordered(plan_id).await.unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].task_id, task_id);
        let inherited: Option<String> =
            sqlx::query_scalar("SELECT project_id FROM tasks WHERE id = ?")
                .bind(task_id.to_string())
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(inherited, Some(project_id.to_string()));

        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::PlanArchived {
                plan_id,
                at: time::now(),
            },
        ))
        .await
        .unwrap();

        let fetched = repo.get(plan_id).await.unwrap().unwrap();
        assert!(fetched.archived_at.is_some());
    }

    #[tokio::test]
    async fn plan_deleted_removes_plan_and_memberships() {
        let (db, repo) = make_repo().await;
        let plan = make_plan(PlanId::new(), ProjectId::new());
        let plan_id = plan.id;
        repo.insert(&plan).await.unwrap();
        let task_id = TaskId::new();
        insert_task(db.pool(), task_id, None).await;
        repo.add_task(plan_id, task_id, 0, &[]).await.unwrap();

        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::PlanDeleted {
                plan_id,
                at: time::now(),
            },
        ))
        .await
        .unwrap();

        assert!(repo.get(plan_id).await.unwrap().is_none());
        assert!(repo.list_tasks_ordered(plan_id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_task_does_not_overwrite_project_for_conflicting_plan() {
        let (db, repo) = make_repo().await;
        let project_a = ProjectId::new();
        let project_b = ProjectId::new();
        let plan_a = PlanId::new();
        let plan_b = PlanId::new();
        repo.insert(&make_plan(plan_a, project_a)).await.unwrap();
        repo.insert(&make_plan(plan_b, project_b)).await.unwrap();

        let task_id = TaskId::new();
        insert_task(db.pool(), task_id, None).await;
        repo.add_task(plan_a, task_id, 0, &[]).await.unwrap();
        repo.add_task(plan_b, task_id, 0, &[]).await.unwrap();

        let project_id: Option<String> =
            sqlx::query_scalar("SELECT project_id FROM tasks WHERE id = ?")
                .bind(task_id.to_string())
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(project_id, Some(project_a.to_string()));
    }

    // ── ADR-0007 plan-only intake invariant ──────────────────────────────────

    /// Insert a bare task row directly into the `tasks` projection, simulating
    /// a legacy plan-less task (no `plan_tasks` membership).
    async fn insert_task(pool: &sqlx::SqlitePool, id: TaskId, project_id: Option<ProjectId>) {
        let now = time::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO tasks (id, project_id, title, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(project_id.map(|p| p.to_string()))
        .bind("legacy task")
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Migration 0050 wraps every plan-less task in a synthetic intake plan —
    /// one per project plus a global one for project-less tasks — and is
    /// idempotent. Runs the *real* migration SQL, so the test cannot drift from
    /// what ships.
    #[tokio::test]
    async fn migration_0050_wraps_planless_tasks_per_project_and_global() {
        let (db, repo) = make_repo().await;
        let pool = db.pool().clone();

        let proj_a = ProjectId::new();
        let proj_b = ProjectId::new();
        let (a1, a2, b1, g1, g2) = (
            TaskId::new(),
            TaskId::new(),
            TaskId::new(),
            TaskId::new(),
            TaskId::new(),
        );
        for (t, p) in [
            (a1, Some(proj_a)),
            (a2, Some(proj_a)),
            (b1, Some(proj_b)),
            (g1, None),
            (g2, None),
        ] {
            insert_task(&pool, t, p).await;
        }

        // Invariant is violated before the migration.
        assert_eq!(repo.planless_task_ids().await.unwrap().len(), 5);

        let migration = include_str!("../migrations/0050_plan_only_intake.sql");
        sqlx::raw_sql(migration).execute(&pool).await.unwrap();

        // Invariant now holds: nothing plan-less remains.
        assert!(repo.planless_task_ids().await.unwrap().is_empty());

        // One intake plan per project, wrapping that project's tasks.
        let a_plans = repo.list_by_project(proj_a, None).await.unwrap();
        assert_eq!(a_plans.len(), 1);
        assert_eq!(
            a_plans[0].source_brief.as_deref(),
            Some(PlanRepo::INTAKE_MARKER)
        );
        assert_eq!(a_plans[0].goal, "legacy intake migration");
        assert_eq!(
            repo.list_tasks_ordered(a_plans[0].id).await.unwrap().len(),
            2
        );

        let b_plans = repo.list_by_project(proj_b, None).await.unwrap();
        assert_eq!(b_plans.len(), 1);
        assert_ne!(
            a_plans[0].id, b_plans[0].id,
            "each project gets its own plan"
        );
        assert_eq!(
            repo.list_tasks_ordered(b_plans[0].id).await.unwrap().len(),
            1
        );

        // Global intake plan holds the project-less tasks.
        let global_plan = PlanRepo::GLOBAL_INTAKE_PLAN_ID.parse::<PlanId>().unwrap();
        assert!(repo.get(global_plan).await.unwrap().is_some());
        assert_eq!(repo.list_tasks_ordered(global_plan).await.unwrap().len(), 2);

        // Provenance stamped on a wrapped task; statuses untouched (default inbox).
        let src: Option<String> =
            sqlx::query_scalar("SELECT source_event_id FROM tasks WHERE id = ?")
                .bind(a1.to_string())
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            src.as_deref(),
            Some("evt_00000000-0000-7000-8000-0000000da0a3")
        );
        let status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE id = ?")
            .bind(a1.to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "inbox", "migration must not move task statuses");

        // Idempotent: a second run wraps nothing new.
        sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        assert!(repo.planless_task_ids().await.unwrap().is_empty());
        assert_eq!(repo.list_by_project(proj_a, None).await.unwrap().len(), 1);
        assert_eq!(repo.list_tasks_ordered(global_plan).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn migration_0052_backfills_only_unambiguous_plan_tasks() {
        let (db, repo) = make_repo().await;
        let pool = db.pool();
        let project_a = ProjectId::new();
        let project_b = ProjectId::new();
        let plan_a = PlanId::new();
        let plan_b = PlanId::new();
        repo.insert(&make_plan(plan_a, project_a)).await.unwrap();
        repo.insert(&make_plan(plan_b, project_b)).await.unwrap();

        let single = TaskId::new();
        let ambiguous = TaskId::new();
        insert_task(pool, single, None).await;
        insert_task(pool, ambiguous, None).await;
        sqlx::query(
            "INSERT INTO plan_tasks (plan_id, task_id, position) VALUES (?, ?, 0), (?, ?, 0), (?, ?, 0)",
        )
        .bind(plan_a.to_string())
        .bind(single.to_string())
        .bind(plan_a.to_string())
        .bind(ambiguous.to_string())
        .bind(plan_b.to_string())
        .bind(ambiguous.to_string())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO snapshots (id, seq, created_at, payload_json) \
             VALUES ('stale', 1, '2026-01-01T00:00:00Z', '{}')",
        )
        .execute(pool)
        .await
        .unwrap();

        let migration = include_str!("../migrations/0052_backfill_plan_task_project.sql");
        sqlx::raw_sql(migration).execute(pool).await.unwrap();

        let single_project: Option<String> =
            sqlx::query_scalar("SELECT project_id FROM tasks WHERE id = ?")
                .bind(single.to_string())
                .fetch_one(pool)
                .await
                .unwrap();
        let ambiguous_project: Option<String> =
            sqlx::query_scalar("SELECT project_id FROM tasks WHERE id = ?")
                .bind(ambiguous.to_string())
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(single_project, Some(project_a.to_string()));
        assert_eq!(ambiguous_project, None);
        let snapshots: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM snapshots")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(snapshots, 0);

        let second = sqlx::raw_sql(migration).execute(pool).await.unwrap();
        assert_eq!(second.rows_affected(), 0);
    }

    /// The storage-level guarded API brings a new plan-less task into
    /// compliance and is get-or-create / idempotent.
    #[tokio::test]
    async fn ensure_and_attach_intake_satisfy_invariant_for_new_tasks() {
        let (db, repo) = make_repo().await;
        let pool = db.pool().clone();
        let pid = ProjectId::new();
        let t = TaskId::new();
        insert_task(&pool, t, Some(pid)).await;
        assert_eq!(repo.planless_task_ids().await.unwrap(), vec![t]);

        let plan = repo.attach_task_to_intake(t, Some(pid)).await.unwrap();
        assert!(repo.planless_task_ids().await.unwrap().is_empty());
        assert_eq!(repo.list_tasks_ordered(plan).await.unwrap()[0].task_id, t);

        // get-or-create: the same project resolves to the same intake plan.
        assert_eq!(repo.ensure_intake_plan(Some(pid)).await.unwrap(), plan);

        // attach is a no-op when the task already belongs to a plan.
        assert_eq!(
            repo.attach_task_to_intake(t, Some(pid)).await.unwrap(),
            plan
        );
        assert_eq!(repo.list_tasks_ordered(plan).await.unwrap().len(), 1);
    }

    /// Project-less tasks attach to the sentinel global intake plan, whose host
    /// project row is created on demand.
    #[tokio::test]
    async fn attach_intake_handles_project_less_tasks_globally() {
        let (db, repo) = make_repo().await;
        let pool = db.pool().clone();
        let t = TaskId::new();
        insert_task(&pool, t, None).await;

        let plan = repo.attach_task_to_intake(t, None).await.unwrap();
        assert_eq!(
            plan,
            PlanRepo::GLOBAL_INTAKE_PLAN_ID.parse::<PlanId>().unwrap()
        );
        assert!(repo.planless_task_ids().await.unwrap().is_empty());

        let host_projects: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE id = ?")
            .bind(PlanRepo::GLOBAL_INTAKE_PROJECT_ID)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(host_projects, 1, "global host project created on demand");
    }
}
