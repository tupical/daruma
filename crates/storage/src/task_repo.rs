//! Task projection repository — materialises task-related events into the
//! `tasks` SQLite table.

use crate::parse_ts;
use chrono::{DateTime, Utc};
use daruma_domain::{Priority, Status, Task, TriageState};
use daruma_events::{Event, EventEnvelope};
use daruma_shared::{AgentId, CoreError, EventId, ProjectId, Result, TaskId};
use serde_json::Value;
use sqlx::{Row, Sqlite, SqlitePool, Transaction};

use crate::entity_version::{insert_entity_version, update_summary};

/// Read/write access to the `tasks` projection table.
pub struct TaskRepo {
    pub(crate) pool: SqlitePool,
}

/// A task flagged by the "stuck in current status" audit heuristic, paired with
/// the timestamp it entered that status (the denormalised `status_changed_at`,
/// which is not part of the `Task` domain struct).
#[derive(Clone, Debug)]
pub struct StuckTask {
    pub task: Task,
    pub status_changed_at: DateTime<Utc>,
}

impl TaskRepo {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    // ── queries ──────────────────────────────────────────────────────────────

    pub async fn list_all(&self) -> Result<Vec<Task>> {
        self.list_all_filtered(&[]).await
    }

    pub async fn list_all_filtered(&self, statuses: &[Status]) -> Result<Vec<Task>> {
        let (status_clause, status_binds) = status_clause(statuses, /*has_where=*/ false);
        let sql = format!(
            "SELECT id, project_id, title, description, status, priority, \
             due_at, created_at, updated_at, started_at, completed_at, \
             created_by_json, completed_by_json, updated_by_json, updated_event_id, \
             updated_event_seq, source_event_id, triage_state, external_key, git_context \
             FROM tasks{status_clause} ORDER BY created_at ASC"
        );
        let mut q = sqlx::query(&sql);
        for s in status_binds {
            q = q.bind(s);
        }
        let rows = q
            .fetch_all(&self.pool)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;

        rows.iter().map(row_to_task).collect()
    }

    pub async fn list_by_project(&self, project_id: Option<ProjectId>) -> Result<Vec<Task>> {
        self.list_by_project_filtered(project_id, &[]).await
    }

    pub async fn list_by_project_filtered(
        &self,
        project_id: Option<ProjectId>,
        statuses: &[Status],
    ) -> Result<Vec<Task>> {
        let (status_clause, status_binds) = status_clause(statuses, /*has_where=*/ true);
        let (where_clause, project_bind) = match project_id {
            Some(pid) => ("WHERE project_id = ?", Some(pid.to_string())),
            None => ("WHERE project_id IS NULL", None),
        };
        let sql = format!(
            "SELECT id, project_id, title, description, status, priority, \
             due_at, created_at, updated_at, started_at, completed_at, \
             created_by_json, completed_by_json, updated_by_json, updated_event_id, \
             updated_event_seq, source_event_id, triage_state, external_key, git_context \
             FROM tasks {where_clause}{status_clause} ORDER BY created_at ASC"
        );
        let mut q = sqlx::query(&sql);
        if let Some(pid) = project_bind {
            q = q.bind(pid);
        }
        for s in status_binds {
            q = q.bind(s);
        }
        let rows = q
            .fetch_all(&self.pool)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;

        rows.iter().map(row_to_task).collect()
    }

    pub async fn list_by_status(&self, status: Status) -> Result<Vec<Task>> {
        let rows = sqlx::query(
            "SELECT id, project_id, title, description, status, priority, \
             due_at, created_at, updated_at, started_at, completed_at, \
             created_by_json, completed_by_json, updated_by_json, updated_event_id, \
             updated_event_seq, source_event_id, triage_state, external_key, git_context \
             FROM tasks \
             WHERE status = ? ORDER BY created_at ASC",
        )
        .bind(status.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        rows.iter().map(row_to_task).collect()
    }

    /// Heuristic (Audit primitives task C·1): tasks in `status` whose current
    /// status was entered before `cutoff` — i.e. stuck in that status longer than
    /// the caller's threshold. Reads the denormalised `status_changed_at` column
    /// (migration 0040) so it stays a single indexed scan, not an event walk.
    /// Optionally scoped to a project. Ordered oldest-transition first (most
    /// stuck first).
    ///
    /// Complements `daruma_doctor`, which only catches `in_progress` tasks
    /// without a live claim: this catches anything wedged in *any* status
    /// (e.g. `in_review` no one is reviewing), regardless of claim state.
    pub async fn list_stuck_in_status(
        &self,
        project_id: Option<ProjectId>,
        status: Status,
        cutoff: DateTime<Utc>,
    ) -> Result<Vec<StuckTask>> {
        let (where_clause, project_bind) = match project_id {
            Some(pid) => ("AND project_id = ?", Some(pid.to_string())),
            None => ("", None),
        };
        let sql = format!(
            "SELECT id, project_id, title, description, status, priority, \
             due_at, created_at, updated_at, started_at, completed_at, \
             created_by_json, completed_by_json, updated_by_json, updated_event_id, \
             updated_event_seq, source_event_id, triage_state, external_key, git_context, status_changed_at \
             FROM tasks \
             WHERE status = ? AND status_changed_at IS NOT NULL AND status_changed_at < ? \
             {where_clause} \
             ORDER BY status_changed_at ASC"
        );
        let mut q = sqlx::query(&sql)
            .bind(status.as_str())
            .bind(cutoff.to_rfc3339());
        if let Some(pid) = project_bind {
            q = q.bind(pid);
        }
        let rows = q
            .fetch_all(&self.pool)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        rows.iter()
            .map(|row| {
                let task = row_to_task(row)?;
                let changed: String = row
                    .try_get("status_changed_at")
                    .map_err(|e| CoreError::storage(e.to_string()))?;
                Ok(StuckTask {
                    task,
                    status_changed_at: parse_ts(&changed)?,
                })
            })
            .collect()
    }

    pub async fn get(&self, id: TaskId) -> Result<Option<Task>> {
        Self::get_on(&self.pool, id).await
    }

    pub async fn get_on<'e>(
        executor: impl sqlx::SqliteExecutor<'e>,
        id: TaskId,
    ) -> Result<Option<Task>> {
        let row = sqlx::query(
            "SELECT id, project_id, title, description, status, priority, \
             due_at, created_at, updated_at, started_at, completed_at, \
             created_by_json, completed_by_json, updated_by_json, updated_event_id, \
             updated_event_seq, source_event_id, triage_state, external_key, git_context \
             FROM tasks WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(executor)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        row.as_ref().map(row_to_task).transpose()
    }

    /// "Mine" for one task: `principal` created or completed it, or holds a
    /// live claim whose `agent_claimed` event it authored. The claim row is
    /// keyed by the token's `agent_id`, so ownership goes through the event
    /// actor — the host's principal (cloud account) for gateway calls.
    pub async fn is_mine(&self, id: TaskId, principal: AgentId) -> Result<bool> {
        let principal = principal.as_uuid().to_string();
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tasks t WHERE t.id = ?1 AND ( \
             json_extract(t.created_by_json, '$.id') = ?2 \
             OR json_extract(t.completed_by_json, '$.id') = ?2 \
             OR EXISTS (SELECT 1 FROM agent_claims c JOIN events e \
               ON e.kind = 'agent_claimed' \
               AND 'clm_' || json_extract(e.payload_json, '$.claim_id') = c.claim_id \
               WHERE c.task_id = t.id AND c.expires_at > ?3 \
               AND json_extract(e.actor_json, '$.id') = ?2)))",
        )
        .bind(id.to_string())
        .bind(principal)
        .bind(Utc::now().to_rfc3339())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))
    }

    /// ADR-0011 п.2: the task's `metadata_json.pipeline_position`, `None` for
    /// a task that is not pipeline-managed (or does not exist).
    pub async fn pipeline_position(
        &self,
        id: TaskId,
    ) -> Result<Option<daruma_domain::PipelinePosition>> {
        let raw: Option<Option<String>> = sqlx::query_scalar(
            "SELECT json_extract(metadata_json, '$.pipeline_position') FROM tasks WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
        raw.flatten()
            .map(|json| serde_json::from_str(&json).map_err(|e| CoreError::serde(e.to_string())))
            .transpose()
    }

    /// Look up a task by its external idempotency key (workspace-scoped —
    /// the whole database is one workspace, and `external_key` is unique
    /// among non-NULL values). Returns `None` when no task carries the key.
    /// Backs the idempotent `CreateTask` upsert path.
    pub async fn find_by_external_key(&self, external_key: &str) -> Result<Option<Task>> {
        let row = sqlx::query(
            "SELECT id, project_id, title, description, status, priority, \
             due_at, created_at, updated_at, started_at, completed_at, \
             created_by_json, completed_by_json, updated_by_json, updated_event_id, \
             updated_event_seq, source_event_id, triage_state, external_key, git_context \
             FROM tasks WHERE external_key = ?",
        )
        .bind(external_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        row.as_ref().map(row_to_task).transpose()
    }

    pub async fn list_triage_queue(&self, project_id: ProjectId) -> Result<Vec<Task>> {
        let rows = sqlx::query(
            "SELECT id, project_id, title, description, status, priority, \
             due_at, created_at, updated_at, started_at, completed_at, \
             created_by_json, completed_by_json, updated_by_json, updated_event_id, \
             updated_event_seq, source_event_id, triage_state, external_key, git_context \
             FROM tasks \
             WHERE project_id = ? AND triage_state = 'pending' \
             ORDER BY created_at ASC",
        )
        .bind(project_id.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
        rows.iter().map(row_to_task).collect()
    }

    pub async fn get_many(&self, ids: &[TaskId]) -> Result<Vec<Task>> {
        Self::get_many_on(&self.pool, ids).await
    }

    pub async fn get_many_on<'e>(
        executor: impl sqlx::SqliteExecutor<'e>,
        ids: &[TaskId],
    ) -> Result<Vec<Task>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = std::iter::repeat("?")
            .take(ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT id, project_id, title, description, status, priority, \
             due_at, created_at, updated_at, started_at, completed_at, \
             created_by_json, completed_by_json, updated_by_json, updated_event_id, \
             updated_event_seq, source_event_id, triage_state, external_key, git_context \
             FROM tasks WHERE id IN ({ph})",
            ph = placeholders
        );
        let mut q = sqlx::query(&sql);
        for id in ids {
            q = q.bind(id.to_string());
        }
        let rows = q
            .fetch_all(executor)
            .await
            .map_err(|e| CoreError::storage(e.to_string()))?;
        rows.iter().map(row_to_task).collect()
    }

    // ── mutations ────────────────────────────────────────────────────────────

    /// Apply a single event envelope, updating the `tasks` projection.
    ///
    /// Non-task events are silently ignored.
    pub async fn apply_event(&self, envelope: &EventEnvelope) -> Result<()> {
        // Reserve the WAL writer before get_task_tx: a subscriber commit between
        // SELECT and UPSERT would make a deferred snapshot unwritable (517).
        // Don't take a writer lock for events this projection ignores.
        let mut tx = match &envelope.payload {
            Event::TaskUpdated { .. }
            | Event::TaskStatusChanged { .. }
            | Event::TaskPriorityChanged { .. }
            | Event::TaskCompleted { .. }
            | Event::TaskDeleted { .. }
            | Event::TaskReopened { .. }
            | Event::TaskClosed { .. } => self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|e| CoreError::storage(e.to_string()))?,
            _ => self.begin_tx().await?,
        };
        self.apply_event_tx(&mut tx, envelope).await?;
        tx.commit()
            .await
            .map_err(|e| CoreError::storage(e.to_string()))
    }

    /// [`Self::apply_event`] inside the caller's transaction.
    pub async fn apply_event_tx(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        envelope: &EventEnvelope,
    ) -> Result<()> {
        let occurred_at = envelope.occurred_at;

        match &envelope.payload {
            Event::TaskCreated { task: new_task } => {
                let task = Task {
                    id: new_task.id.unwrap_or_default(),
                    project_id: new_task.project_id,
                    title: new_task.title.clone(),
                    description: new_task.description.clone().unwrap_or_default(),
                    status: new_task.status.unwrap_or_default(),
                    priority: new_task.priority.unwrap_or_default(),
                    triage_state: new_task.triage_state,
                    due_at: new_task.due_at,
                    created_at: occurred_at,
                    updated_at: occurred_at,
                    started_at: None,
                    completed_at: None,
                    created_by: Some(envelope.actor.clone()),
                    completed_by: None,
                    updated_by: Some(envelope.actor.clone()),
                    updated_event_id: Some(envelope.id),
                    updated_event_seq: Some(envelope.seq),
                    // ADR-0007 Q5: a plan-materialised task carries its
                    // `PlanCreated` provenance on the `NewTask`; honour it
                    // (was hardcoded `None`). Plain `CreateTask` leaves it unset.
                    source_event_id: new_task.source_event_id,
                    external_key: new_task.external_key.clone(),
                    git_context: None,
                };
                let after = task_value(&task)?;
                self.upsert_task_tx(tx, &task).await?;
                // Entering the initial status is a status change: without it a
                // task that never moves stays NULL and is invisible to the
                // "stuck in status" audit (the todo backlog it exists for).
                stamp_status_changed_at(tx, task.id, occurred_at).await?;
                insert_task_version(tx, envelope, task.id, None, Some(after)).await?;
            }

            Event::TaskDueElapsed {
                task_id,
                due_at,
                at,
            } => {
                sqlx::query(
                    "INSERT OR REPLACE INTO task_due_notifications \
                     (task_id, due_at, notified_at) VALUES (?, ?, ?)",
                )
                .bind(task_id.to_string())
                .bind(due_at.to_rfc3339())
                .bind(at.to_rfc3339())
                .execute(&mut **tx)
                .await
                .map_err(|e| CoreError::storage(e.to_string()))?;
            }

            Event::TaskUpdated { task_id, patch } => {
                if let Some(mut task) = get_task_tx(tx, *task_id).await? {
                    let before = task_value(&task)?;
                    patch.clone().apply(&mut task);
                    task.updated_at = occurred_at;
                    stamp_last_change(&mut task, envelope);
                    let after = task_value(&task)?;
                    self.upsert_task_tx(tx, &task).await?;
                    if let Some(position) = &patch.pipeline_position {
                        stamp_pipeline_position(tx, *task_id, position).await?;
                    }
                    insert_task_version(tx, envelope, *task_id, Some(before), Some(after)).await?;
                }
            }

            Event::TaskStatusChanged { task_id, to, .. } => {
                if let Some(mut task) = get_task_tx(tx, *task_id).await? {
                    let before = task_value(&task)?;
                    task.status = *to;
                    task.updated_at = occurred_at;
                    if *to == Status::InProgress || *to == Status::Done {
                        task.started_at = task.started_at.or(Some(occurred_at));
                    }
                    if *to == Status::Done {
                        task.completed_by = Some(envelope.actor.clone());
                    }
                    stamp_last_change(&mut task, envelope);
                    let after = task_value(&task)?;
                    self.upsert_task_tx(tx, &task).await?;
                    stamp_status_changed_at(tx, *task_id, occurred_at).await?;
                    insert_task_version(tx, envelope, *task_id, Some(before), Some(after)).await?;
                }
            }

            Event::TaskPriorityChanged { task_id, to, .. } => {
                if let Some(mut task) = get_task_tx(tx, *task_id).await? {
                    let before = task_value(&task)?;
                    task.priority = *to;
                    task.updated_at = occurred_at;
                    stamp_last_change(&mut task, envelope);
                    let after = task_value(&task)?;
                    self.upsert_task_tx(tx, &task).await?;
                    insert_task_version(tx, envelope, *task_id, Some(before), Some(after)).await?;
                }
            }

            Event::TaskCompleted {
                task_id,
                completed_at,
                ..
            } => {
                if let Some(mut task) = get_task_tx(tx, *task_id).await? {
                    let before = task_value(&task)?;
                    let entered_done = task.status != Status::Done;
                    task.status = Status::Done;
                    task.updated_at = occurred_at;
                    task.completed_at = Some(*completed_at);
                    task.started_at = task.started_at.or(Some(*completed_at));
                    task.completed_by = Some(envelope.actor.clone());
                    stamp_last_change(&mut task, envelope);
                    let after = task_value(&task)?;
                    self.upsert_task_tx(tx, &task).await?;
                    if entered_done {
                        stamp_status_changed_at(tx, *task_id, occurred_at).await?;
                    }
                    insert_task_version(tx, envelope, *task_id, Some(before), Some(after)).await?;
                }
            }

            Event::TaskDeleted { task_id } => {
                let before = get_task_tx(tx, *task_id)
                    .await?
                    .map(|task| task_value(&task))
                    .transpose()?;
                sqlx::query("DELETE FROM tasks WHERE id = ?")
                    .bind(task_id.to_string())
                    .execute(&mut **tx)
                    .await
                    .map_err(|e| CoreError::storage(e.to_string()))?;
                sqlx::query("DELETE FROM task_due_notifications WHERE task_id = ?")
                    .bind(task_id.to_string())
                    .execute(&mut **tx)
                    .await
                    .map_err(|e| CoreError::storage(e.to_string()))?;
                if let Some(before) = before {
                    insert_task_version(tx, envelope, *task_id, Some(before), None).await?;
                }
            }

            Event::TaskSplitGenerated { subtasks, .. } => {
                for new_task in subtasks {
                    let task = Task {
                        id: new_task.id.unwrap_or_default(),
                        project_id: new_task.project_id,
                        title: new_task.title.clone(),
                        description: new_task.description.clone().unwrap_or_default(),
                        status: new_task.status.unwrap_or_default(),
                        priority: new_task.priority.unwrap_or_default(),
                        triage_state: new_task.triage_state,
                        due_at: new_task.due_at,
                        created_at: occurred_at,
                        updated_at: occurred_at,
                        started_at: None,
                        completed_at: None,
                        created_by: Some(envelope.actor.clone()),
                        completed_by: None,
                        updated_by: Some(envelope.actor.clone()),
                        updated_event_id: Some(envelope.id),
                        updated_event_seq: Some(envelope.seq),
                        // §3.8.10: subtasks generated by a split point
                        // back to the originating event so provenance
                        // can be walked later.
                        source_event_id: Some(envelope.id),
                        external_key: new_task.external_key.clone(),
                        git_context: None,
                    };
                    let after = task_value(&task)?;
                    self.upsert_task_tx(tx, &task).await?;
                    insert_task_version(tx, envelope, task.id, None, Some(after)).await?;
                }
            }

            // Semantic events (W2.1) — update lifecycle timestamps in
            // addition to the mechanical `TaskStatusChanged` that precedes
            // them in the same batch.
            Event::TaskReopened { task_id, at, .. } => {
                if let Some(mut task) = get_task_tx(tx, *task_id).await? {
                    let before = task_value(&task)?;
                    task.completed_at = None;
                    task.updated_at = *at;
                    stamp_last_change(&mut task, envelope);
                    let after = task_value(&task)?;
                    self.upsert_task_tx(tx, &task).await?;
                    insert_task_version(tx, envelope, *task_id, Some(before), Some(after)).await?;
                }
            }

            Event::TaskClosed { task_id, at, .. } => {
                if let Some(mut task) = get_task_tx(tx, *task_id).await? {
                    #[cfg(test)]
                    tests::try_marker_write().await;
                    let before = task_value(&task)?;
                    task.completed_at = Some(*at);
                    task.updated_at = *at;
                    task.started_at = task.started_at.or(Some(*at));
                    stamp_last_change(&mut task, envelope);
                    let after = task_value(&task)?;
                    self.upsert_task_tx(tx, &task).await?;
                    insert_task_version(tx, envelope, *task_id, Some(before), Some(after)).await?;
                }
            }

            // Non-task projection-affecting events are ignored by this repo.
            _ => {}
        }

        Ok(())
    }

    // ── private helpers ───────────────────────────────────────────────────────

    async fn begin_tx(&self) -> Result<Transaction<'_, Sqlite>> {
        self.pool
            .begin()
            .await
            .map_err(|e| CoreError::storage(e.to_string()))
    }

    /// Tasks whose `due_at` has passed while still in a non-terminal
    /// status and that have not yet been notified for *this* deadline
    /// value (`task.due` webhook watchdog, capped at `limit`).
    pub async fn list_due_unnotified(
        &self,
        now: daruma_shared::Timestamp,
        limit: u32,
    ) -> Result<Vec<(TaskId, daruma_shared::Timestamp)>> {
        let rows = sqlx::query(
            "SELECT t.id, t.due_at FROM tasks t \
             WHERE t.due_at IS NOT NULL \
               AND t.due_at < ? \
               AND t.status IN ('inbox', 'todo', 'in_progress', 'in_review') \
               AND NOT EXISTS (\
                   SELECT 1 FROM task_due_notifications n \
                   WHERE n.task_id = t.id AND n.due_at = t.due_at\
               ) \
             ORDER BY t.due_at ASC LIMIT ?",
        )
        .bind(now.to_rfc3339())
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let id_s: String = row
                .try_get("id")
                .map_err(|e| CoreError::storage(e.to_string()))?;
            let due_s: String = row
                .try_get("due_at")
                .map_err(|e| CoreError::storage(e.to_string()))?;
            let task_id = id_s
                .parse::<TaskId>()
                .map_err(|e| CoreError::serde(e.to_string()))?;
            out.push((task_id, parse_ts(&due_s)?));
        }
        Ok(out)
    }

    /// Insert or replace a task row outside the event flow.
    ///
    /// Used by the bootstrap-snapshot restore path (device-sync catch-up):
    /// replays the materialised projection state into a fresh replica. Goes
    /// through the same upsert SQL as the projectors, but intentionally
    /// skips the `entity_versions` audit side-writes — a restore is not an
    /// edit.
    pub async fn upsert_task(&self, task: &Task) -> Result<()> {
        let mut tx = self.begin_tx().await?;
        self.upsert_task_tx(&mut tx, task).await?;
        tx.commit()
            .await
            .map_err(|e| CoreError::storage(e.to_string()))
    }

    pub async fn upsert_task_tx(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        task: &Task,
    ) -> Result<()> {
        let project_id = task.project_id.map(|p| p.to_string());
        let due_at = task.due_at.map(|t| t.to_rfc3339());
        let started_at = task.started_at.map(|t| t.to_rfc3339());
        let completed_at = task.completed_at.map(|t| t.to_rfc3339());
        let created_by_json = task
            .created_by
            .as_ref()
            .map(|a| serde_json::to_string(a).map_err(|e| CoreError::serde(e.to_string())))
            .transpose()?;
        let completed_by_json = task
            .completed_by
            .as_ref()
            .map(|a| serde_json::to_string(a).map_err(|e| CoreError::serde(e.to_string())))
            .transpose()?;
        let updated_by_json = task
            .updated_by
            .as_ref()
            .map(|a| serde_json::to_string(a).map_err(|e| CoreError::serde(e.to_string())))
            .transpose()?;
        let updated_event_id = task.updated_event_id.map(|id| id.to_string());
        let updated_event_seq = task.updated_event_seq.map(|seq| seq as i64);

        let source_event_id = task.source_event_id.map(|id| id.to_string());

        sqlx::query(
            "INSERT INTO tasks \
             (id, project_id, title, description, status, priority, due_at, \
              created_at, updated_at, started_at, completed_at, \
              created_by_json, completed_by_json, updated_by_json, updated_event_id, \
              updated_event_seq, source_event_id, triage_state, external_key, git_context) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
              project_id = excluded.project_id, title = excluded.title, \
              description = excluded.description, status = excluded.status, \
              priority = excluded.priority, due_at = excluded.due_at, \
              created_at = excluded.created_at, updated_at = excluded.updated_at, \
              started_at = excluded.started_at, completed_at = excluded.completed_at, \
              created_by_json = excluded.created_by_json, \
              completed_by_json = excluded.completed_by_json, \
              updated_by_json = excluded.updated_by_json, \
              updated_event_id = excluded.updated_event_id, \
              updated_event_seq = excluded.updated_event_seq, \
              source_event_id = excluded.source_event_id, \
              triage_state = excluded.triage_state, \
              external_key = excluded.external_key, \
              git_context = excluded.git_context",
        )
        .bind(task.id.to_string())
        .bind(project_id)
        .bind(&task.title)
        .bind(&task.description)
        .bind(task.status.as_str())
        .bind(task.priority.as_str())
        .bind(due_at)
        .bind(task.created_at.to_rfc3339())
        .bind(task.updated_at.to_rfc3339())
        .bind(started_at)
        .bind(completed_at)
        .bind(created_by_json)
        .bind(completed_by_json)
        .bind(updated_by_json)
        .bind(updated_event_id)
        .bind(updated_event_seq)
        .bind(source_event_id)
        .bind(task.triage_state.map(TriageState::as_str))
        .bind(task.external_key.clone())
        .bind(
            task.git_context
                .as_ref()
                .map(|g| serde_json::to_string(g).map_err(|e| CoreError::serde(e.to_string())))
                .transpose()?,
        )
        .execute(&mut **tx)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;

        Ok(())
    }
}

async fn get_task_tx(tx: &mut Transaction<'_, Sqlite>, id: TaskId) -> Result<Option<Task>> {
    let row = sqlx::query(
        "SELECT id, project_id, title, description, status, priority, \
         due_at, created_at, updated_at, started_at, completed_at, \
         created_by_json, completed_by_json, updated_by_json, updated_event_id, \
         updated_event_seq, source_event_id, triage_state, external_key, git_context \
         FROM tasks WHERE id = ?",
    )
    .bind(id.to_string())
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| CoreError::storage(e.to_string()))?;

    row.as_ref().map(row_to_task).transpose()
}

async fn insert_task_version(
    tx: &mut Transaction<'_, Sqlite>,
    envelope: &EventEnvelope,
    task_id: TaskId,
    before: Option<Value>,
    after: Option<Value>,
) -> Result<()> {
    let summary = update_summary("Task", before.as_ref(), after.as_ref());
    insert_entity_version(
        tx,
        "task",
        task_id.to_string(),
        before,
        after,
        envelope,
        summary,
    )
    .await
}

fn task_value(task: &Task) -> Result<Value> {
    serde_json::to_value(task).map_err(|e| CoreError::serde(e.to_string()))
}

// ── filter helpers ────────────────────────────────────────────────────────────

/// Build a `status IN (?, ?, …)` fragment plus the values to bind.
///
/// `has_where` selects between `" WHERE …"` and `" AND …"` so the caller
/// can chain the fragment onto either a bare `FROM tasks` or an existing
/// `WHERE …` clause. An empty `statuses` slice yields no fragment and no
/// binds — callers must handle that to skip the filter entirely.
fn status_clause(statuses: &[Status], has_where: bool) -> (String, Vec<&'static str>) {
    if statuses.is_empty() {
        return (String::new(), Vec::new());
    }
    let placeholders = std::iter::repeat("?")
        .take(statuses.len())
        .collect::<Vec<_>>()
        .join(", ");
    let keyword = if has_where { "AND" } else { "WHERE" };
    let clause = format!(" {keyword} status IN ({placeholders})");
    let binds = statuses.iter().map(|s| s.as_str()).collect();
    (clause, binds)
}

// ── row mapping ───────────────────────────────────────────────────────────────

fn row_to_task(row: &sqlx::sqlite::SqliteRow) -> Result<Task> {
    let id: String = row
        .try_get("id")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let project_id_s: Option<String> = row
        .try_get("project_id")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let title: String = row
        .try_get("title")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let description: String = row
        .try_get("description")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let status_s: String = row
        .try_get("status")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let priority_s: String = row
        .try_get("priority")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let due_at_s: Option<String> = row
        .try_get("due_at")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let created_at_s: String = row
        .try_get("created_at")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let updated_at_s: String = row
        .try_get("updated_at")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let started_at_s: Option<String> = row
        .try_get("started_at")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let completed_at_s: Option<String> = row
        .try_get("completed_at")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let created_by_json: Option<String> = row
        .try_get("created_by_json")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let completed_by_json: Option<String> = row
        .try_get("completed_by_json")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let updated_by_json: Option<String> = row
        .try_get("updated_by_json")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let updated_event_id_s: Option<String> = row
        .try_get("updated_event_id")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let updated_event_seq_i: Option<i64> = row
        .try_get("updated_event_seq")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let source_event_id_s: Option<String> = row
        .try_get("source_event_id")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let triage_state_s: Option<String> = row
        .try_get("triage_state")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let external_key: Option<String> = row
        .try_get("external_key")
        .map_err(|e| CoreError::storage(e.to_string()))?;
    let git_context: Option<daruma_domain::GitContext> = row
        .try_get::<Option<String>, _>("git_context")
        .map_err(|e| CoreError::storage(e.to_string()))?
        .map(|raw| serde_json::from_str(&raw).map_err(|e| CoreError::serde(e.to_string())))
        .transpose()?;

    let task_id = id
        .parse::<TaskId>()
        .map_err(|e| CoreError::serde(e.to_string()))?;
    let project_id = project_id_s
        .map(|s| {
            s.parse::<ProjectId>()
                .map_err(|e| CoreError::serde(e.to_string()))
        })
        .transpose()?;

    Ok(Task {
        id: task_id,
        project_id,
        title,
        description,
        status: parse_status(&status_s)?,
        priority: parse_priority(&priority_s)?,
        triage_state: triage_state_s
            .as_deref()
            .map(parse_triage_state)
            .transpose()?,
        due_at: due_at_s.map(|s| parse_ts(&s)).transpose()?,
        created_at: parse_ts(&created_at_s)?,
        updated_at: parse_ts(&updated_at_s)?,
        started_at: started_at_s.map(|s| parse_ts(&s)).transpose()?,
        completed_at: completed_at_s.map(|s| parse_ts(&s)).transpose()?,
        created_by: created_by_json
            .map(|s| serde_json::from_str(&s).map_err(|e| CoreError::serde(e.to_string())))
            .transpose()?,
        completed_by: completed_by_json
            .map(|s| serde_json::from_str(&s).map_err(|e| CoreError::serde(e.to_string())))
            .transpose()?,
        updated_by: updated_by_json
            .map(|s| serde_json::from_str(&s).map_err(|e| CoreError::serde(e.to_string())))
            .transpose()?,
        updated_event_id: updated_event_id_s
            .map(|s| {
                s.parse::<EventId>()
                    .map_err(|e| CoreError::serde(e.to_string()))
            })
            .transpose()?,
        updated_event_seq: updated_event_seq_i.map(|seq| seq as u64),
        source_event_id: source_event_id_s
            .map(|s| {
                s.parse::<EventId>()
                    .map_err(|e| CoreError::serde(e.to_string()))
            })
            .transpose()?,
        external_key,
        git_context,
    })
}

fn stamp_last_change(task: &mut Task, envelope: &EventEnvelope) {
    task.updated_by = Some(envelope.actor.clone());
    task.updated_event_id = Some(envelope.id);
    task.updated_event_seq = Some(envelope.seq);
}

/// Stamp the denormalised `status_changed_at` projection column (migration 0040,
/// Audit primitives task C heuristic 1). Kept off the `Task` domain struct — it
/// is pure audit telemetry read only by the "stuck in status" query — so it is
/// written here, in the same transaction as the row, rather than threaded
/// through every `Task` constructor.
/// ADR-0011 п.2: write `metadata_json.pipeline_position`, keeping other keys.
async fn stamp_pipeline_position(
    tx: &mut Transaction<'_, Sqlite>,
    task_id: TaskId,
    position: &daruma_domain::PipelinePosition,
) -> Result<()> {
    let value = serde_json::to_string(position).map_err(|e| CoreError::storage(e.to_string()))?;
    sqlx::query(
        "UPDATE tasks SET metadata_json = json_set(COALESCE(metadata_json, '{}'), \
         '$.pipeline_position', json(?)) WHERE id = ?",
    )
    .bind(value)
    .bind(task_id.to_string())
    .execute(&mut **tx)
    .await
    .map_err(|e| CoreError::storage(e.to_string()))?;
    Ok(())
}

async fn stamp_status_changed_at(
    tx: &mut Transaction<'_, Sqlite>,
    task_id: TaskId,
    at: DateTime<Utc>,
) -> Result<()> {
    sqlx::query("UPDATE tasks SET status_changed_at = ? WHERE id = ?")
        .bind(at.to_rfc3339())
        .bind(task_id.to_string())
        .execute(&mut **tx)
        .await
        .map_err(|e| CoreError::storage(e.to_string()))?;
    Ok(())
}

fn parse_status(s: &str) -> Result<Status> {
    match s {
        "inbox" => Ok(Status::Inbox),
        "todo" => Ok(Status::Todo),
        "in_progress" => Ok(Status::InProgress),
        "in_review" => Ok(Status::InReview),
        "done" => Ok(Status::Done),
        "cancelled" => Ok(Status::Cancelled),
        other => Err(CoreError::serde(format!("unknown status: {other}"))),
    }
}

fn parse_triage_state(s: &str) -> Result<TriageState> {
    match s {
        "pending" => Ok(TriageState::Pending),
        "accepted" => Ok(TriageState::Accepted),
        "rejected" => Ok(TriageState::Rejected),
        other => Err(CoreError::serde(format!("unknown triage_state: {other}"))),
    }
}

fn parse_priority(s: &str) -> Result<Priority> {
    match s {
        "p0" => Ok(Priority::P0),
        "p1" => Ok(Priority::P1),
        "p2" => Ok(Priority::P2),
        "p3" => Ok(Priority::P3),
        other => Err(CoreError::serde(format!("unknown priority: {other}"))),
    }
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Db;
    use daruma_domain::Actor;
    use daruma_events::{Event, EventEnvelope};
    use daruma_shared::TaskId;

    tokio::task_local! {
        static MARKER_WRITER: std::cell::Cell<Option<SqlitePool>>;
    }

    // Run a second connection exactly between the close projection's read and write.
    pub(super) async fn try_marker_write() {
        let Ok(Some(pool)) = MARKER_WRITER.try_with(std::cell::Cell::take) else {
            return;
        };
        let mut writer = pool.acquire().await.unwrap().detach();
        sqlx::query("PRAGMA busy_timeout = 0")
            .execute(&mut writer)
            .await
            .unwrap();
        if let Err(e) = sqlx::query("INSERT INTO marker VALUES (1)")
            .execute(&mut writer)
            .await
        {
            assert_eq!(e.as_database_error().unwrap().code().as_deref(), Some("5"));
        }
    }

    #[tokio::test]
    async fn close_projection_reserves_writer_before_reading_task() {
        let file = std::env::temp_dir().join(format!("close-{}.sqlite", uuid::Uuid::new_v4()));
        let db = Db::open(file.to_str().unwrap()).await.unwrap();
        db.migrate().await.unwrap();
        sqlx::query("CREATE TABLE marker (id INTEGER PRIMARY KEY)")
            .execute(db.pool())
            .await
            .unwrap();
        let repo = TaskRepo::new(db.pool().clone());
        let id = TaskId::new();
        let task = daruma_domain::NewTask {
            id: Some(id),
            status: Some(Status::Done),
            ..daruma_domain::NewTask::new("close")
        };
        let mut created = EventEnvelope::new(Actor::user(), Event::TaskCreated { task });
        created.seq = 14;
        repo.apply_event(&created).await.unwrap();
        let at = daruma_shared::time::now();
        let mut close = EventEnvelope::new(
            Actor::user(),
            Event::TaskClosed {
                task_id: id,
                by: Actor::user(),
                at,
            },
        );
        close.seq = 15;
        let writer = std::cell::Cell::new(Some(db.pool().clone()));
        MARKER_WRITER
            .scope(writer, async {
                repo.apply_event(&close).await.unwrap();
                assert!(MARKER_WRITER.with(std::cell::Cell::take).is_none());
            })
            .await;
        let task = repo.get(id).await.unwrap().unwrap();
        assert_eq!(task.completed_at, Some(at));
        assert_eq!(task.status, Status::Done);
        assert_eq!(task.updated_event_id, Some(close.id));
        assert_eq!(task.updated_event_seq, Some(close.seq));
        let versions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM entity_versions WHERE entity_id = ? AND source_event_id = ?",
        )
        .bind(id.to_string())
        .bind(close.id.to_string())
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(versions, 1);
        sqlx::query("INSERT INTO marker VALUES (1)")
            .execute(db.pool())
            .await
            .unwrap();
        db.pool().close().await;
        std::fs::remove_file(file).unwrap();
    }

    #[tokio::test]
    async fn task_created_and_retrieved() {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = TaskRepo::new(db.pool().clone());

        let id = TaskId::new();
        let new_task = daruma_domain::NewTask {
            id: Some(id),
            title: "hello".into(),
            ..daruma_domain::NewTask::new("hello")
        };
        let env = EventEnvelope::new(Actor::user(), Event::TaskCreated { task: new_task });
        repo.apply_event(&env).await.unwrap();

        let task = repo.get(id).await.unwrap().expect("task should exist");
        assert_eq!(task.id, id);
        assert_eq!(task.title, "hello");
        assert!(task.started_at.is_none());
        assert!(task.completed_at.is_none());

        let all = repo.list_all().await.unwrap();
        assert_eq!(all.len(), 1);
    }

    /// A conflicting external key on another task id must fail closed. SQLite
    /// `INSERT OR REPLACE` would delete the original row before inserting the
    /// new one, orphaning every reference to the stable task id.
    #[tokio::test]
    async fn external_key_conflict_never_replaces_the_existing_task() {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = TaskRepo::new(db.pool().clone());
        let first_id = TaskId::new();
        let second_id = TaskId::new();
        let make = |id, title: &str| daruma_domain::NewTask {
            id: Some(id),
            external_key: Some("stable-delivery".into()),
            ..daruma_domain::NewTask::new(title)
        };

        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::TaskCreated {
                task: make(first_id, "Original"),
            },
        ))
        .await
        .unwrap();

        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::TaskCreated {
                task: make(second_id, "Conflicting"),
            },
        ))
        .await
        .expect_err("external-key collision must not replace the original row");

        assert_eq!(repo.get(first_id).await.unwrap().unwrap().title, "Original");
        assert!(repo.get(second_id).await.unwrap().is_none());
        assert_eq!(
            repo.find_by_external_key("stable-delivery")
                .await
                .unwrap()
                .unwrap()
                .id,
            first_id
        );
    }

    #[tokio::test]
    async fn list_stuck_in_status_uses_status_changed_at() {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = TaskRepo::new(db.pool().clone());
        let project = ProjectId::new();

        // Create a task and move it to in_review.
        let id = TaskId::new();
        let new_task = daruma_domain::NewTask {
            id: Some(id),
            project_id: Some(project),
            ..daruma_domain::NewTask::new("review me")
        };
        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::TaskCreated { task: new_task },
        ))
        .await
        .unwrap();
        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::TaskStatusChanged {
                task_id: id,
                from: Status::Inbox,
                to: Status::InReview,
            },
        ))
        .await
        .unwrap();

        // status_changed_at is stamped → a cutoff in the future flags it as stuck.
        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        let stuck = repo
            .list_stuck_in_status(Some(project), Status::InReview, future)
            .await
            .unwrap();
        assert_eq!(stuck.len(), 1);
        assert_eq!(stuck[0].task.id, id);

        // A cutoff in the past flags nothing (just transitioned).
        let past = chrono::Utc::now() - chrono::Duration::hours(1);
        let none = repo
            .list_stuck_in_status(Some(project), Status::InReview, past)
            .await
            .unwrap();
        assert!(none.is_empty());

        // Wrong status → no match.
        let other = repo
            .list_stuck_in_status(Some(project), Status::InProgress, future)
            .await
            .unwrap();
        assert!(other.is_empty());
    }

    #[tokio::test]
    async fn list_stuck_in_status_sees_tasks_that_never_changed_status() {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = TaskRepo::new(db.pool().clone());
        let project = ProjectId::new();

        // Created straight into todo and never moved: TaskCreated alone.
        let backlog = TaskId::new();
        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::TaskCreated {
                task: daruma_domain::NewTask {
                    id: Some(backlog),
                    project_id: Some(project),
                    status: Some(Status::Todo),
                    ..daruma_domain::NewTask::new("never touched")
                },
            },
        ))
        .await
        .unwrap();
        // Closed through TaskCompleted only (no TaskStatusChanged).
        let closed = TaskId::new();
        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::TaskCreated {
                task: daruma_domain::NewTask {
                    id: Some(closed),
                    project_id: Some(project),
                    status: Some(Status::Todo),
                    ..daruma_domain::NewTask::new("closed directly")
                },
            },
        ))
        .await
        .unwrap();
        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::TaskCompleted {
                task_id: closed,
                completed_at: chrono::Utc::now(),
                completion_note: None,
            },
        ))
        .await
        .unwrap();

        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        let todo = repo
            .list_stuck_in_status(Some(project), Status::Todo, future)
            .await
            .unwrap();
        assert_eq!(
            todo.iter().map(|s| s.task.id).collect::<Vec<_>>(),
            vec![backlog]
        );
        let done = repo
            .list_stuck_in_status(Some(project), Status::Done, future)
            .await
            .unwrap();
        assert_eq!(
            done.iter().map(|s| s.task.id).collect::<Vec<_>>(),
            vec![closed]
        );
    }

    #[tokio::test]
    async fn backfill_migration_stamps_rows_left_null() {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = TaskRepo::new(db.pool().clone());
        let project = ProjectId::new();
        let mut ids = Vec::new();
        for title in ["legacy todo", "legacy done"] {
            let id = TaskId::new();
            repo.apply_event(&EventEnvelope::new(
                Actor::user(),
                Event::TaskCreated {
                    task: daruma_domain::NewTask {
                        id: Some(id),
                        project_id: Some(project),
                        status: Some(Status::Todo),
                        ..daruma_domain::NewTask::new(title)
                    },
                },
            ))
            .await
            .unwrap();
            ids.push(id);
        }
        // Simulate rows projected before this fix: created at a known instant,
        // one later completed, and status_changed_at never stamped.
        sqlx::query(
            "UPDATE tasks SET status_changed_at = NULL, \
             created_at = '2026-01-01T00:00:00+00:00', updated_at = '2026-03-01T00:00:00+00:00'",
        )
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE tasks SET status = 'done', completed_at = '2026-02-01T00:00:00+00:00' \
             WHERE id = ?",
        )
        .bind(ids[1].to_string())
        .execute(db.pool())
        .await
        .unwrap();

        sqlx::raw_sql(include_str!(
            "../migrations/0062_task_status_changed_at_backfill.sql"
        ))
        .execute(db.pool())
        .await
        .unwrap();

        let cutoff = chrono::Utc::now();
        let todo = repo
            .list_stuck_in_status(Some(project), Status::Todo, cutoff)
            .await
            .unwrap();
        assert_eq!(todo.len(), 1);
        assert_eq!(todo[0].task.id, ids[0]);
        assert_eq!(
            todo[0].status_changed_at.to_rfc3339(),
            "2026-01-01T00:00:00+00:00"
        );
        let done = repo
            .list_stuck_in_status(Some(project), Status::Done, cutoff)
            .await
            .unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(
            done[0].status_changed_at.to_rfc3339(),
            "2026-02-01T00:00:00+00:00"
        );
    }

    #[tokio::test]
    async fn task_mutation_writes_version_record_once_per_source_event() {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = TaskRepo::new(db.pool().clone());

        let id = TaskId::new();
        let new_task = daruma_domain::NewTask {
            id: Some(id),
            title: "version me".into(),
            ..daruma_domain::NewTask::new("version me")
        };
        let mut env = EventEnvelope::new(Actor::user(), Event::TaskCreated { task: new_task });
        env.seq = 7;
        let event_id = env.id.to_string();

        repo.apply_event(&env).await.unwrap();
        repo.apply_event(&env).await.unwrap();

        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM entity_versions \
             WHERE entity_type = 'task' AND entity_id = ? AND source_event_id = ?",
        )
        .bind(id.to_string())
        .bind(event_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(count, 1, "replaying one event must not duplicate versions");

        let version_number: i64 = sqlx::query_scalar(
            "SELECT version_number FROM entity_versions \
             WHERE entity_type = 'task' AND entity_id = ?",
        )
        .bind(id.to_string())
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(version_number, 1);
    }

    #[tokio::test]
    async fn task_tracks_last_projection_change_event() {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = TaskRepo::new(db.pool().clone());

        let id = TaskId::new();
        let new_task = daruma_domain::NewTask {
            id: Some(id),
            ..daruma_domain::NewTask::new("audit me")
        };
        let mut create_env =
            EventEnvelope::new(Actor::user(), Event::TaskCreated { task: new_task });
        create_env.seq = 41;
        let create_event_id = create_env.id;
        repo.apply_event(&create_env).await.unwrap();

        let created = repo.get(id).await.unwrap().unwrap();
        assert_eq!(created.updated_by.as_ref(), Some(&Actor::user()));
        assert_eq!(created.updated_event_id, Some(create_event_id));
        assert_eq!(created.updated_event_seq, Some(41));

        let agent = Actor::agent("debugger");
        let mut update_env = EventEnvelope::new(
            agent.clone(),
            Event::TaskPriorityChanged {
                task_id: id,
                from: Priority::P2,
                to: Priority::P1,
            },
        );
        update_env.seq = 42;
        let update_event_id = update_env.id;
        repo.apply_event(&update_env).await.unwrap();

        let updated = repo.get(id).await.unwrap().unwrap();
        assert_eq!(updated.priority, Priority::P1);
        assert_eq!(updated.updated_by.as_ref(), Some(&agent));
        assert_eq!(updated.updated_event_id, Some(update_event_id));
        assert_eq!(updated.updated_event_seq, Some(42));
    }

    #[tokio::test]
    async fn task_closed_sets_completed_at() {
        use daruma_shared::time;
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = TaskRepo::new(db.pool().clone());

        let id = TaskId::new();
        let new_task = daruma_domain::NewTask {
            id: Some(id),
            ..daruma_domain::NewTask::new("close me")
        };
        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::TaskCreated { task: new_task },
        ))
        .await
        .unwrap();

        let closed_at = time::now();
        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::TaskClosed {
                task_id: id,
                by: Actor::user(),
                at: closed_at,
            },
        ))
        .await
        .unwrap();

        let task = repo.get(id).await.unwrap().unwrap();
        assert!(task.completed_at.is_some());
        // started_at is back-filled on close for tasks that never went through InProgress
        assert!(task.started_at.is_some());
    }

    #[tokio::test]
    async fn task_reopened_clears_completed_at() {
        use daruma_shared::time;
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = TaskRepo::new(db.pool().clone());

        let id = TaskId::new();
        let new_task = daruma_domain::NewTask {
            id: Some(id),
            ..daruma_domain::NewTask::new("reopen me")
        };
        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::TaskCreated { task: new_task },
        ))
        .await
        .unwrap();

        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::TaskClosed {
                task_id: id,
                by: Actor::user(),
                at: time::now(),
            },
        ))
        .await
        .unwrap();
        assert!(repo.get(id).await.unwrap().unwrap().completed_at.is_some());

        repo.apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::TaskReopened {
                task_id: id,
                by: Actor::user(),
                at: time::now(),
            },
        ))
        .await
        .unwrap();

        let task = repo.get(id).await.unwrap().unwrap();
        assert!(
            task.completed_at.is_none(),
            "reopen must clear completed_at"
        );
        // started_at must survive the reopen so we keep the original work timestamp
        assert!(
            task.started_at.is_some(),
            "started_at must persist across reopen"
        );
    }

    #[tokio::test]
    async fn list_filtered_by_status_combines_with_project_scope() {
        use daruma_shared::ProjectId;

        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = TaskRepo::new(db.pool().clone());

        let proj = ProjectId::new();
        let other = ProjectId::new();

        let mk = |title: &str, project: Option<ProjectId>, status: Status| {
            let id = TaskId::new();
            let new_task = daruma_domain::NewTask {
                id: Some(id),
                project_id: project,
                status: Some(status),
                ..daruma_domain::NewTask::new(title)
            };
            (id, new_task)
        };

        let cases = [
            mk("todo-A", Some(proj), Status::Todo),
            mk("inprog-A", Some(proj), Status::InProgress),
            mk("done-A", Some(proj), Status::Done),
            mk("todo-B", Some(other), Status::Todo),
            mk("inbox-orphan", None, Status::Inbox),
            mk("done-orphan", None, Status::Done),
        ];
        for (_, t) in &cases {
            repo.apply_event(&EventEnvelope::new(
                Actor::user(),
                Event::TaskCreated { task: t.clone() },
            ))
            .await
            .unwrap();
        }

        // Project + active subset → only non-terminal in `proj`.
        let active = [
            Status::Inbox,
            Status::Todo,
            Status::InProgress,
            Status::InReview,
        ];
        let got = repo
            .list_by_project_filtered(Some(proj), &active)
            .await
            .unwrap();
        let titles: Vec<_> = got.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, vec!["todo-A", "inprog-A"]);

        // Empty status slice = no filter (backward-compat).
        let all_in_proj = repo
            .list_by_project_filtered(Some(proj), &[])
            .await
            .unwrap();
        assert_eq!(all_in_proj.len(), 3);

        // Inbox scope (project_id IS NULL) + active.
        let inbox_active = repo.list_by_project_filtered(None, &active).await.unwrap();
        let titles: Vec<_> = inbox_active.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, vec!["inbox-orphan"]);

        // Global active across every project (todo-A, inprog-A, todo-B,
        // inbox-orphan — done-A and done-orphan are excluded).
        let global_active = repo.list_all_filtered(&active).await.unwrap();
        assert_eq!(global_active.len(), 4);
    }

    #[tokio::test]
    async fn apply_event_tx_reads_its_own_writes_and_rolls_back_with_the_caller() {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let repo = TaskRepo::new(db.pool().clone());
        let id = TaskId::new();
        let created = EventEnvelope::new(
            Actor::user(),
            Event::TaskCreated {
                task: daruma_domain::NewTask {
                    id: Some(id),
                    ..daruma_domain::NewTask::new("before")
                },
            },
        );
        let updated = EventEnvelope::new(
            Actor::user(),
            Event::TaskUpdated {
                task_id: id,
                patch: daruma_domain::TaskPatch {
                    title: Some("after".into()),
                    ..daruma_domain::TaskPatch::default()
                },
            },
        );

        let mut tx = db.pool().begin().await.unwrap();
        repo.apply_event_tx(&mut tx, &created).await.unwrap();
        repo.apply_event_tx(&mut tx, &updated).await.unwrap();
        let task = get_task_tx(&mut tx, id).await.unwrap().unwrap();
        assert_eq!(task.title, "after");
        tx.rollback().await.unwrap();

        assert!(repo.get(id).await.unwrap().is_none());
        let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM entity_versions")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(versions, 0);
    }
}
