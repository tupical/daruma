//! Command handler — validates commands, emits events, updates projections,
//! publishes to the event bus.

use std::sync::Arc;

use daruma_domain::{
    Actor, ActorRef, AgentSession, ArtifactRelation, Comment, DocumentKind, PlanPatch, PlanStatus,
    Project, Relation, RuleScope, Run, RunOutcome, RunStatus, SessionArtifact, SignalKind, Status,
    Task,
};
use daruma_events::{event::ObsolescenceKind, Event, EventBus, EventEnvelope, EventStore};
use daruma_shared::{
    time, AgentId, AgentSessionId, ClaimId, CoreError, DocumentId, PlanId, ProjectId, RelationId,
    Result, RunId, RunNoteId, SessionArtifactId, TaskId,
};
use daruma_storage::{
    ActivityRepo, AgentClaimRepo, ArtifactRepo, CommentRepo, DocumentRepo, EvidenceRepo,
    ProjectRepo, ProjectSettingsRepo, RecordedClaimOutcome, RelationRepo, RuleRepo, RunNoteRepo,
    TaskRepo, TenantQuotaRepo, WorkLeaseRepo, WorkUnitRepo,
};

use crate::{
    plan_concurrency::{
        detect_parent_cycle, selection_changed, DrainCandidate, NextTask, NextTaskResolver,
    },
    relation_enforcement,
    repos::{ExternalRefRepository, PlanRepository, RunRepository, SessionRepository},
    search::{index_items_for_event, SearchProvider},
    Command,
};

use crate::lifecycle_gate::{
    derive_gate_checks, gate_override_of, DispatchOutcome, GateCheck, GateDecision, LifecycleGate,
};
use daruma_events::event::RuleDecision as EventRuleDecision;

pub struct MaterializeKey {
    pub scope: String,
    pub id: uuid::Uuid,
    pub fingerprint: String,
}

/// The generation being handed off. Its project and status must still match at commit.
pub struct ReviewClaim {
    pub task: TaskId,
    pub project: ProjectId,
    pub generation: ClaimId,
    pub agent: AgentId,
}

enum WriteGuard<'a> {
    Materialize(&'a MaterializeKey),
    Review(&'a ReviewClaim),
    Intent(&'a MaterializeKey, &'a Task, bool),
}

async fn check_intent_project(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    task: &Task,
) -> Result<Task> {
    let current = TaskRepo::get_on(&mut **tx, task.id)
        .await?
        .ok_or_else(|| CoreError::not_found(format!("task {}", task.id)))?;
    if current.project_id != task.project_id {
        return Err(CoreError::forbidden("task project changed"));
    }
    Ok(current)
}

impl ReviewClaim {
    async fn check<'e>(&self, conn: impl sqlx::SqliteExecutor<'e>) -> Result<()> {
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM agent_claims c JOIN tasks t ON t.id=c.task_id
             WHERE c.task_id=? AND t.project_id=? AND t.status='in_progress'
             AND c.agent_id=? AND c.claim_id=? AND julianday(c.expires_at)>julianday('now'))",
        )
        .bind(self.task.to_string())
        .bind(self.project.to_string())
        .bind(self.agent.to_string())
        .bind(self.generation.to_string())
        .fetch_one(conn)
        .await
        .map_err(storage_error)?;
        if !live {
            return Err(CoreError::coded_conflict(
                "claim_changed",
                "Refresh task and claim before handoff",
            ));
        }
        Ok(())
    }
}

fn storage_error(e: sqlx::Error) -> CoreError {
    CoreError::storage(e.to_string())
}

impl MaterializeKey {
    async fn lookup<'e>(
        &self,
        executor: impl sqlx::SqliteExecutor<'e>,
    ) -> Result<Option<DispatchOutcome>> {
        let row: Option<(String, String)> = sqlx::query_as("SELECT fingerprint,result_json FROM materialize_receipts WHERE scope=? AND client_command_id=? AND expires_at > unixepoch()")
            .bind(&self.scope).bind(self.id.to_string()).fetch_optional(executor).await.map_err(storage_error)?;
        let Some((fingerprint, json)) = row else {
            return Ok(None);
        };
        if fingerprint != self.fingerprint {
            return Err(CoreError::conflict("client_command_id_payload_mismatch"));
        }
        serde_json::from_str(&json)
            .map(Some)
            .map_err(|e| CoreError::serde(e.to_string()))
    }
}

/// Validator for the `audit` project setting, see
/// [`CommandHandler::with_audit_settings_validator`].
pub type AuditSettingsValidator =
    Arc<dyn Fn(&serde_json::Value) -> std::result::Result<(), String> + Send + Sync>;

/// Processes commands: validate → build events → persist → apply → publish.
pub struct CommandHandler {
    pub store: Arc<dyn EventStore>,
    pub tasks: Arc<TaskRepo>,
    pub projects: Arc<ProjectRepo>,
    pub comments: Arc<CommentRepo>,
    pub activity: Arc<ActivityRepo>,
    pub bus: EventBus,

    // Relation repo — None until W2.1 is wired; LinkTasks/UnlinkTasks return
    // CoreError::Storage when not configured.
    pub relations: Option<Arc<RelationRepo>>,

    // Plan-domain repos — None until W2.1 is wired; commands that require them
    // return CoreError::Storage when not configured.
    pub plans: Option<Arc<dyn PlanRepository>>,
    pub runs: Option<Arc<dyn RunRepository>>,
    pub run_notes: Option<Arc<RunNoteRepo>>,
    pub sessions: Option<Arc<dyn SessionRepository>>,
    pub claims: Option<Arc<AgentClaimRepo>>,
    pub work_leases: Option<Arc<WorkLeaseRepo>>,
    /// Per-project settings projection (auto-append toggles). `None` only in
    /// minimal test harnesses; when absent, defaults apply and the settings
    /// command is rejected.
    pub project_settings: Option<Arc<ProjectSettingsRepo>>,
    /// Extra check of the `audit` settings object before it is stored. OSS
    /// only requires a JSON object; the hosted audit engine knows the keys
    /// and plugs its validator here, because the engine falls back to
    /// defaults on unreadable settings and a typo would go unnoticed.
    pub audit_settings_validator: Option<AuditSettingsValidator>,
    /// WorkUnit projection (P3). `None` until wired by the server.
    pub work_units: Option<Arc<WorkUnitRepo>>,
    pub handoffs: Option<Arc<daruma_storage::HandoffRepo>>,
    pub capability_profiles: Option<Arc<daruma_storage::CapabilityProfileRepo>>,
    pub external_refs: Option<Arc<dyn ExternalRefRepository>>,
    pub tenant_quotas: Option<Arc<TenantQuotaRepo>>,

    // Document-domain repo (PR1 §3-4) — None until wired; CreateDocument and
    // related commands will return CoreError::Storage when not configured.
    pub documents: Option<Arc<DocumentRepo>>,

    // Optional async search indexing pipeline. Failures are logged and do not
    // make command dispatch fail.
    pub search_provider: Option<Arc<dyn SearchProvider>>,

    // Lifecycle gate (docs/LIFECYCLE_RULES_SPEC.md §1.5) — pre-persist
    // allowed/warning/blocked checks on derived trigger points. `None`
    // (the default) is zero-cost: no derivation, no lookups.
    pub lifecycle_gate: Option<Arc<dyn LifecycleGate>>,

    // Lifecycle-rule projection (docs/LIFECYCLE_RULES_SPEC.md §4). `None`
    // until wired; the rule CRUD commands return CoreError::Storage when
    // absent. The gate above reads through this same repo.
    pub rules: Option<Arc<RuleRepo>>,

    // Evidence-registry projection (OSS task 019eb65a-3185; spec §1.3). `None`
    // until wired; `RecordEvidence` returns CoreError::Storage when absent. The
    // gate reads through this repo to satisfy `required` requirements.
    pub evidence: Option<Arc<EvidenceRepo>>,

    // Artifact-registry projection (P4). `None` until wired; the artifact
    // commands return CoreError::Storage when absent.
    pub artifacts: Option<Arc<ArtifactRepo>>,

    // ADR-0007 "plan-only intake" mode. `false` (default) preserves the legacy
    // intake surface: `CreateTask` creates tasks, `UpdateTask` may patch any
    // field, and `SplitTask` works on plan-less parents. `true` enforces the
    // ADR: `CreateTask` returns the plan-only bridge error (Q4), `UpdateTask`
    // rejects plan-owned field patches (Q1), and `SplitTask` requires the
    // parent to be in a plan and materialises children as a plan amend (Q3).
    // `MaterializePlan` (Q5) is available regardless. Enforcement boundary
    // (ADR-0007 §«Уточнение: граница enforcement», 2026-07-17): the production
    // server always flips this on (`apps/server/src/main.rs`), so every server
    // transport (POST /v1/commands, WS dispatch) enforces the ADR; the `false`
    // default remains for the desktop offline executor (until the terminality
    // task migrates its UI) and in-process tests.
    pub plan_only_intake: bool,

    // ponytail: one handler boundary serializes command projection and claims;
    // shard only if tenant contention becomes measurable.
    plan_run_lifecycle: tokio::sync::Mutex<()>,
    // `external_key` is workspace-unique. Keep the read-before-append decision
    // and the resulting projection update in one process-wide critical section
    // so concurrent deliveries cannot both emit `TaskCreated`.
    external_key_intake: tokio::sync::Mutex<()>,
}

impl CommandHandler {
    /// Construct a handler with the core task/project/comment repos.
    /// Plan-domain repos default to `None`; use the builder methods below.
    pub fn new(
        store: Arc<dyn EventStore>,
        tasks: Arc<TaskRepo>,
        projects: Arc<ProjectRepo>,
        comments: Arc<CommentRepo>,
        activity: Arc<ActivityRepo>,
        bus: EventBus,
    ) -> Self {
        Self {
            store,
            tasks,
            projects,
            comments,
            activity,
            bus,
            relations: None,
            plans: None,
            runs: None,
            run_notes: None,
            sessions: None,
            claims: None,
            work_leases: None,
            external_refs: None,
            tenant_quotas: None,
            documents: None,
            project_settings: None,
            audit_settings_validator: None,
            work_units: None,
            handoffs: None,
            capability_profiles: None,
            search_provider: None,
            lifecycle_gate: None,
            rules: None,
            evidence: None,
            artifacts: None,
            plan_only_intake: false,
            plan_run_lifecycle: tokio::sync::Mutex::new(()),
            external_key_intake: tokio::sync::Mutex::new(()),
        }
    }

    /// Enable ADR-0007 plan-only intake enforcement (default off). When on,
    /// `CreateTask` is bridged to an error, `UpdateTask` gates plan-owned
    /// fields, and `SplitTask` becomes a plan amend requiring a planned parent.
    pub fn with_plan_only_intake(mut self, enabled: bool) -> Self {
        self.plan_only_intake = enabled;
        self
    }

    /// Wire a `RelationRepo` implementation (§3.2 W2.1).
    pub fn with_relations(mut self, repo: Arc<RelationRepo>) -> Self {
        self.relations = Some(repo);
        self
    }

    /// Wire a `PlanRepository` implementation (called after W2.1 lands).
    pub fn with_plans(mut self, repo: Arc<dyn PlanRepository>) -> Self {
        self.plans = Some(repo);
        self
    }

    /// Wire a `RunRepository` implementation.
    pub fn with_runs(mut self, repo: Arc<dyn RunRepository>) -> Self {
        self.runs = Some(repo);
        self
    }

    /// Wire a `RunNoteRepo` implementation (§3.8.2).
    pub fn with_run_notes(mut self, repo: Arc<RunNoteRepo>) -> Self {
        self.run_notes = Some(repo);
        self
    }

    /// Wire a `SessionRepository` implementation.
    pub fn with_sessions(mut self, repo: Arc<dyn SessionRepository>) -> Self {
        self.sessions = Some(repo);
        self
    }

    /// Wire an `AgentClaimRepo` implementation.
    pub fn with_claims(mut self, repo: Arc<AgentClaimRepo>) -> Self {
        self.claims = Some(repo);
        self
    }

    /// Wire a `WorkLeaseRepo` implementation.
    pub fn with_work_leases(mut self, repo: Arc<WorkLeaseRepo>) -> Self {
        self.work_leases = Some(repo);
        self
    }

    /// Wire the per-project settings projection (auto-append toggles).
    pub fn with_project_settings(mut self, repo: Arc<ProjectSettingsRepo>) -> Self {
        self.project_settings = Some(repo);
        self
    }

    /// Validate `UpdateProjectSettings.audit` objects with `validator`; its
    /// error message becomes a validation error.
    pub fn with_audit_settings_validator(mut self, validator: AuditSettingsValidator) -> Self {
        self.audit_settings_validator = Some(validator);
        self
    }

    /// Wire the WorkUnit projection (P3).
    pub fn with_handoffs(mut self, repo: Arc<daruma_storage::HandoffRepo>) -> Self {
        self.handoffs = Some(repo);
        self
    }

    pub fn with_capability_profiles(
        mut self,
        repo: Arc<daruma_storage::CapabilityProfileRepo>,
    ) -> Self {
        self.capability_profiles = Some(repo);
        self
    }

    pub fn with_work_units(mut self, repo: Arc<WorkUnitRepo>) -> Self {
        self.work_units = Some(repo);
        self
    }

    /// Wire an `ExternalRefRepository` implementation.
    pub fn with_external_refs(mut self, repo: Arc<dyn ExternalRefRepository>) -> Self {
        self.external_refs = Some(repo);
        self
    }

    pub fn with_tenant_quotas(mut self, repo: Arc<TenantQuotaRepo>) -> Self {
        self.tenant_quotas = Some(repo);
        self
    }

    /// Wire a `DocumentRepo` implementation (PR1 §3-4).
    pub fn with_documents(mut self, repo: Arc<DocumentRepo>) -> Self {
        self.documents = Some(repo);
        self
    }

    /// Wire an optional search indexer. Indexing is asynchronous and best-effort.
    pub fn with_search_provider(mut self, provider: Arc<dyn SearchProvider>) -> Self {
        self.search_provider = Some(provider);
        self
    }

    /// Wire the lifecycle-rule projection (CRUD + gate reads).
    pub fn with_rules(mut self, repo: Arc<RuleRepo>) -> Self {
        self.rules = Some(repo);
        self
    }

    /// Wire the evidence-registry projection (`RecordEvidence` + gate reads).
    pub fn with_evidence(mut self, repo: Arc<EvidenceRepo>) -> Self {
        self.evidence = Some(repo);
        self
    }

    /// Wire the artifact-registry projection (P4 artifact commands).
    pub fn with_artifacts(mut self, repo: Arc<ArtifactRepo>) -> Self {
        self.artifacts = Some(repo);
        self
    }

    /// Wire a lifecycle gate (rules engine). See docs/LIFECYCLE_RULES_SPEC.md.
    pub fn with_lifecycle_gate(mut self, gate: Arc<dyn LifecycleGate>) -> Self {
        self.lifecycle_gate = Some(gate);
        self
    }

    /// Validate the command, persist resulting events, update projections, and
    /// broadcast via the event bus. Returns the persisted envelopes (with seq
    /// assigned).  Returns an empty Vec for no-op commands (e.g. SetStatus
    /// when the status is already the requested value).
    pub async fn handle(&self, cmd: Command, actor: Actor) -> Result<Vec<EventEnvelope>> {
        self.handle_with_warnings(cmd, actor)
            .await
            .map(|outcome| outcome.events)
    }

    /// Claim CAS + audit persistence entry point for transports. The storage
    /// repo commits both before this method publishes the resulting event.
    pub async fn try_acquire_claim(
        &self,
        actor: Actor,
        agent_id: AgentId,
        task_id: TaskId,
        ttl: chrono::Duration,
        session_id: Option<AgentSessionId>,
    ) -> Result<RecordedClaimOutcome> {
        let _plan_run_guard = self.plan_run_lifecycle.lock().await;
        let claims = self
            .claims
            .as_ref()
            .ok_or_else(|| CoreError::storage("claim repository not configured"))?;
        let outcome = claims
            .try_acquire_in_session_recorded(actor, agent_id, task_id, ttl, session_id)
            .await?;
        if let RecordedClaimOutcome::Acquired { event, .. } = &outcome {
            self.publish_recorded_claim_events(std::slice::from_ref(event))
                .await?;
        }
        Ok(outcome)
    }

    /// Release one exact generation and publish only when the conditional
    /// delete committed.
    pub async fn release_claim(
        &self,
        actor: Actor,
        agent_id: AgentId,
        task_id: TaskId,
        claim_id: ClaimId,
    ) -> Result<Option<EventEnvelope>> {
        let claims = self
            .claims
            .as_ref()
            .ok_or_else(|| CoreError::storage("claim repository not configured"))?;
        let event = claims
            .release_recorded(actor, agent_id, task_id, claim_id)
            .await?;
        if let Some(event) = &event {
            self.publish_recorded_claim_events(std::slice::from_ref(event))
                .await?;
        }
        Ok(event)
    }

    /// Sweep expired generations through the same mutation/audit boundary.
    pub async fn sweep_expired_claims(&self, actor: Actor) -> Result<Vec<EventEnvelope>> {
        let claims = self
            .claims
            .as_ref()
            .ok_or_else(|| CoreError::storage("claim repository not configured"))?;
        let events = claims.sweep_expired_recorded(actor).await?;
        self.publish_recorded_claim_events(&events).await?;
        Ok(events)
    }

    async fn publish_recorded_claim_events(&self, events: &[EventEnvelope]) -> Result<()> {
        for event in events {
            self.activity.apply_event(event).await?;
            self.spawn_search_index(event.clone());
            self.bus.publish(event.clone());
        }
        self.auto_append_logs(events).await;
        Ok(())
    }

    /// Run-bound claim CAS. Storage validates the authenticated run owner and
    /// active run/plan before assigning the exact claim generation.
    pub async fn try_acquire_claim_for_run(
        &self,
        actor: Actor,
        owner_agent_id: AgentId,
        run_id: RunId,
        plan_id: PlanId,
        candidate: DrainCandidate<'_>,
        ttl: chrono::Duration,
        session_id: Option<AgentSessionId>,
    ) -> Result<(NextTask, RecordedClaimOutcome)> {
        let _plan_run_guard = self.plan_run_lifecycle.lock().await;
        let claims = self
            .claims
            .as_ref()
            .ok_or_else(|| CoreError::storage("claim repository not configured"))?;
        let guarded = matches!(candidate, DrainCandidate::Expected(_));
        let (next, tx) = match candidate {
            DrainCandidate::Resolved(next) => (next, None),
            DrainCandidate::Expected(expected) => {
                let resolver =
                    NextTaskResolver {
                        plans: self
                            .plans
                            .as_deref()
                            .ok_or_else(|| CoreError::storage("plan repository not configured"))?,
                        tasks: &self.tasks,
                        claims,
                        relations: Some(self.relations.as_deref().ok_or_else(|| {
                            CoreError::storage("relation repository not configured")
                        })?),
                    };
                let mut tx = claims.begin_guarded_drain().await?;
                let next = resolver
                    .expected_on(&mut tx, plan_id, owner_agent_id, session_id, expected)
                    .await?;
                (next, Some(tx))
            }
        };
        let outcome = claims
            .try_acquire_for_run_recorded(
                actor,
                owner_agent_id,
                run_id,
                plan_id,
                next.task_id,
                ClaimId::new(),
                time::now() + ttl,
                session_id,
                tx,
            )
            .await?;
        match &outcome {
            RecordedClaimOutcome::Acquired { event, .. } => {
                self.publish_recorded_claim_events(std::slice::from_ref(event))
                    .await?;
            }
            RecordedClaimOutcome::Busy { .. } if guarded => return Err(selection_changed()),
            RecordedClaimOutcome::Busy { .. } => {}
        }
        Ok((next, outcome))
    }

    /// Like [`Self::handle`], but also returns lifecycle-gate warnings so
    /// transports can surface them in `MutationResponse.warnings`
    /// (docs/LIFECYCLE_RULES_SPEC.md §1.5). Blocked checks abort BEFORE
    /// persist with `CoreError::Conflict("rule_blocked: …")`; trigger points
    /// are derived from the built (not yet persisted) events, so every path
    /// to a transition — `SetStatus`, `CompleteTask`, bulk, drain — is
    /// covered by this single call site (spec §3, invariant 7).
    pub async fn handle_with_warnings(
        &self,
        cmd: Command,
        actor: Actor,
    ) -> Result<DispatchOutcome> {
        self.handle_with_run_owner(cmd, actor, None, false, false, None)
            .await
    }

    /// Server entry point that binds run ownership to the authenticated token
    /// identity and carries its admin capability into terminal cleanup.
    pub async fn handle_authenticated_with_warnings(
        &self,
        cmd: Command,
        actor: Actor,
        authenticated_agent_id: AgentId,
        is_admin: bool,
    ) -> Result<DispatchOutcome> {
        self.handle_with_run_owner(
            cmd,
            actor,
            Some(authenticated_agent_id),
            is_admin,
            false,
            None,
        )
        .await
    }

    /// The transport has checked both the command capability and project:write.
    pub async fn handle_with_session_evidence(
        &self,
        cmd: Command,
        actor: Actor,
        authenticated_agent_id: AgentId,
        is_admin: bool,
    ) -> Result<DispatchOutcome> {
        self.handle_with_run_owner(
            cmd,
            actor,
            Some(authenticated_agent_id),
            is_admin,
            true,
            None,
        )
        .await
    }

    /// Replay only a materialization issued in the authenticated request scope.
    pub async fn materialize_with_key(
        &self,
        cmd: Command,
        actor: Actor,
        agent: AgentId,
        is_admin: bool,
        session_evidence: bool,
        key: &MaterializeKey,
    ) -> Result<DispatchOutcome> {
        if !matches!(cmd, Command::MaterializePlan { .. }) {
            return Err(CoreError::validation("expected materialize_plan"));
        }
        let result = self
            .handle_with_run_owner(
                cmd,
                actor,
                Some(agent),
                is_admin,
                session_evidence,
                Some(WriteGuard::Materialize(key)),
            )
            .await;
        // Another handler may have committed between our receipt lookup and
        // validation (e.g. the winner's new plan now requires a plan choice).
        if result.is_err() {
            if let Some(replay) = key.lookup(self.projects.pool()).await? {
                return Ok(replay);
            }
        }
        result
    }

    pub async fn intent_with_key(
        &self,
        cmd: Command,
        actor: Actor,
        task: &Task,
        may_start: bool,
        key: &MaterializeKey,
    ) -> Result<DispatchOutcome> {
        if !matches!(&cmd, Command::AddComment { comment } if comment.task_id == task.id && comment.kind == Some(daruma_domain::CommentKind::Intent))
        {
            return Err(CoreError::validation("expected intent comment"));
        }
        self.handle_with_run_owner(
            cmd,
            actor,
            None,
            false,
            false,
            Some(WriteGuard::Intent(key, task, may_start)),
        )
        .await
    }

    pub async fn submit_claim_for_review(
        &self,
        claim: ReviewClaim,
        actor: Actor,
        summary: String,
    ) -> Result<DispatchOutcome> {
        let cmd = Command::SetStatus {
            id: claim.task,
            status: Status::InReview,
            force: false,
            override_reason: None,
            comment: Some(daruma_domain::TransitionComment {
                body: summary,
                kind: Some(daruma_domain::CommentKind::Outcome),
            }),
        };
        self.handle_with_run_owner(
            cmd,
            actor,
            Some(claim.agent),
            false,
            false,
            Some(WriteGuard::Review(&claim)),
        )
        .await
    }

    async fn handle_with_run_owner(
        &self,
        mut cmd: Command,
        actor: Actor,
        authenticated_agent_id: Option<AgentId>,
        is_admin: bool,
        session_evidence: bool,
        guard: Option<WriteGuard<'_>>,
    ) -> Result<DispatchOutcome> {
        let (key, review, intent) = match guard {
            Some(WriteGuard::Materialize(key)) => (Some(key), None, None),
            Some(WriteGuard::Review(claim)) => (None, Some(claim), None),
            Some(WriteGuard::Intent(key, task, may_start)) => {
                (Some(key), None, Some((task, may_start)))
            }
            None => (None, None, None),
        };
        // Evidence must be attributed to the authenticated principal, never to
        // a client-asserted actor: the payload actor is untrusted for
        // independence checks. The token-derived actor already carries the
        // principal (Bot → Agent, human tokens → User { id }), so only its
        // id is pinned here; the kind is not rewritten.
        let actor = match (&cmd, authenticated_agent_id) {
            (Command::RecordEvidence { .. }, Some(id)) => match actor {
                Actor::Agent { name, client, .. } => Actor::Agent { id, name, client },
                Actor::User { name, client, .. } => Actor::User {
                    id: Some(id),
                    name,
                    client,
                },
            },
            _ => actor,
        };
        let serial_external_key_intake = match &cmd {
            Command::CreateTask { task } => task
                .external_key
                .as_deref()
                .map(str::trim)
                .is_some_and(|key| !key.is_empty()),
            Command::MaterializePlan { tasks, .. } => tasks.iter().any(|task| {
                task.external_key
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|key| !key.is_empty())
            }),
            _ => false,
        };
        let _external_key_guard = if serial_external_key_intake {
            Some(self.external_key_intake.lock().await)
        } else {
            None
        };
        let plan_terminal = matches!(
            &cmd,
            Command::ArchivePlan { .. }
                | Command::DeletePlan { .. }
                | Command::SetPlanStatus {
                    status: PlanStatus::Completed | PlanStatus::Abandoned,
                    ..
                }
        );
        // ponytail: serialize commands per handler through projection updates;
        // shard by aggregate only if measured command contention requires it.
        // Reconciliation must not race task reopening or plan recomposition.
        // ponytail: атомарность авто-parent держится на одном экземпляре handler; в облаке handler на запрос → гонка может дать два корня, дальше детерминированно выбирается ранний (created_at,id). Межпроцессный лок/UNIQUE — если это станет проблемой.
        // ponytail: то же для цепочки источников (ADR-0009): два handler-а могут одновременно связать один узел с разными upstream — проекция COALESCE оставит первую связь, а проигравший получит не ту цепочку без сигнала (warning/409 не будет). Лечится тем же межпроцессным локом.
        let _plan_run_guard = self.plan_run_lifecycle.lock().await;
        if let Some(claim) = review {
            claim.check(self.projects.pool()).await?;
        }
        if let Some(key) = key {
            let replay = if let Some((task, _)) = intent {
                let mut tx = self.projects.pool().begin().await.map_err(storage_error)?;
                check_intent_project(&mut tx, task).await?;
                key.lookup(&mut *tx).await?
            } else {
                key.lookup(self.projects.pool()).await?
            };
            if let Some(outcome) = replay {
                return Ok(outcome);
            }
        }
        if self
            .is_completed_run_retry(&cmd, authenticated_agent_id)
            .await?
        {
            return Ok(DispatchOutcome {
                events: vec![],
                warnings: vec![],
            });
        }
        self.ensure_run_completion_owner(&cmd, authenticated_agent_id, is_admin)
            .await?;
        let owned_start =
            authenticated_agent_id.is_some() && matches!(&cmd, Command::StartRun { .. });
        let owned_terminal = authenticated_agent_id.is_some()
            && matches!(&cmd, Command::FailRun { .. } | Command::AbortRun { .. });
        let mut gate_override = self.lifecycle_gate.as_ref().map(|_| gate_override_of(&cmd));
        // ADR-0007 Q5: `MaterializePlan` needs each created task's
        // `source_event_id` to point at the real `PlanCreated` event id, which
        // only exists once envelopes are built below. Note the command now.
        let materialising = matches!(cmd, Command::MaterializePlan { .. });
        let adding_dependencies =
            matches!(&cmd, Command::AddPlanTask { depends_on: Some(deps), .. } if !deps.is_empty());
        let splitting = matches!(cmd, Command::SplitTask { .. });
        // ADR-0009: resolve/check the plan source under the command lock, so
        // the policy check, auto-parent lookup and plan creation are atomic.
        // `CreatePlan` with `external_ref` is an internal idempotent producer:
        // shape checks only, no policy.
        // Source-chain upserts (and `PlanSourceSet`) ride ahead of the
        // mutation in the same batch.
        // Appending to an existing plan (`plan_id`) keeps that plan's source:
        // no policy check, no new chain nodes — a differing incoming source is
        // recorded on the new tasks as a comment instead (see build_events).
        let (mut warnings, source_events) = match &mut cmd {
            Command::MaterializePlan {
                plan,
                tasks,
                plan_id: None,
            } => {
                let (mut warnings, events) = self.resolve_plan_source(plan, &actor).await?;
                if !plan.separate {
                    self.require_plan_choice(plan, &events).await?;
                }
                warnings.extend(crate::plan_source::plan_looks_raw(plan, tasks));
                (warnings, events)
            }
            Command::CreatePlan {
                plan,
                external_ref: None,
            } => self.resolve_plan_source(plan, &actor).await?,
            Command::CreatePlan { plan, .. } => {
                let (_, nodes) = crate::plan_source::prepare_plan_source(plan, &actor)?;
                let (events, warnings) = self.plan_source_events(plan, nodes, &actor).await?;
                (warnings, events)
            }
            Command::ExtendSource {
                plan_id,
                source_ref,
                source,
                upstream,
            } => {
                self.extend_source(
                    *plan_id,
                    source_ref.as_deref(),
                    source.as_ref(),
                    upstream,
                    &actor,
                )
                .await?
            }
            _ => Default::default(),
        };
        let extending = matches!(cmd, Command::ExtendSource { .. });
        let mut events = self.build_events(cmd, &actor).await?;
        // An idempotent no-op create (known `external_ref`) writes no nodes.
        if extending
            || events
                .iter()
                .any(|e| matches!(e, Event::PlanCreated { .. }))
        {
            events.splice(0..0, source_events);
        }
        for event in &mut events {
            if let Event::EvidenceRecorded { evidence } = event {
                evidence.authenticated_actor_id = authenticated_agent_id;
            }
        }
        let mut derived = Vec::new();
        for event in &events {
            use daruma_domain::EvidenceKind;
            let (id, kind, payload, at) = match event {
                Event::TaskCreated { task } if !task.acceptance_criteria.is_empty() => {
                    if !session_evidence {
                        return Err(CoreError::forbidden(
                            "task criteria require authenticated project:write",
                        ));
                    }
                    if task.acceptance_criteria.iter().any(|s| s.trim().is_empty()) {
                        return Err(CoreError::validation(
                            "acceptance criteria must contain text",
                        ));
                    }
                    let id = task
                        .id
                        .ok_or_else(|| CoreError::validation("criteria require a task id"))?;
                    if self.tasks.get(id).await?.is_some() {
                        return Err(CoreError::conflict("criteria intake requires a new task"));
                    }
                    (
                        id,
                        EvidenceKind::AcceptanceCriteriaDefined,
                        serde_json::json!({"criteria": task.acceptance_criteria}),
                        time::now(),
                    )
                }
                Event::TaskCompleted {
                    task_id,
                    completed_at,
                    completion_note: Some(note),
                } if session_evidence
                    && note
                        .result_summary
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()) =>
                {
                    let mut payload =
                        serde_json::to_value(note).map_err(|e| CoreError::serde(e.to_string()))?;
                    payload["completed_at"] = serde_json::json!(completed_at);
                    (
                        *task_id,
                        EvidenceKind::CompletionNote,
                        payload,
                        *completed_at,
                    )
                }
                _ => continue,
            };
            require_evidence(&self.evidence)?;
            derived.push(Event::EvidenceRecorded {
                evidence: daruma_domain::Evidence {
                    trust_level: "self_reported".into(),
                    id: daruma_shared::EvidenceId::new(),
                    kind,
                    scope: RuleScope::Task { id },
                    actor: ActorRef::from_actor(&actor),
                    authenticated_actor_id: authenticated_agent_id,
                    reason: payload
                        .get("reason")
                        .and_then(|s| s.as_str())
                        .unwrap_or_default()
                        .into(),
                    payload,
                    recorded_at: at,
                    task_id: Some(id),
                    project_id: None,
                    plan_id: None,
                    run_id: None,
                    artifact_id: None,
                    rule_id: None,
                    target: (kind == EvidenceKind::CompletionNote)
                        .then(|| EvidenceKind::COMPLETED_TRANSITION.to_owned()),
                    doc_version: None,
                    superseded_by: None,
                },
            });
        }
        events.extend(derived);
        self.append_plan_reconciliations(&mut events).await?;
        if events.is_empty() {
            if review.is_some() {
                return Err(CoreError::conflict("review transition changed"));
            }
            return Ok(DispatchOutcome {
                events: vec![],
                warnings: vec![],
            });
        }

        // The comment precedes its implicit transition, including the rule audit.
        let mut comment_events = Vec::new();
        let blocked_start = |err: CoreError| daruma_api_dto::MutationWarning {
            code: "implicit_status_blocked".into(),
            message: format!("task stays todo: implicit move to in_progress refused: {err}"),
            details: serde_json::json!({"task_id": intent.map(|(task, _)| task.id), "status":"todo","target":"in_progress"}),
        };
        if let Some((task, may_start)) = intent {
            comment_events = std::mem::take(&mut events);
            if may_start && task.status == Status::Todo {
                gate_override = Some(crate::lifecycle_gate::GateOverride {
                    force: true,
                    override_reason: None,
                });
                match self
                    .emit_status_transition_events(task, Status::InProgress, &actor, time::now())
                    .await
                {
                    Ok(start) => events = start,
                    Err(err) => warnings.push(blocked_start(err)),
                }
            }
        }

        // Rule-engine audit trail: a `RuleFired` event per acting rule. Only
        // warnings/blocks act, so `Allowed` decisions add nothing — an
        // unconstrained workspace stays silent (spec §1.5; task risk note).
        let mut rule_audit: Vec<Event> = Vec::new();
        let mut rule_metrics = Vec::new();
        if let Some(gate) = &self.lifecycle_gate {
            let gate_override = gate_override.unwrap_or_default();
            for check in derive_gate_checks(&events) {
                let (decision, observations) =
                    match gate.check_observed(&actor, &check, &gate_override).await {
                        Err(err) if intent.is_some() => {
                            warnings.push(blocked_start(err));
                            events.clear();
                            break;
                        }
                        other => other?,
                    };
                rule_metrics.extend(observations.into_iter().map(|observation| {
                    use daruma_events::event::{
                        OperationalEventType, OperationalMetric, OperationalOutcome,
                    };
                    Event::OperationalMetricRecorded {
                        metric: OperationalMetric {
                            ts: time::now(),
                            event_type: OperationalEventType::Step,
                            run_id: check.run_id.map(|id| id.to_string()).unwrap_or_default(),
                            node_id: Some(observation.rule_id.to_string()),
                            layer: "daruma".into(),
                            name: "rule.advisory_evaluated".into(),
                            outcome: OperationalOutcome::Ok,
                            latency_ms: 0,
                            tokens: None,
                            retry_count: 0,
                            error_class: None,
                            stuck_reason: None,
                            attrs: serde_json::json!({
                                "rule_id": observation.rule_id,
                                "rule_key": observation.rule_key,
                                "rule_revision": observation.rule_revision,
                                "triggered": observation.triggered,
                                "trigger": check.trigger.as_str(),
                                "project_id": check.project_id,
                                "plan_id": check.plan_id,
                                "task_id": check.task_id,
                            }),
                        },
                    }
                }));
                match decision {
                    GateDecision::Allowed => {}
                    GateDecision::Warning(mut batch) => {
                        rule_audit.extend(rule_fired_events(
                            &check,
                            &actor,
                            EventRuleDecision::Warning,
                            None,
                            batch.iter().map(|w| (&w.details, w.message.as_str())),
                        ));
                        warnings.append(&mut batch);
                    }
                    GateDecision::Overridden {
                        mut overridden,
                        warnings: mut batch,
                        reason,
                    } => {
                        // A bypassed `required` rule is audited as
                        // `overridden` with its reason, never as a warning:
                        // otherwise the log cannot tell a bypass of a mandatory
                        // rule from an ignored recommendation (spec §1.6).
                        rule_audit.extend(rule_fired_events(
                            &check,
                            &actor,
                            EventRuleDecision::Warning,
                            None,
                            batch.iter().map(|w| (&w.details, w.message.as_str())),
                        ));
                        rule_audit.extend(rule_fired_events(
                            &check,
                            &actor,
                            EventRuleDecision::Overridden,
                            Some(&reason),
                            overridden.iter().map(|w| (&w.details, w.message.as_str())),
                        ));
                        warnings.append(&mut batch);
                        warnings.append(&mut overridden);
                    }
                    GateDecision::Blocked { message, details } => {
                        // Persist the block's audit trail before aborting, so a
                        // rejected transition is still visible in the event log
                        // / webhooks even though the mutation never lands.
                        let blocked = blocked_outcomes(&details, &message);
                        let mut audit = rule_fired_events(
                            &check,
                            &actor,
                            EventRuleDecision::Blocked,
                            None,
                            blocked.iter().map(|(d, m)| (d, m.as_str())),
                        );
                        audit.splice(0..0, rule_metrics.drain(..));
                        // Keep the human message first and append the
                        // machine-readable unblock hints (when the gate
                        // provides them) so the caller knows exactly which
                        // evidence satisfies each blocking rule. Code stays
                        // `conflict`, the `rule_blocked:` prefix is unchanged.
                        let hint = match details.get("unblock") {
                            Some(unblock) => format!(" | unblock: {unblock}"),
                            None => String::new(),
                        };
                        if intent.is_some() {
                            rule_audit = audit;
                            warnings.push(blocked_start(CoreError::conflict(format!(
                                "rule_blocked: {message}{hint}"
                            ))));
                            events.clear();
                            break;
                        }
                        if !audit.is_empty() {
                            let envs = audit
                                .into_iter()
                                .map(|payload| EventEnvelope::new(actor.clone(), payload))
                                .collect();
                            let persisted = self.store.append_batch(envs).await?;
                            for env in &persisted {
                                self.activity.apply_event(env).await?;
                                self.spawn_search_index(env.clone());
                                self.bus.publish(env.clone());
                            }
                        }
                        return Err(CoreError::conflict(format!(
                            "rule_blocked: {message}{hint}"
                        )));
                    }
                }
            }
        }

        // Audit events ride ahead of the mutation they describe (same actor),
        // so a subscriber sees "rule warned" then the transition it warned on.
        let mut envelopes: Vec<EventEnvelope> = comment_events
            .into_iter()
            .chain(rule_audit)
            .chain(events)
            .chain(rule_metrics)
            .map(|payload| EventEnvelope::new(actor.clone(), payload))
            .collect();

        if materialising {
            relink_materialised_provenance(&mut envelopes);
        }
        if splitting {
            relink_split_provenance(&mut envelopes);
        }

        let task_lifecycle = envelopes.iter().any(|envelope| {
            matches!(
                envelope.payload,
                Event::TaskClosed { .. } | Event::TaskReopened { .. } | Event::TaskDeleted { .. }
            )
        });

        if intent.is_some() {
            let mut logs = Vec::new();
            for env in &envelopes {
                if let Some(payload) = self.auto_log_event(env).await {
                    logs.push(EventEnvelope::new(Actor::user(), payload));
                }
            }
            envelopes.extend(logs);
        }
        if materialising || adding_dependencies || review.is_some() || intent.is_some() {
            let pool = self.projects.pool();
            let mut tx = pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(storage_error)?;
            if let Some(claim) = review {
                claim.check(&mut *tx).await?;
            }
            let current_task = if let Some((task, _)) = intent {
                let current = check_intent_project(&mut tx, task).await?;
                Some((task, current))
            } else {
                None
            };
            if let Some(key) = key {
                if let Some(outcome) = key.lookup(&mut *tx).await? {
                    return Ok(outcome);
                }
                // Older REST materializations stored only the last event. Its scope
                // and payload cannot be verified, so a rolling upgrade must not rerun it.
                let legacy: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM processed_command_ids WHERE client_command_id=? AND julianday(created_at)>julianday('now','-7 days'))")
                    .bind(key.id.to_string()).fetch_one(&mut *tx).await.map_err(storage_error)?;
                if legacy {
                    return Err(CoreError::conflict("client_command_id_legacy_receipt"));
                }
            }
            if current_task.is_some_and(|(before, current)| {
                before.updated_event_id != current.updated_event_id
                    || before.status != current.status
            }) {
                return Err(CoreError::conflict("task changed before intent comment"));
            }
            let mut events = Vec::with_capacity(envelopes.len());
            for envelope in envelopes {
                if let Event::CommentAdded { comment } = &envelope.payload {
                    if intent.is_some()
                        && sqlx::query_scalar::<_, bool>(
                            "SELECT EXISTS(SELECT 1 FROM comments WHERE id=?)",
                        )
                        .bind(comment.id.to_string())
                        .fetch_one(&mut *tx)
                        .await
                        .map_err(storage_error)?
                    {
                        return Err(CoreError::conflict("comment id already exists"));
                    }
                }
                if let Event::TaskCreated { task } = &envelope.payload {
                    let id = task
                        .id
                        .ok_or_else(|| CoreError::validation("materialized task requires id"))?;
                    let exists: bool =
                        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?)")
                            .bind(id.to_string())
                            .fetch_one(&mut *tx)
                            .await
                            .map_err(storage_error)?;
                    if exists {
                        return Err(CoreError::conflict(format!("task {id} already exists")));
                    }
                }
                if let Event::PlanTaskAdded {
                    plan_id,
                    task_id,
                    depends_on,
                    ..
                } = &envelope.payload
                {
                    for dep in depends_on {
                        RelationRepo::check_dependency(&mut tx, Some(*plan_id), *dep, *task_id)
                            .await?;
                    }
                }
                let event = daruma_storage::SqliteEventStore::append_tx(&mut tx, envelope).await?;
                self.tasks.apply_event_tx(&mut tx, &event).await?;
                self.comments.apply_event_tx(&mut tx, &event).await?;
                self.activity.apply_event_tx(&mut tx, &event).await?;
                daruma_storage::PlanRepo::apply_materialize_tx(&mut tx, &event).await?;
                match &event.payload {
                    Event::TaskLinked {
                        relation_id,
                        from,
                        to,
                        kind,
                        actor,
                        occurred_at,
                    } => {
                        RelationRepo::insert_on(
                            &mut tx,
                            &Relation {
                                id: *relation_id,
                                from: *from,
                                to: *to,
                                kind: *kind,
                                created_by: actor.clone(),
                                created_at: *occurred_at,
                            },
                        )
                        .await?;
                    }
                    Event::EvidenceRecorded { evidence } => {
                        EvidenceRepo::insert_on(&mut *tx, evidence).await?
                    }
                    Event::DocumentContentAppended {
                        document_id,
                        append,
                        at,
                    } if intent.is_some() => {
                        self.documents
                            .as_ref()
                            .ok_or_else(|| CoreError::storage("document repository unavailable"))?
                            .append_content_tx(&mut tx, &event, *document_id, append, *at)
                            .await?;
                    }
                    Event::TaskStatusChanged { .. } if review.is_some() || intent.is_some() => {}
                    Event::SourceUpserted { .. }
                    | Event::PlanSourceSet { .. }
                    | Event::PlanCreated { .. }
                    | Event::PlanStatusChanged { .. }
                    | Event::TaskCreated { .. }
                    | Event::TaskUpdated { .. }
                    | Event::PlanTaskAdded { .. }
                    | Event::PlanModifiedByHuman { .. }
                    | Event::TaskCommented { .. }
                    | Event::CommentAdded { .. }
                    | Event::OperationalMetricRecorded { .. }
                    | Event::RuleFired { .. } => {}
                    _ => return Err(CoreError::storage("unsupported materialize projection")),
                }
                events.push(event);
            }
            let outcome = DispatchOutcome { events, warnings };
            if let Some(key) = key {
                let json =
                    serde_json::to_string(&outcome).map_err(|e| CoreError::serde(e.to_string()))?;
                sqlx::query("DELETE FROM materialize_receipts WHERE expires_at <= unixepoch()")
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error)?;
                sqlx::query("INSERT INTO materialize_receipts(scope,client_command_id,fingerprint,result_json,expires_at) VALUES(?,?,?,?,unixepoch()+604800)")
                    .bind(&key.scope).bind(key.id.to_string()).bind(&key.fingerprint).bind(json)
                    .execute(&mut *tx).await.map_err(storage_error)?;
            }
            tx.commit().await.map_err(storage_error)?;
            for event in &outcome.events {
                self.spawn_search_index(event.clone());
                self.bus.publish(event.clone());
            }
            if intent.is_none() {
                self.auto_append_logs(&outcome.events).await;
            }
            return Ok(outcome);
        }

        let persisted = if owned_start {
            self.claims
                .as_ref()
                .ok_or_else(|| CoreError::storage("claim repository not configured"))?
                .record_run_started(authenticated_agent_id.unwrap(), envelopes)
                .await?
        } else if owned_terminal {
            self.claims
                .as_ref()
                .ok_or_else(|| CoreError::storage("claim repository not configured"))?
                .record_run_terminal(
                    actor.clone(),
                    authenticated_agent_id.unwrap(),
                    is_admin,
                    envelopes,
                )
                .await?
        } else if task_lifecycle && self.claims.is_some() {
            self.claims
                .as_ref()
                .unwrap()
                .record_task_lifecycle(actor.clone(), envelopes)
                .await?
        } else if plan_terminal && self.claims.is_some() {
            self.claims
                .as_ref()
                .unwrap()
                .record_plan_terminal(actor.clone(), authenticated_agent_id, is_admin, envelopes)
                .await?
        } else {
            self.store.append_batch(envelopes).await?
        };

        for env in &persisted {
            self.tasks.apply_event(env).await?;
            self.projects.apply_event(env).await?;
            self.comments.apply_event(env).await?;
            self.activity.apply_event(env).await?;
            if let Some(relations) = &self.relations {
                relations.apply_event(&env.payload).await;
            }
            if let Some(plans) = &self.plans {
                plans.apply_event(env).await?;
            }
            if let Some(runs) = &self.runs {
                runs.apply_event(env).await?;
            }
            if let Some(run_notes) = &self.run_notes {
                run_notes.apply_event(env).await?;
            }
            if let Some(sessions) = &self.sessions {
                sessions.apply_event(env).await?;
            }
            if let Some(claims) = &self.claims {
                claims.apply_event(env).await?;
            }
            if let Some(work_leases) = &self.work_leases {
                work_leases.apply_event(env).await?;
            }
            if let Some(ext) = &self.external_refs {
                ext.apply_event(env).await?;
            }
            if let Some(documents) = &self.documents {
                documents.apply_event(env).await?;
            }
            if let Some(settings) = &self.project_settings {
                settings.apply_event(env).await?;
            }
            // Capability profiles read the unit's owner, which the work-unit
            // projector clears on completion/release — so profiles fold their
            // signal first (P6).
            if let Some(profiles) = &self.capability_profiles {
                profiles.apply_event(env).await?;
            }
            if let Some(work_units) = &self.work_units {
                work_units.apply_event(env).await?;
            }
            if let Some(handoffs) = &self.handoffs {
                handoffs.apply_event(env).await?;
            }
            if let Some(rules) = &self.rules {
                rules.apply_event(env).await?;
            }
            if let Some(evidence) = &self.evidence {
                evidence.apply_event(env).await?;
            }
            if let Some(artifacts) = &self.artifacts {
                artifacts.apply_event(env).await?;
            }
            self.spawn_search_index(env.clone());
            self.bus.publish(env.clone());
        }

        // Best-effort auto-append into the project's Interview / Human Log
        // documents (toggleable per project, ON by default). Never fails the
        // command; emits its own DocumentContentAppended events.
        self.auto_append_logs(&persisted).await;

        Ok(DispatchOutcome {
            events: persisted,
            warnings,
        })
    }

    // ── helpers ───────────────────────────────────────────────────────────────

    /// Reconcile only aggregates touched by this command. Overlay its pending
    /// transitions on the read model so task and plan closure commit together.
    async fn append_plan_reconciliations(&self, events: &mut Vec<Event>) -> Result<()> {
        use std::collections::{HashMap, HashSet, VecDeque};
        let Some(plans) = &self.plans else {
            return Ok(());
        };
        let mut candidates = VecDeque::new();
        let mut task_statuses = HashMap::new();
        let mut plan_statuses = HashMap::new();
        let mut ended_runs = HashSet::new();
        for event in events.iter() {
            match event {
                Event::TaskStatusChanged { task_id, to, .. } => {
                    task_statuses.insert(*task_id, *to);
                    if to.is_terminal() {
                        candidates.extend(plans.list_plans_for_task(*task_id).await?);
                    }
                }
                Event::PlanStatusChanged { plan_id, to, .. } => {
                    plan_statuses.insert(*plan_id, *to);
                    if matches!(to, PlanStatus::Completed | PlanStatus::Abandoned) {
                        if let Some(plan) = plans.get(*plan_id).await? {
                            candidates.extend(plan.parent_plan_id);
                        }
                    }
                }
                Event::PlanArchived { plan_id, .. } => {
                    plan_statuses.insert(*plan_id, PlanStatus::Abandoned);
                    if let Some(plan) = plans.get(*plan_id).await? {
                        candidates.extend(plan.parent_plan_id);
                    }
                }
                Event::RunCompleted { run_id, .. }
                | Event::RunFailed { run_id, .. }
                | Event::RunAborted { run_id, .. } => {
                    ended_runs.insert(*run_id);
                    if let Some(runs) = &self.runs {
                        if let Some(run) = runs.get(*run_id).await? {
                            candidates.push_back(run.plan_id);
                        }
                    }
                }
                _ => {}
            }
        }

        while let Some(plan_id) = candidates.pop_front() {
            let Some(plan) = plans.get(plan_id).await? else {
                continue;
            };
            let status = plan_statuses.get(&plan_id).copied().unwrap_or(plan.status);
            if status != PlanStatus::Active || plan.archived_at.is_some() {
                continue;
            }
            let mut member_statuses = vec![];
            for member in plans.list_plan_tasks_ordered(plan_id).await? {
                member_statuses.push(match self.tasks.get(member.task_id).await? {
                    Some(task) => Some(task_statuses.get(&task.id).copied().unwrap_or(task.status)),
                    None => None,
                });
            }
            let child_statuses = plans
                .list_children(plan_id)
                .await?
                .into_iter()
                .map(|child| {
                    plan_statuses
                        .get(&child.id)
                        .copied()
                        .unwrap_or(child.status)
                })
                .collect::<Vec<_>>();
            if !crate::plan_readiness::plan_ready_to_close(member_statuses, child_statuses) {
                continue;
            }
            if let Some(runs) = &self.runs {
                if runs
                    .list_active_for_plan(plan_id)
                    .await?
                    .iter()
                    .any(|run| !ended_runs.contains(&run.id))
                {
                    continue;
                }
            }
            events.push(Event::PlanStatusChanged {
                plan_id,
                from: plan.status,
                to: PlanStatus::Completed,
            });
            plan_statuses.insert(plan_id, PlanStatus::Completed);
            candidates.extend(plan.parent_plan_id);
        }
        Ok(())
    }

    /// Build the events for transitioning a single task to `to`, including
    /// the side-effects: blocker rejection, `TaskReopened`/`TaskClosed`,
    /// downstream `TaskUnblocked` cascade, and `Blocks → WasBlocking`
    /// migration on outgoing edges.
    ///
    /// Returns an empty vec when `task.status == to` (no-op). Used by both
    /// `Command::SetStatus` and `Command::BulkSetStatus` so the two paths
    /// stay in lockstep.
    async fn emit_status_transition_events(
        &self,
        task: &Task,
        to: Status,
        actor: &Actor,
        now: daruma_shared::Timestamp,
    ) -> Result<Vec<Event>> {
        self.ensure_direct_status_write(task.id, to).await?;
        self.status_transition_events(task, to, actor, now).await
    }

    /// ADR-0011 п.2: a pipeline-managed task (one with
    /// `metadata_json.pipeline_position`) changes canonical status only via
    /// `Command::AdvancePipeline`; direct writes are rejected except
    /// cancelling. Tasks without a position are unaffected.
    async fn ensure_direct_status_write(&self, id: TaskId, to: Status) -> Result<()> {
        let position = self.tasks.pipeline_position(id).await?;
        if daruma_domain::direct_status_write_allowed(position.as_ref(), to) {
            return Ok(());
        }
        let position = position.expect("rejected only for a managed task");
        Err(CoreError::conflict(format!(
            "pipeline_managed: task {id} is at workflow_policy stage {} ({}); its \
             status is derived from the pipeline position and changes only through \
             advance_pipeline (direct writes allow only cancelled)",
            position.stage_index, position.role
        )))
    }

    /// Pass completion contract (EXECUTOR-LOOP §«Pass completion contract»,
    /// postconditions 1–3): a run completes only when none of its steps is
    /// open and every step finished `done` is backed by a handoff transition
    /// of its task recorded after the step started. Reads the committed
    /// `run_steps` and `activity` projections, so the decision does not depend
    /// on which handler instance appended the steps or the transitions.
    /// Runs without steps (research, plan inspection) stay compatible.
    async fn ensure_run_postconditions(
        &self,
        run_id: RunId,
        runs: &dyn RunRepository,
    ) -> Result<()> {
        for step in runs.list_steps(run_id).await? {
            let task_id = step.task_id;
            if step.finished_at.is_none() {
                return Err(CoreError::conflict(format!(
                    "run_postcondition_unmet: run {run_id} still has an open step for task \
                     {task_id}; finish it with run_finish_step (done after the handoff \
                     transition, failed otherwise) before run_complete"
                )));
            }
            let done = step
                .outcome
                .as_ref()
                .and_then(|o| o.get("kind"))
                .and_then(|k| k.as_str())
                == Some("done");
            if done
                && !self
                    .handoff_recorded_since(task_id, step.started_at)
                    .await?
            {
                return Err(CoreError::conflict(format!(
                    "run_postcondition_unmet: run {run_id} step for task {task_id} finished \
                     done, but the task has no handoff transition (in_review, done, review \
                     reject in_review→todo, or advance_pipeline) since the step started at {}; \
                     record the transition first, or finish the step failed and abort the run",
                    step.started_at.to_rfc3339()
                )));
            }
        }
        Ok(())
    }

    /// Pass completion contract, postcondition 4: a `CompleteRun` repeated by
    /// the authenticated owner of an already `Completed` run (lost response)
    /// is a no-op success. Any other caller, an unauthenticated one, or a
    /// `Failed`/`Aborted` run falls through to the regular `run is not
    /// active` conflict.
    async fn is_completed_run_retry(
        &self,
        cmd: &Command,
        authenticated_agent_id: Option<AgentId>,
    ) -> Result<bool> {
        let (Command::CompleteRun { run_id }, Some(caller), Some(runs), Some(claims)) =
            (cmd, authenticated_agent_id, &self.runs, &self.claims)
        else {
            return Ok(false);
        };
        let completed = runs
            .get(*run_id)
            .await?
            .is_some_and(|run| run.status == RunStatus::Completed);
        Ok(completed && claims.run_owner(*run_id).await? == Some(caller))
    }

    /// docs/PLAN_RECONCILIATION.md: an open run holds its plan open until its
    /// own completion, so an authenticated `CompleteRun` is gated on the run's
    /// owner like `FailRun` / `AbortRun`: another agent gets `forbidden`
    /// unless it is an admin. A run without a recorded owner (started on an
    /// unauthenticated path, or before migration 0054) proves no caller's
    /// ownership, so — as fail/abort cleanup in `AgentClaimRepo` — only an
    /// admin may complete it.
    /// The owner row is written once with `RunStarted` and read under the
    /// plan/run lifecycle lock, so the check cannot race a concurrent start.
    ///
    /// Trust boundary: the unauthenticated entry (`handle`, no token
    /// identity) is in-process only — sweepers, the desktop executor, tests.
    /// Network entries reach run commands solely through the typed
    /// authenticated endpoints; `/v1/commands` and WS dispatch refuse them
    /// (`guarded_command_reason`), so that entry skips this check.
    async fn ensure_run_completion_owner(
        &self,
        cmd: &Command,
        authenticated_agent_id: Option<AgentId>,
        is_admin: bool,
    ) -> Result<()> {
        let (Command::CompleteRun { run_id }, Some(caller), Some(runs), Some(claims)) =
            (cmd, authenticated_agent_id, &self.runs, &self.claims)
        else {
            return Ok(());
        };
        // A missing or terminal run keeps its `not_found` / `run is not
        // active` answer from build_events; the owner row outlives the run.
        let active = runs
            .get(*run_id)
            .await?
            .is_some_and(|run| run.status == RunStatus::Active);
        if !active {
            return Ok(());
        }
        match claims.run_owner(*run_id).await? {
            _ if is_admin => Ok(()),
            Some(owner) if owner == caller => Ok(()),
            Some(_) => Err(CoreError::forbidden("run is owned by another agent")),
            None => Err(CoreError::forbidden("run has no authenticated owner")),
        }
    }

    /// Whether the task's history holds a handoff transition at or after
    /// `since`: a status change into `in_review`/`done`, a review reject
    /// `in_review → todo`, or a pipeline position change (`AdvancePipeline`,
    /// the only status path of a pipeline-managed task). A later reject or
    /// reopen does not erase an earlier handoff.
    async fn handoff_recorded_since(
        &self,
        task_id: TaskId,
        since: daruma_shared::Timestamp,
    ) -> Result<bool> {
        let mut cursor = None;
        loop {
            let (rows, next, has_more) = self
                .activity
                .list_for_task(task_id, cursor, 500, None)
                .await?;
            for row in rows.iter().filter(|r| r.occurred_at >= since) {
                let handoff = match row.field.as_deref() {
                    Some("status") => {
                        let to = row.new_value.as_deref();
                        to == Some(Status::InReview.as_str())
                            || to == Some(Status::Done.as_str())
                            || (row.old_value.as_deref() == Some(Status::InReview.as_str())
                                && to == Some(Status::Todo.as_str()))
                    }
                    _ => row
                        .new_value
                        .as_deref()
                        .and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok())
                        .is_some_and(|patch| {
                            patch.get("pipeline_position").is_some_and(|p| !p.is_null())
                        }),
                };
                if handoff {
                    return Ok(true);
                }
            }
            if !has_more {
                return Ok(false);
            }
            cursor = next;
        }
    }

    /// The task an `AdvancePipeline`/`ClosePipelineStage` acts on; a cancelled
    /// task has left its pipeline.
    async fn pipeline_task(&self, id: TaskId) -> Result<Task> {
        let task = self
            .tasks
            .get(id)
            .await?
            .ok_or_else(|| CoreError::not_found(format!("task {id}")))?;
        if task.status == Status::Cancelled {
            return Err(CoreError::conflict(format!(
                "pipeline_cancelled: task {id} is cancelled"
            )));
        }
        Ok(task)
    }

    /// ADR-0011 п.2: the single status derivation of a pipeline-managed task
    /// — record `position` and move to `canonical_status(position)`. Callers
    /// check the fan-in barrier first (ADR-0011 п.4).
    async fn advance_pipeline_events(
        &self,
        task: &Task,
        position: daruma_domain::PipelinePosition,
        actor: &Actor,
    ) -> Result<Vec<Event>> {
        validate_pipeline_target(&position)?;
        let to = daruma_domain::canonical_status(&position);
        let mut events = vec![Event::TaskUpdated {
            task_id: task.id,
            patch: daruma_domain::TaskPatch {
                pipeline_position: Some(position),
                ..Default::default()
            },
        }];
        events.extend(
            self.status_transition_events(task, to, actor, time::now())
                .await?,
        );
        Ok(events)
    }

    async fn status_transition_events(
        &self,
        task: &Task,
        to: Status,
        actor: &Actor,
        now: daruma_shared::Timestamp,
    ) -> Result<Vec<Event>> {
        let id = task.id;
        if task.status == to {
            return Ok(vec![]);
        }
        let from = task.status;

        // Blocker check: when transitioning to Done, reject if any active
        // (non-Done) blocker exists.
        if to == Status::Done {
            if let Some(relations) = &self.relations {
                let blocked_by =
                    relation_enforcement::list_active_blockers(relations, &self.tasks, id).await?;
                if !blocked_by.is_empty() {
                    return Err(CoreError::conflict(format!(
                        "task_blocked: task {id} blocked by {} task(s): {:?}",
                        blocked_by.len(),
                        blocked_by
                    )));
                }
            }
        }

        let mut events = vec![Event::TaskStatusChanged {
            task_id: id,
            from,
            to,
        }];
        if from.is_terminal() && !to.is_terminal() {
            events.push(Event::TaskReopened {
                task_id: id,
                by: actor.clone(),
                at: now,
            });
        } else if !from.is_terminal() && to.is_terminal() {
            events.push(Event::TaskClosed {
                task_id: id,
                by: actor.clone(),
                at: now,
            });
        }

        // Downstream cascade + Blocks→WasBlocking migration when reaching Done.
        if to == Status::Done {
            if let Some(relations) = &self.relations {
                let to_unblock =
                    relation_enforcement::list_downstream_to_unblock(relations, &self.tasks, id)
                        .await?;
                for task_id in to_unblock {
                    events.push(Event::TaskUnblocked {
                        task_id,
                        unblocked_by: id,
                        occurred_at: now,
                    });
                }

                // §3.7.2 / LIN A.3: convert every active `Blocks` edge outgoing
                // from `id` to `WasBlocking` for audit.
                let outgoing = relations.list_blocks_targets(id).await?;
                for rel in outgoing {
                    relations
                        .update_kind(rel.id, daruma_domain::RelationKind::WasBlocking)
                        .await?;
                    events.push(Event::TaskRelationKindChanged {
                        relation_id: rel.id,
                        from: rel.from,
                        to: rel.to,
                        from_kind: daruma_domain::RelationKind::Blocks,
                        to_kind: daruma_domain::RelationKind::WasBlocking,
                        occurred_at: now,
                    });
                }
            }
        }

        if to.is_terminal() {
            events.extend(self.close_task_documents(id, to, now).await?);
        }

        Ok(events)
    }

    /// Barrier cascade (task 019f6ad2; canon daruma invariant 5 — "живой
    /// документ ⇔ живой якорь"): a task reaching a terminal status closes
    /// its own `Draft`/`Active` documents in the same command. `Done`
    /// freezes them (still readable, no longer live); `Cancelled` archives
    /// them outright. Returns `[]` when the document repository isn't
    /// configured, `to` isn't terminal, or the task has no live documents.
    /// Shared by `Command::SetStatus`/`BulkSetStatus` (via
    /// `emit_status_transition_events`) and `Command::CompleteTask`, which
    /// builds its `Done` transition independently.
    async fn close_task_documents(
        &self,
        task_id: TaskId,
        to: Status,
        now: daruma_shared::Timestamp,
    ) -> Result<Vec<Event>> {
        let Some(documents) = &self.documents else {
            return Ok(vec![]);
        };
        let target = match to {
            Status::Done => daruma_domain::DocumentStatus::Frozen,
            Status::Cancelled => daruma_domain::DocumentStatus::Archived,
            _ => return Ok(vec![]),
        };
        let live_docs = documents.list_live_by_task(task_id).await?;
        Ok(live_docs
            .into_iter()
            .map(|doc| Event::DocumentStatusChanged {
                document_id: doc.id,
                from: doc.status,
                to: target,
                at: now,
            })
            .collect())
    }

    /// Shared command-boundary guard for the existing Draft/Active lifecycle.
    /// Non-live documents may be cleaned up without resolving a missing anchor.
    async fn require_live_document_anchor(
        &self,
        status: daruma_domain::DocumentStatus,
        task_id: Option<TaskId>,
    ) -> Result<()> {
        if matches!(
            status,
            daruma_domain::DocumentStatus::Draft | daruma_domain::DocumentStatus::Active
        ) {
            let task_id =
                task_id.ok_or_else(|| CoreError::validation("live document requires a task_id"))?;
            let task = self
                .tasks
                .get(task_id)
                .await?
                .ok_or_else(|| CoreError::not_found(format!("task {task_id}")))?;
            if task.status.is_terminal() {
                return Err(CoreError::validation(
                    "live document requires a non-terminal task",
                ));
            }
        }
        Ok(())
    }

    /// Return the first active run_id for a plan, if any.
    async fn active_run_for_plan(&self, plan_id: PlanId) -> Option<RunId> {
        let run_repo = self.runs.as_ref()?;
        run_repo
            .list_active_for_plan(plan_id)
            .await
            .ok()?
            .into_iter()
            .next()
            .map(|r| r.id)
    }

    /// §3.7.4 — liveness watchdog tick. For each active run that breaches the
    /// ack/idle thresholds, emit `RunUnresponsive` / `RunStale` exactly once
    /// (subsequent ticks skip rows where the corresponding `*_at` column is
    /// already non-null). Run status is *not* changed; this is signal-only.
    ///
    /// Returns the total number of liveness events emitted on this tick.
    pub async fn tick_liveness(
        &self,
        now: daruma_shared::Timestamp,
        ack_secs: u64,
        idle_secs: u64,
    ) -> Result<usize> {
        let Some(runs) = self.runs.as_ref() else {
            return Ok(0);
        };

        let mut emitted = 0usize;

        let unresponsive = runs
            .list_unresponsive_candidates(std::time::Duration::from_secs(ack_secs), now)
            .await?;
        for run_id in unresponsive {
            self.persist_signal_event(Event::RunUnresponsive { run_id, at: now })
                .await?;
            emitted += 1;
        }

        let stale = runs
            .list_stale_candidates(std::time::Duration::from_secs(idle_secs), now)
            .await?;
        for run_id in stale {
            self.persist_signal_event(Event::RunStale { run_id, at: now })
                .await?;
            emitted += 1;
        }

        Ok(emitted)
    }

    /// Due-date watchdog: emit `TaskDueElapsed` (webhook kind `task.due`)
    /// for every active task whose `due_at` has passed and that has not
    /// been notified for this deadline value yet. Returns the number of
    /// events emitted. Idempotent per (task, due_at): the projection in
    /// `task_due_notifications` dedupes across ticks and restarts.
    pub async fn tick_due_tasks(&self, now: daruma_shared::Timestamp) -> Result<usize> {
        let due = self.tasks.list_due_unnotified(now, 100).await?;
        let mut emitted = 0usize;
        for (task_id, due_at) in due {
            self.persist_signal_event(Event::TaskDueElapsed {
                task_id,
                due_at,
                at: now,
            })
            .await?;
            emitted += 1;
        }
        Ok(emitted)
    }

    /// Sweep backstop (task 019f6ad2; canon daruma invariant 5 — "живой
    /// документ ⇔ живой якорь"): archives every live (`Draft`/`Active`)
    /// document whose anchor is missing (`task_id = None`, a legacy
    /// pre-barrier row) or whose anchor task is gone or terminal — cases the
    /// closure cascade in [`Self::close_task_documents`] never saw (the task
    /// was deleted rather than closed, a crash landed between the task
    /// transition and the cascade, or a row was edited directly). Returns
    /// the number of documents archived. Idempotent: a document already
    /// archived by a previous sweep or the cascade is not a candidate again.
    pub async fn sweep_orphan_documents(&self, now: daruma_shared::Timestamp) -> Result<usize> {
        let Some(documents) = &self.documents else {
            return Ok(0);
        };
        let candidates = documents.list_sweep_candidates().await?;
        let mut swept = 0usize;
        for doc in candidates {
            self.persist_signal_event(Event::DocumentStatusChanged {
                document_id: doc.id,
                from: doc.status,
                to: daruma_domain::DocumentStatus::Archived,
                at: now,
            })
            .await?;
            swept += 1;
        }
        Ok(swept)
    }

    /// Route freshly persisted events into the project's `Interview` (agent
    /// activity) / `Human Log` (human milestones) documents, when they
    /// exist (`CreateProject` no longer seeds them), honoring the
    /// per-project [`AutoAppendSettings`] toggles (ON by default).
    /// Best-effort: failures are logged, never propagated, so
    /// observability cannot break a command. Document and settings events
    /// themselves are excluded to prevent recursion.
    ///
    /// [`AutoAppendSettings`]: daruma_domain::AutoAppendSettings
    async fn auto_append_logs(&self, persisted: &[EventEnvelope]) {
        for env in persisted {
            if let Some(event) = self.auto_log_event(env).await {
                if let Err(e) = self.persist_signal_event(event).await {
                    tracing::warn!(err = %e, "auto-append: write failed");
                }
            }
        }
    }

    async fn auto_log_event(&self, env: &EventEnvelope) -> Option<Event> {
        let documents = self.documents.as_ref()?;
        let (project_id, kind, line) = self.render_log_line(env).await?;
        let enabled = match &self.project_settings {
            Some(repo) => {
                let settings = repo.auto_append(project_id).await.unwrap_or_default();
                match kind {
                    DocumentKind::Interview => settings.interview,
                    DocumentKind::HumanLog => settings.human_log,
                }
            }
            None => true,
        };
        if !enabled {
            return None;
        }
        let doc = match documents
            .list_by_project(project_id, Some(kind), false)
            .await
        {
            // The log is the oldest non-archived doc of its kind.
            Ok(docs) => docs.into_iter().next(),
            Err(e) => {
                tracing::warn!(err = %e, "auto-append: document lookup failed");
                return None;
            }
        };
        let doc = doc?;
        Some(Event::DocumentContentAppended {
            document_id: doc.id,
            append: line,
            at: env.occurred_at,
        })
    }

    /// Decide whether an event lands in a log, and render the line.
    /// `Interview` lines are machine-ish (`[ts] agent=… action=… target=…`);
    /// `Human Log` lines are plain prose with a short local timestamp.
    async fn render_log_line(
        &self,
        env: &EventEnvelope,
    ) -> Option<(ProjectId, DocumentKind, String)> {
        use daruma_domain::Actor as A;
        let ts_iso = env.occurred_at.format("%Y-%m-%dT%H:%M:%SZ");
        let ts_human = env.occurred_at.format("%Y-%m-%d %H:%M");
        let agent_name = match &env.actor {
            A::Agent { name, .. } => name.clone(),
            A::User {
                name: Some(name), ..
            } => name.clone(),
            A::User { .. } => "user".to_string(),
        };

        match &env.payload {
            Event::TaskCreated { task } => {
                let project_id = task.project_id?;
                let title = task.title.trim();
                if env.actor.is_agent() {
                    Some((
                        project_id,
                        DocumentKind::Interview,
                        format!(
                            "[{ts_iso}] agent={agent_name} action=task_created target={} \"{title}\"",
                            task.id.unwrap_or_default()
                        ),
                    ))
                } else {
                    Some((
                        project_id,
                        DocumentKind::HumanLog,
                        format!("{ts_human} — Created task '{title}'"),
                    ))
                }
            }
            Event::TaskStatusChanged { task_id, from, to } => {
                let task = self.tasks.get(*task_id).await.ok().flatten()?;
                let project_id = task.project_id?;
                if env.actor.is_agent() {
                    Some((
                        project_id,
                        DocumentKind::Interview,
                        format!(
                            "[{ts_iso}] agent={agent_name} action=status_changed target={task_id} {from:?}->{to:?}"
                        ),
                    ))
                } else {
                    Some((
                        project_id,
                        DocumentKind::HumanLog,
                        format!(
                            "{ts_human} — Task '{}' status: {from:?} → {to:?}",
                            task.title.trim()
                        ),
                    ))
                }
            }
            Event::RunStarted { run } => {
                let project_id = self.project_for_plan(run.plan_id).await?;
                Some((
                    project_id,
                    DocumentKind::Interview,
                    format!(
                        "[{ts_iso}] agent={agent_name} action=run_started target={} plan={}",
                        run.id, run.plan_id
                    ),
                ))
            }
            Event::RunCompleted { run_id, .. } => {
                let project_id = self.project_for_run(*run_id).await?;
                Some((
                    project_id,
                    DocumentKind::Interview,
                    format!("[{ts_iso}] agent={agent_name} action=run_completed target={run_id}"),
                ))
            }
            Event::RunAborted { run_id, reason, .. } => {
                let project_id = self.project_for_run(*run_id).await?;
                Some((
                    project_id,
                    DocumentKind::Interview,
                    format!(
                        "[{ts_iso}] agent={agent_name} action=run_aborted target={run_id} reason={reason}"
                    ),
                ))
            }
            Event::RunNoteAppended { run_id, body, .. } => {
                let project_id = self.project_for_run(*run_id).await?;
                let body = body.trim().replace('\n', " ");
                let preview: String = body.chars().take(120).collect();
                Some((
                    project_id,
                    DocumentKind::Interview,
                    format!(
                        "[{ts_iso}] agent={agent_name} action=run_note target={run_id} {preview}"
                    ),
                ))
            }
            Event::PlanStatusChanged { plan_id, to, .. }
                if *to == daruma_domain::PlanStatus::Completed =>
            {
                let plan = self.plans.as_ref()?.get(*plan_id).await.ok().flatten()?;
                Some((
                    plan.project_id,
                    DocumentKind::HumanLog,
                    format!("{ts_human} — Plan '{}' completed", plan.title.trim()),
                ))
            }
            Event::ProjectUpdated {
                project_id,
                title: Some(title),
                ..
            } => Some((
                *project_id,
                DocumentKind::HumanLog,
                format!("{ts_human} — Project renamed to '{}'", title.trim()),
            )),
            _ => None,
        }
    }

    async fn work_unit(&self, id: daruma_shared::WorkUnitId) -> Result<daruma_domain::WorkUnit> {
        let repo = self
            .work_units
            .as_ref()
            .ok_or_else(|| CoreError::storage("work unit repository not configured"))?;
        repo.get(id)
            .await?
            .ok_or_else(|| CoreError::not_found(format!("work unit {id}")))
    }

    async fn project_for_plan(&self, plan_id: PlanId) -> Option<ProjectId> {
        let plan = self.plans.as_ref()?.get(plan_id).await.ok().flatten()?;
        Some(plan.project_id)
    }

    async fn project_for_run(&self, run_id: RunId) -> Option<ProjectId> {
        let run = self.runs.as_ref()?.get(run_id).await.ok().flatten()?;
        self.project_for_plan(run.plan_id).await
    }

    /// Public wrapper over [`Self::persist_signal_event`] for transports
    /// that push system-authored progress signals (e.g. §3.8.12 async AI
    /// operation events on `Channel::AiOps`).
    pub async fn emit_system_event(&self, payload: Event) -> Result<()> {
        self.persist_signal_event(payload).await
    }

    /// Persist a single system-authored event (no command validation), apply
    /// it to all projections, and publish on the bus. Used by background
    /// signals such as the liveness watchdog (§3.7.4).
    async fn persist_signal_event(&self, payload: Event) -> Result<()> {
        self.persist_signal_event_as(Actor::user(), payload).await
    }

    /// [`Self::persist_signal_event`] with an explicit actor (e.g. the
    /// claiming agent for work-unit dispatch events).
    pub async fn emit_system_event_as(&self, actor: Actor, payload: Event) -> Result<()> {
        self.persist_signal_event_as(actor, payload).await
    }

    async fn persist_signal_event_as(&self, actor: Actor, payload: Event) -> Result<()> {
        let envelope = EventEnvelope::new(actor, payload);
        let persisted = self.store.append_batch(vec![envelope]).await?;
        for env in &persisted {
            self.tasks.apply_event(env).await?;
            self.projects.apply_event(env).await?;
            self.comments.apply_event(env).await?;
            self.activity.apply_event(env).await?;
            if let Some(relations) = &self.relations {
                relations.apply_event(&env.payload).await;
            }
            if let Some(plans) = &self.plans {
                plans.apply_event(env).await?;
            }
            if let Some(runs) = &self.runs {
                runs.apply_event(env).await?;
            }
            if let Some(run_notes) = &self.run_notes {
                run_notes.apply_event(env).await?;
            }
            if let Some(sessions) = &self.sessions {
                sessions.apply_event(env).await?;
            }
            if let Some(claims) = &self.claims {
                claims.apply_event(env).await?;
            }
            if let Some(work_leases) = &self.work_leases {
                work_leases.apply_event(env).await?;
            }
            if let Some(ext) = &self.external_refs {
                ext.apply_event(env).await?;
            }
            if let Some(documents) = &self.documents {
                documents.apply_event(env).await?;
            }
            if let Some(settings) = &self.project_settings {
                settings.apply_event(env).await?;
            }
            // Capability profiles read the unit's owner, which the work-unit
            // projector clears on completion/release — so profiles fold their
            // signal first (P6).
            if let Some(profiles) = &self.capability_profiles {
                profiles.apply_event(env).await?;
            }
            if let Some(work_units) = &self.work_units {
                work_units.apply_event(env).await?;
            }
            if let Some(handoffs) = &self.handoffs {
                handoffs.apply_event(env).await?;
            }
            if let Some(rules) = &self.rules {
                rules.apply_event(env).await?;
            }
            if let Some(evidence) = &self.evidence {
                evidence.apply_event(env).await?;
            }
            if let Some(artifacts) = &self.artifacts {
                artifacts.apply_event(env).await?;
            }
            self.spawn_search_index(env.clone());
            self.bus.publish(env.clone());
        }
        Ok(())
    }

    fn spawn_search_index(&self, env: EventEnvelope) {
        let Some(provider) = &self.search_provider else {
            return;
        };

        let provider = Arc::clone(provider);
        let tasks = Arc::clone(&self.tasks);
        let comments = Arc::clone(&self.comments);
        tokio::spawn(async move {
            match index_items_for_event(&env, &tasks, &comments).await {
                Ok(items) => {
                    for item in items {
                        if let Err(err) = provider.index(item).await {
                            tracing::warn!(
                                err = %err,
                                event_id = %env.id,
                                event_seq = env.seq,
                                "search index update failed"
                            );
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        err = %err,
                        event_id = %env.id,
                        event_seq = env.seq,
                        "search index item extraction failed"
                    );
                }
            }
        });
    }

    // ── private: command → event list ─────────────────────────────────────────

    async fn build_events(&self, cmd: Command, actor: &Actor) -> Result<Vec<Event>> {
        match cmd {
            // ── Task commands ─────────────────────────────────────────────────
            Command::CreateTask { mut task } => {
                // ADR-0007 Q4 bridge: under plan-only intake, direct task
                // creation is disabled — intake happens by materialising a
                // plan. Structured error names the replacement. The variant
                // itself stays in the wire format *as* the bridge (ADR-0007
                // §«Уточнение: граница enforcement», 2026-07-17): removing it
                // would degrade old clients to an untyped serde
                // "unknown variant" error with no pointer to the replacement.
                // The legacy path below still serves the desktop offline
                // executor (terminality task) and in-process tests.
                if self.plan_only_intake {
                    return Err(CoreError::validation(
                        "plan_only_intake: direct task creation is disabled \
                         (ADR-0007); materialise a plan instead \
                         (MaterializePlan / daruma_plan materialisation)",
                    ));
                }
                let title = task.title.trim().to_string();
                if title.is_empty() {
                    return Err(CoreError::validation("task title must not be empty"));
                }
                if title.len() > 500 {
                    return Err(CoreError::validation(
                        "task title must not exceed 500 characters",
                    ));
                }
                task.title = title;

                // Normalise the optional external idempotency key: trim, and
                // collapse an empty/whitespace key to `None` so it never lands
                // in the workspace-unique index.
                normalize_external_key(&mut task);

                // Idempotent create via external_key (workspace-scoped upsert).
                // A re-delivered create from an external source (webhook /
                // importer) carrying a key we've already seen must NOT spawn a
                // duplicate: return the existing task and record the incoming
                // context as a comment instead of overwriting its fields.
                if let Some(ext_key) = task.external_key.clone() {
                    if let Some(existing) = self.tasks.find_by_external_key(&ext_key).await? {
                        return Ok(redelivered_create_events(
                            existing.id,
                            &ext_key,
                            &task,
                            actor,
                        ));
                    }
                }

                if task.id.is_none() {
                    task.id = Some(TaskId::new());
                }
                if let Some(quotas) = &self.tenant_quotas {
                    quotas.check_task_quota(task.project_id).await?;
                }
                Ok(vec![Event::TaskCreated { task }])
            }

            Command::UpdateTask { id, patch } => {
                if patch.is_empty() {
                    return Err(CoreError::validation("update patch must not be empty"));
                }
                // ADR-0007 Q1 field-ownership gate: plan-owned fields
                // (title/description/project_id) are materialised by the plan
                // and immutable at the task level. Execution-owned fields
                // (status/priority/due_at) stay free. Off by default so legacy
                // renames keep working.
                if self.plan_only_intake {
                    let plan_owned = daruma_domain::plan_owned_patch_fields(&patch);
                    if !plan_owned.is_empty() {
                        // ADR-0007 Q1: plan-owned fields change through the
                        // owning plan's amend path — `AmendPlanTask`, reachable
                        // as HTTP `PATCH /v1/plans/{id}/tasks/{task_id}` and as
                        // the MCP tool `daruma_amend_plan_task`.
                        return Err(CoreError::validation(format!(
                            "plan_owned_immutable: field(s) {plan_owned:?} are plan-owned \
                             (ADR-0007 Q1) and cannot be patched via update_task. Use \
                             amend_plan_task against the owning plan instead. \
                             Execution-owned fields are unaffected: \
                             status and priority have their own commands \
                             (set_status, set_priority), and due_at still \
                             patches through update_task"
                        )));
                    }
                }
                // Git context is replaced whole: normalise/validate the shape
                // once here so every reader (projection, MCP, UI) sees a
                // trimmed, well-formed object or nothing.
                let patch = match patch.git_context {
                    Some(Some(ctx)) => daruma_domain::TaskPatch {
                        git_context: Some(Some(ctx.normalized().map_err(CoreError::validation)?)),
                        ..patch
                    },
                    _ => patch,
                };
                if patch.pipeline_position.is_some() {
                    return Err(CoreError::validation(
                        "pipeline_position is set only by advance_pipeline (ADR-0011)",
                    ));
                }
                let task = self
                    .tasks
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("task {id}")))?;
                if let Some(status) = patch.status.filter(|s| *s != task.status) {
                    self.ensure_direct_status_write(id, status).await?;
                }
                Ok(vec![Event::TaskUpdated { task_id: id, patch }])
            }

            Command::CompleteTask { id, note } => {
                let task = self
                    .tasks
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("task {id}")))?;
                if task.status == Status::Done {
                    return Err(CoreError::conflict("task already done"));
                }
                self.ensure_direct_status_write(id, Status::Done).await?;

                // Blocker check (W2.2): reject if any active blocker exists.
                if let Some(relations) = &self.relations {
                    let blocked_by =
                        relation_enforcement::list_active_blockers(relations, &self.tasks, id)
                            .await?;
                    if !blocked_by.is_empty() {
                        return Err(CoreError::conflict(format!(
                            "task_blocked: blocked by {} task(s): {:?}",
                            blocked_by.len(),
                            blocked_by
                        )));
                    }
                }

                let from = task.status;
                let now = time::now();
                // Stamp the completing actor onto the note (human vs agent) so
                // the audit trail can tell a human-verified completion from an
                // agent-self-reported one. Empty notes carry no payload — only
                // a substantive note (or one with a meaningful actor) rides the
                // event; a bare `Some(default)` collapses to `None`.
                let completion_note = note.map(|mut n| {
                    n.actor = Some(daruma_domain::ActorRef::from_actor(actor));
                    n
                });
                let mut events = vec![
                    Event::TaskStatusChanged {
                        task_id: id,
                        from,
                        to: Status::Done,
                    },
                    Event::TaskCompleted {
                        task_id: id,
                        completed_at: now,
                        completion_note,
                    },
                    Event::TaskClosed {
                        task_id: id,
                        by: actor.clone(),
                        at: now,
                    },
                ];

                // Downstream unblock (W2.2): emit TaskUnblocked for tasks that
                // become fully unblocked now that `id` is transitioning to Done.
                if let Some(relations) = &self.relations {
                    let to_unblock = relation_enforcement::list_downstream_to_unblock(
                        relations,
                        &self.tasks,
                        id,
                    )
                    .await?;
                    for task_id in to_unblock {
                        events.push(Event::TaskUnblocked {
                            task_id,
                            unblocked_by: id,
                            occurred_at: now,
                        });
                    }

                    // §3.7.2 / LIN A.3: transition every active `Blocks` edge
                    // outgoing from `id` to `WasBlocking` — historical retention
                    // of the resolved dependency.
                    let outgoing = relations.list_blocks_targets(id).await?;
                    for rel in outgoing {
                        relations
                            .update_kind(rel.id, daruma_domain::RelationKind::WasBlocking)
                            .await?;
                        events.push(Event::TaskRelationKindChanged {
                            relation_id: rel.id,
                            from: rel.from,
                            to: rel.to,
                            from_kind: daruma_domain::RelationKind::Blocks,
                            to_kind: daruma_domain::RelationKind::WasBlocking,
                            occurred_at: now,
                        });
                    }
                }

                events.extend(self.close_task_documents(id, Status::Done, now).await?);

                Ok(events)
            }

            Command::DeleteTask { id } => {
                self.tasks
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("task {id}")))?;

                // Reject before any relation rows or events are changed. Use
                // the same live-document selection as closure and the sweep.
                if let Some(documents) = &self.documents {
                    if !documents.list_live_by_task(id).await?.is_empty() {
                        return Err(CoreError::validation(
                            "cannot delete a task anchoring live documents; archive or reanchor them first",
                        ));
                    }
                }

                let now = time::now();
                let mut events: Vec<Event> = Vec::new();

                // Cascade (W2.2 R7): emit TaskUnlinked per relation + TaskUnblocked
                // for downstreams where `id` was the last active blocker.
                if let Some(relations) = &self.relations {
                    let all_relations = relations.list_by_task(id).await?;

                    // Compute which downstreams will become unblocked once `id` is
                    // removed. We must do this BEFORE deleting rows so that
                    // list_blockers still sees `id` and we can skip it correctly.
                    let to_unblock = relation_enforcement::list_downstream_to_unblock(
                        relations,
                        &self.tasks,
                        id,
                    )
                    .await?;

                    // Emit TaskUnlinked for every relation touching this task.
                    for rel in &all_relations {
                        events.push(Event::TaskUnlinked {
                            relation_id: rel.id,
                            from: rel.from,
                            to: rel.to,
                            kind: rel.kind,
                            occurred_at: now,
                        });
                        // Delete each row so the projection stays consistent.
                        relations.delete(rel.id).await?;
                    }

                    // Emit TaskUnblocked for tasks that become free.
                    for task_id in to_unblock {
                        events.push(Event::TaskUnblocked {
                            task_id,
                            unblocked_by: id,
                            occurred_at: now,
                        });
                    }
                }

                // Cascade (§3.2.6): emit PlanTaskRemoved for every plan that
                // contains this task, so plan progress and plan_next_task stay
                // consistent after deletion.
                // TODO(ROADMAP §3.2.6, task 019e31bf): add a SQL backfill migration
                // for any pre-existing dangling plan_tasks rows created before this
                // cascade was introduced.
                if let Some(plan_repo) = &self.plans {
                    let plan_ids = plan_repo.list_plans_for_task(id).await?;
                    for plan_id in plan_ids {
                        events.push(Event::PlanTaskRemoved {
                            plan_id,
                            task_id: id,
                        });
                    }
                }

                events.push(Event::TaskDeleted { task_id: id });
                Ok(events)
            }

            Command::SetStatus {
                id,
                status,
                comment,
                ..
            } => {
                let task = self
                    .tasks
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("task {id}")))?;
                // Validate the comment before touching the transition so a bad
                // note never half-applies; emit it after the transition events
                // so it exists only when the status change itself is accepted
                // (relation blockers above, lifecycle gate in dispatch).
                let note = comment
                    .map(|c| {
                        let body = c.body.trim().to_string();
                        if body.is_empty() {
                            return Err(CoreError::validation(
                                "transition comment body must not be empty",
                            ));
                        }
                        if body.len() > daruma_domain::TransitionComment::MAX_BODY_BYTES {
                            return Err(CoreError::validation(format!(
                                "transition comment body must not exceed {} bytes",
                                daruma_domain::TransitionComment::MAX_BODY_BYTES
                            )));
                        }
                        Ok((body, c.kind))
                    })
                    .transpose()?;
                let now = time::now();
                let mut events = self
                    .emit_status_transition_events(&task, status, actor, now)
                    .await?;
                if let Some((body, kind)) = note {
                    if events.is_empty() {
                        // No-op transition (same status): nothing to annotate.
                        return Ok(events);
                    }
                    let preview: String = body.chars().take(80).collect();
                    let comment = Comment::from_new(
                        daruma_domain::NewComment {
                            id: None,
                            task_id: id,
                            body,
                            parent_id: None,
                            kind,
                        },
                        actor.clone(),
                        now,
                    );
                    let comment_id = comment.id;
                    events.push(Event::CommentAdded { comment });
                    events.push(Event::TaskCommented {
                        task_id: id,
                        comment_id,
                        author: actor.clone(),
                        preview,
                    });
                }
                Ok(events)
            }

            Command::AdvancePipeline { id, position } => {
                validate_pipeline_target(&position)?;
                let task = self.pipeline_task(id).await?;
                let current = self.tasks.pipeline_position(id).await?;
                if current.as_ref() == Some(&position) {
                    return Ok(vec![]); // idempotent repeat
                }
                if let Some(blocked) = current.as_ref().and_then(daruma_domain::fan_in_blocks) {
                    return Err(CoreError::conflict(blocked));
                }
                self.advance_pipeline_events(&task, position, actor).await
            }

            Command::ClosePipelineStage {
                id,
                stage_index,
                instance,
                then,
            } => {
                let task = self.pipeline_task(id).await?;
                let Some(mut position) = self.tasks.pipeline_position(id).await? else {
                    return Err(CoreError::conflict(format!(
                        "pipeline_unmanaged: task {id} has no pipeline position"
                    )));
                };
                if position.stage_index != stage_index && !position.complete {
                    return Err(CoreError::conflict(format!(
                        "stale_stage: task {id} is at stage {} ({}), not {stage_index}",
                        position.stage_index, position.role
                    )));
                }
                if let Some(then) = &then {
                    validate_pipeline_target(then)?;
                }
                let fan_in = position
                    .close_instance(&instance)
                    .map_err(CoreError::conflict)?;
                if fan_in == daruma_domain::FanIn::Repeat {
                    return Ok(vec![]); // the instance already reported
                }
                let mut events = vec![Event::TaskUpdated {
                    task_id: id,
                    patch: daruma_domain::TaskPatch {
                        pipeline_position: Some(position),
                        ..Default::default()
                    },
                }];
                // Only the report that closes the barrier advances, so the
                // stage moves exactly once; the command lock serializes the
                // racing last reports.
                if let (daruma_domain::FanIn::Closed, Some(then)) = (fan_in, then) {
                    events.extend(self.advance_pipeline_events(&task, then, actor).await?);
                }
                Ok(events)
            }

            Command::SetPriority { id, priority } => {
                let task = self
                    .tasks
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("task {id}")))?;
                if task.priority == priority {
                    return Ok(vec![]); // no-op
                }
                Ok(vec![Event::TaskPriorityChanged {
                    task_id: id,
                    from: task.priority,
                    to: priority,
                }])
            }

            // ── Bulk task commands (§3.7.7 / LIN B.7) ─────────────────────────
            Command::BulkSetStatus { ids, status } => {
                let unique = dedupe_ids(&ids);
                validate_bulk_cap(unique.len())?;

                // Pre-load all tasks; fail-fast if any id is missing.
                let mut tasks = Vec::with_capacity(unique.len());
                let mut missing: Vec<TaskId> = Vec::new();
                for id in &unique {
                    match self.tasks.get(*id).await? {
                        Some(t) => tasks.push(t),
                        None => missing.push(*id),
                    }
                }
                if !missing.is_empty() {
                    return Err(CoreError::not_found(format!(
                        "bulk_set_status: {} task(s) not found: {:?}",
                        missing.len(),
                        missing
                    )));
                }

                let now = time::now();
                let mut events: Vec<Event> = Vec::new();
                for task in tasks {
                    events.extend(
                        self.emit_status_transition_events(&task, status, actor, now)
                            .await?,
                    );
                }

                Ok(events)
            }

            Command::BulkAttachToPlan { plan_id, task_ids } => {
                let unique = dedupe_ids(&task_ids);
                validate_bulk_cap(unique.len())?;

                let plan_repo = self
                    .plans
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
                plan_repo
                    .get(plan_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("plan {plan_id}")))?;

                // Verify every task exists; fail-fast otherwise.
                let mut missing: Vec<TaskId> = Vec::new();
                for id in &unique {
                    if self.tasks.get(*id).await?.is_none() {
                        missing.push(*id);
                    }
                }
                if !missing.is_empty() {
                    return Err(CoreError::not_found(format!(
                        "bulk_attach_to_plan: {} task(s) not found: {:?}",
                        missing.len(),
                        missing
                    )));
                }

                // Skip ids that are already attached so this is idempotent.
                let existing = plan_repo.list_plan_tasks_ordered(plan_id).await?;
                let already: std::collections::HashSet<TaskId> =
                    existing.iter().map(|t| t.task_id).collect();
                let mut next_pos = existing.last().map_or(0, |t| t.position + 1);

                let active_run_id = self.active_run_for_plan(plan_id).await;
                let mut events: Vec<Event> = Vec::with_capacity(unique.len() + 1);
                let mut any_added = false;
                for id in unique {
                    if already.contains(&id) {
                        continue;
                    }
                    events.push(Event::PlanTaskAdded {
                        plan_id,
                        task_id: id,
                        position: next_pos,
                        depends_on: Vec::new(),
                    });
                    next_pos += 1;
                    any_added = true;
                }
                if any_added {
                    events.push(Event::PlanModifiedByHuman {
                        plan_id,
                        during_run_id: active_run_id,
                    });
                }
                Ok(events)
            }

            Command::SplitTask { parent, subtasks } => {
                if subtasks.len() < 2 {
                    return Err(CoreError::validation("split requires at least 2 subtasks"));
                }
                let parent_task = self
                    .tasks
                    .get(parent)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("task {parent}")))?;

                let prepared: Vec<_> = subtasks
                    .into_iter()
                    .map(|mut st| {
                        if st.id.is_none() {
                            st.id = Some(TaskId::new());
                        }
                        if st.project_id.is_none() {
                            st.project_id = parent_task.project_id;
                        }
                        st
                    })
                    .collect();

                let mut events = vec![Event::TaskSplitGenerated {
                    parent,
                    subtasks: prepared.clone(),
                }];
                for st in &prepared {
                    events.push(Event::TaskCreated { task: st.clone() });
                }

                // ADR-0007 Q3: under plan-only intake a split is a plan amend,
                // not a free intake path. The parent must already belong to a
                // plan; children inherit that membership (and thereby the
                // plan's goal/criteria) and the operation is recorded as an
                // amend. A split of a plan-less parent is rejected.
                if self.plan_only_intake {
                    let plans = self
                        .plans
                        .as_ref()
                        .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
                    let parent_plans = plans.list_plans_for_task(parent).await?;
                    if parent_plans.is_empty() {
                        return Err(CoreError::validation(format!(
                            "split_requires_plan: parent task {parent} is not in any plan \
                             (ADR-0007 Q3); free split outside a plan is disabled — \
                             materialise or amend a plan instead"
                        )));
                    }
                    for plan_id in parent_plans {
                        let existing = plans.list_plan_tasks_ordered(plan_id).await?;
                        let base = existing.last().map_or(0, |t| t.position + 1);
                        for (offset, st) in prepared.iter().enumerate() {
                            events.push(Event::PlanTaskAdded {
                                plan_id,
                                task_id: st.id.expect("prepared subtask has an id"),
                                position: base + offset as u32,
                                depends_on: Vec::new(),
                            });
                        }
                        events.push(Event::PlanModifiedByHuman {
                            plan_id,
                            during_run_id: self.active_run_for_plan(plan_id).await,
                        });
                    }
                }
                Ok(events)
            }

            // ── Project commands ──────────────────────────────────────────────
            Command::CreateProject { title, description } => {
                let trimmed = title.trim().to_string();
                if trimmed.is_empty() {
                    return Err(CoreError::validation("project title must not be empty"));
                }
                let base_slug = daruma_domain::slugify_title(&trimmed);
                let existing = self.projects.list_all().await?;
                let mut slug = base_slug.clone();
                let mut suffix = 0u32;
                while existing.iter().any(|p| p.slug == slug) {
                    suffix += 1;
                    slug = format!("{base_slug}-{suffix}");
                }
                let project = Project::new_with_slug(trimmed, slug, description);

                // Execution-layer projects are created bare: no narrative
                // documents are seeded. The `Document` primitive remains a
                // structured task-artifact store (see `doc_create`/`doc_list`);
                // narrative Interview / Human Log default docs are a
                // product concern (Intake / Sensemaking) and are no longer
                // auto-created by the core on project creation.
                Ok(vec![Event::ProjectCreated { project }])
            }

            Command::UpdateProject {
                id,
                title,
                description,
            } => {
                if title.is_none() && description.is_none() {
                    return Err(CoreError::validation("update must set at least one field"));
                }
                self.projects
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("project {id}")))?;
                Ok(vec![Event::ProjectUpdated {
                    project_id: id,
                    title,
                    description,
                }])
            }

            Command::UpdateProjectSettings {
                project_id,
                auto_append,
                intake_source,
                audit,
            } => {
                if let Some(Some(policy)) = &intake_source {
                    crate::plan_source::validate_policy(policy)?;
                }
                if let Some(Some(value)) = &audit {
                    if !value.is_object() {
                        return Err(CoreError::validation(
                            "audit settings must be a JSON object or null",
                        ));
                    }
                    if let Some(critique) = value.get("critique") {
                        daruma_domain::audit_finding::CritiquePolicy::parse(critique.clone())
                            .map_err(CoreError::validation)?;
                    }
                    if let Some(validate) = &self.audit_settings_validator {
                        validate(value)
                            .map_err(|e| CoreError::validation(format!("audit settings: {e}")))?;
                    }
                }
                self.projects
                    .get(project_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("project {project_id}")))?;
                let repo = self.project_settings.as_ref().ok_or_else(|| {
                    CoreError::storage("project settings repository not configured")
                })?;
                let current = repo.auto_append(project_id).await?;
                Ok(vec![Event::ProjectSettingsChanged {
                    project_id,
                    auto_append: current.apply(auto_append),
                    at: daruma_shared::time::now(),
                    intake_source,
                    audit,
                }])
            }

            Command::CreateWorkUnit { work_unit } => {
                self.tasks
                    .get(work_unit.task_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("task {}", work_unit.task_id)))?;
                let mut wu = work_unit.into_work_unit(time::now());
                if wu.id == daruma_shared::WorkUnitId::default() {
                    wu.id = daruma_shared::WorkUnitId::new();
                }
                if wu.title.trim().is_empty() {
                    return Err(CoreError::validation("work unit title must not be empty"));
                }
                Ok(vec![Event::WorkUnitCreated { work_unit: wu }])
            }

            Command::CompleteWorkUnit {
                id,
                outcome,
                produced_artifacts,
                next_suggested_units,
            } => {
                let unit = self.work_unit(id).await?;
                if unit.status.is_terminal() {
                    return Err(CoreError::conflict(format!(
                        "work unit {id} already closed"
                    )));
                }
                let now = time::now();
                Ok(vec![Event::WorkUnitCompleted {
                    work_unit_id: id,
                    outcome: outcome.unwrap_or_else(|| "ok".into()),
                    produced_artifacts,
                    next_suggested_units,
                    completed_by: unit.owner_agent_id,
                    elapsed_ms: Some((now - unit.created_at).num_milliseconds()),
                    at: now,
                }])
            }

            Command::ReleaseWorkUnit { id } => {
                self.work_unit(id).await?;
                Ok(vec![Event::WorkUnitReleased {
                    work_unit_id: id,
                    at: time::now(),
                }])
            }

            Command::SetWorkUnitStatus { id, status, reason } => {
                use daruma_domain::WorkUnitStatus as WUS;
                let unit = self.work_unit(id).await?;
                if unit.status.is_terminal() {
                    return Err(CoreError::conflict(format!(
                        "work unit {id} already closed"
                    )));
                }
                let now = time::now();
                match status {
                    WUS::InProgress => Ok(vec![Event::WorkUnitStarted {
                        work_unit_id: id,
                        at: now,
                    }]),
                    WUS::Blocked => Ok(vec![Event::WorkUnitBlocked {
                        work_unit_id: id,
                        reason: reason.unwrap_or_else(|| "blocked".into()),
                        at: now,
                    }]),
                    WUS::Done => Ok(vec![Event::WorkUnitCompleted {
                        work_unit_id: id,
                        outcome: "ok".into(),
                        produced_artifacts: vec![],
                        next_suggested_units: vec![],
                        completed_by: unit.owner_agent_id,
                        elapsed_ms: Some((now - unit.created_at).num_milliseconds()),
                        at: now,
                    }]),
                    WUS::Ready | WUS::Todo => Ok(vec![Event::WorkUnitReleased {
                        work_unit_id: id,
                        at: now,
                    }]),
                    other => Err(CoreError::validation(format!(
                        "unsupported work unit transition to {other:?}                          (review/cancelled land with the handoff layer)"
                    ))),
                }
            }

            Command::DeleteProject { id } => {
                self.projects
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("project {id}")))?;
                let tasks = self.tasks.list_by_project(Some(id)).await?;
                if !tasks.is_empty() {
                    return Err(CoreError::conflict(format!(
                        "project_not_empty: {} task(s) attached",
                        tasks.len()
                    )));
                }
                // Plan-emptiness check lives in the HTTP route, which has
                // direct access to the concrete `PlanRepo` (the core trait
                // does not expose a list-by-project helper).
                Ok(vec![Event::ProjectDeleted { project_id: id }])
            }

            // ── Agent commands ────────────────────────────────────────────────
            Command::RecordAgentAction { action } => {
                Ok(vec![Event::AgentActionRecorded { action }])
            }

            // ── Comment commands ──────────────────────────────────────────────
            Command::AddComment {
                comment: new_comment,
            } => {
                let body = new_comment.body.trim().to_string();
                if body.is_empty() {
                    return Err(CoreError::validation("comment body must not be empty"));
                }
                if body.len() > 10_000 {
                    return Err(CoreError::validation(
                        "comment body must not exceed 10000 characters",
                    ));
                }
                let now = time::now();
                let preview: String = body.chars().take(80).collect();
                let comment = Comment::from_new(
                    daruma_domain::NewComment {
                        body,
                        ..new_comment
                    },
                    actor.clone(),
                    now,
                );
                let task_id = comment.task_id;
                let comment_id = comment.id;
                Ok(vec![
                    Event::CommentAdded { comment },
                    Event::TaskCommented {
                        task_id,
                        comment_id,
                        author: actor.clone(),
                        preview,
                    },
                ])
            }

            Command::EditComment { id, patch } => {
                let comment = self
                    .comments
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("comment {id}")))?;
                if comment.deleted_at.is_some() {
                    return Err(CoreError::not_found(format!("comment {id}")));
                }
                let edited_at = time::now();
                Ok(vec![Event::CommentEdited {
                    comment_id: id,
                    task_id: comment.task_id,
                    patch,
                    edited_at,
                }])
            }

            Command::DeleteComment { id } => {
                let comment = self
                    .comments
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("comment {id}")))?;
                if comment.deleted_at.is_some() {
                    return Err(CoreError::not_found(format!("comment {id}")));
                }
                let deleted_at = time::now();
                Ok(vec![Event::CommentDeleted {
                    comment_id: id,
                    task_id: comment.task_id,
                    deleted_at,
                }])
            }

            // ── Plan commands (W2.2) ──────────────────────────────────────────
            Command::CreatePlan {
                mut plan,
                external_ref,
            } => {
                // Idempotent create via external_ref
                if let Some((ref tenant, ref kind, ref ext_id)) = external_ref {
                    if let Some(ext_repo) = &self.external_refs {
                        if ext_repo.lookup(tenant, kind, ext_id).await?.is_some() {
                            return Ok(vec![]); // already created — idempotent no-op
                        }
                    }
                }

                // Validate title
                let title = plan.title.trim().to_string();
                if title.is_empty() {
                    return Err(CoreError::validation("plan title must not be empty"));
                }
                if title.len() > 500 {
                    return Err(CoreError::validation(
                        "plan title must not exceed 500 characters",
                    ));
                }
                plan.title = title;
                if let Some(quotas) = &self.tenant_quotas {
                    quotas.check_plan_quota(plan.project_id).await?;
                }

                let id = PlanId::new();

                // Validate parent cycle
                if let Some(parent_id) = plan.parent_plan_id {
                    if let Some(plan_repo) = &self.plans {
                        detect_parent_cycle(plan_repo.as_ref(), id, parent_id).await?;
                    }
                }

                let now = time::now();
                let new_plan = plan.into_plan(id, now);
                Ok(vec![Event::PlanCreated { plan: new_plan }])
            }

            // ADR-0007 Q5 — the atomic plan-only intake contract. Takes a ready
            // `NewPlan` + `NewTask`s and, in one batch, emits `PlanCreated`, one
            // `TaskCreated` per task, and one `PlanTaskAdded` per task (position
            // = order in `tasks`). Every created task is stamped with the
            // `PlanCreated` event id as `source_event_id`; that final linkage
            // happens in `relink_materialised_provenance` after the envelopes
            // (and thus the real `PlanCreated` id) exist. daruma does not
            // decompose — it lands the finished structure.
            Command::MaterializePlan {
                plan,
                tasks,
                plan_id: Some(plan_id),
            } => {
                if tasks.is_empty() {
                    return Err(CoreError::validation(
                        "materialize_plan requires at least one task",
                    ));
                }
                self.append_materialized_tasks(plan_id, plan, tasks, actor)
                    .await
            }

            Command::MaterializePlan {
                mut plan,
                tasks,
                plan_id: None,
            } => {
                if tasks.is_empty() {
                    return Err(CoreError::validation(
                        "materialize_plan requires at least one task",
                    ));
                }
                let title = plan.title.trim().to_string();
                if title.is_empty() {
                    return Err(CoreError::validation("plan title must not be empty"));
                }
                if title.len() > 500 {
                    return Err(CoreError::validation(
                        "plan title must not exceed 500 characters",
                    ));
                }
                plan.title = title;
                if let Some(quotas) = &self.tenant_quotas {
                    quotas.check_plan_quota(plan.project_id).await?;
                }

                let plan_id = PlanId::new();
                if let Some(parent_id) = plan.parent_plan_id {
                    if let Some(plan_repo) = &self.plans {
                        detect_parent_cycle(plan_repo.as_ref(), plan_id, parent_id).await?;
                    }
                }

                let project_id = plan.project_id;
                let git_context = plan.git_context.take();
                let now = time::now();
                let mut new_plan = plan.into_plan(plan_id, now);
                // Материализация принимает УЖЕ решённый план вместе с его
                // задачами — черновиковой фазы у неё нет. А `Draft` вдобавок
                // недренируем: `NextTaskResolver::next` возвращает `None` при
                // `status != Active`, поэтому план, родившийся черновиком, был
                // бы нерабочим с первой секунды — задачи в нём копятся, а
                // `plan_next_task` молча отдаёт «нечего брать». Черновики
                // по-прежнему заводит `CreatePlan`.
                new_plan.status = PlanStatus::Active;
                let mut events = vec![Event::PlanCreated { plan: new_plan }];

                events.extend(
                    self.materialized_task_events(
                        MaterializeTarget {
                            plan_id,
                            project_id,
                            git_context: git_context.as_ref(),
                            first_position: 0,
                            members: &std::collections::HashSet::new(),
                            source_note: None,
                        },
                        tasks,
                        actor,
                    )
                    .await?,
                );
                Ok(events)
            }

            Command::UpdatePlan { id, patch } => {
                if patch.is_empty() {
                    return Err(CoreError::validation("update patch must not be empty"));
                }
                let plan_repo = self
                    .plans
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
                let plan = plan_repo
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("plan {id}")))?;

                // Cycle-detect when re-parenting (self-reference and ancestor cycles)
                if let Some(Some(new_parent)) = patch.parent_plan_id {
                    detect_parent_cycle(plan_repo.as_ref(), id, new_parent).await?;
                }

                let mut events = vec![];

                // Emit PlanGoalChanged alongside PlanUpdated when goal changes
                if let Some(new_goal) = &patch.goal {
                    if *new_goal != plan.goal {
                        events.push(Event::PlanGoalChanged {
                            plan_id: id,
                            from: plan.goal.clone(),
                            to: new_goal.clone(),
                        });
                    }
                }

                events.push(Event::PlanUpdated { plan_id: id, patch });
                Ok(events)
            }

            Command::AmendPlanTask {
                plan_id,
                task_id,
                patch,
            } => {
                if patch.is_empty() {
                    return Err(CoreError::validation("amend patch must not be empty"));
                }
                // ADR-0007 Q1: the amend path patches ONLY plan-owned fields.
                // Execution-owned fields have their own commands (set_status,
                // set_priority, update_task for due_at); a mixed patch would
                // silently smuggle an execution change past the task-level
                // gate's error message, so it is rejected outright.
                if patch.status.is_some()
                    || patch.priority.is_some()
                    || patch.triage_state.is_some()
                    || patch.due_at.is_some()
                {
                    return Err(CoreError::validation(
                        "amend_patch_has_execution_fields: amend_plan_task patches only \
                         plan-owned fields (title/description/project_id). Execution-owned \
                         fields go through set_status / set_priority / update_task",
                    ));
                }
                let plan_owned = daruma_domain::plan_owned_patch_fields(&patch);
                if plan_owned.is_empty() {
                    return Err(CoreError::validation(
                        "amend patch must set at least one plan-owned field \
                         (title/description/project_id)",
                    ));
                }

                let plan_repo = self
                    .plans
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
                plan_repo
                    .get(plan_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("plan {plan_id}")))?;

                self.tasks
                    .get(task_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("task {task_id}")))?;

                // Membership: only tasks materialised into (or attached to)
                // this plan are amendable through it.
                let members = plan_repo.list_plan_tasks_ordered(plan_id).await?;
                if !members.iter().any(|m| m.task_id == task_id) {
                    return Err(CoreError::validation(format!(
                        "task_not_in_plan: task {task_id} is not a member of \
                         plan {plan_id}"
                    )));
                }

                let active_run_id = self.active_run_for_plan(plan_id).await;

                Ok(vec![
                    Event::PlanTaskAmended {
                        plan_id,
                        task_id,
                        patch: patch.clone(),
                    },
                    Event::TaskUpdated { task_id, patch },
                    Event::PlanModifiedByHuman {
                        plan_id,
                        during_run_id: active_run_id,
                    },
                ])
            }

            Command::ArchivePlan { id } => {
                let plan_repo = self
                    .plans
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
                let plan = plan_repo
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("plan {id}")))?;

                if plan.archived_at.is_some() {
                    return Ok(vec![]); // already archived — no-op
                }

                let now = time::now();
                let mut events = vec![Event::PlanArchived {
                    plan_id: id,
                    at: now,
                }];

                // Atomically abort all active runs (§3.7)
                if let Some(run_repo) = &self.runs {
                    let active_runs = run_repo.list_active_for_plan(id).await?;
                    for run in active_runs {
                        events.push(Event::RunAborted {
                            run_id: run.id,
                            reason: "plan_archived".to_string(),
                            at: now,
                        });
                        events.push(Event::RunObsolescedByPlanEdit {
                            run_id: run.id,
                            plan_id: id,
                            kind: ObsolescenceKind::Archived,
                        });
                    }
                }

                Ok(events)
            }

            // Built with the source chain ahead of `build_events`.
            Command::ExtendSource { .. } => Ok(vec![]),

            Command::DeletePlan { id } => {
                let plan_repo = self
                    .plans
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
                plan_repo
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("plan {id}")))?;

                let attached = plan_repo.list_plan_tasks_ordered(id).await?.len();
                if attached > 0 {
                    return Err(CoreError::conflict(format!(
                        "plan_not_empty: {attached} task(s) attached"
                    )));
                }

                let now = time::now();
                let mut events = vec![Event::PlanDeleted {
                    plan_id: id,
                    at: now,
                }];

                if let Some(run_repo) = &self.runs {
                    let active_runs = run_repo.list_active_for_plan(id).await?;
                    for run in active_runs {
                        events.push(Event::RunAborted {
                            run_id: run.id,
                            reason: "plan_deleted".to_string(),
                            at: now,
                        });
                        events.push(Event::RunObsolescedByPlanEdit {
                            run_id: run.id,
                            plan_id: id,
                            kind: ObsolescenceKind::Archived,
                        });
                    }
                }

                Ok(events)
            }

            Command::AddPlanTask {
                plan_id,
                task_id,
                position,
                depends_on,
            } => {
                let plan_repo = self
                    .plans
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
                plan_repo
                    .get(plan_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("plan {plan_id}")))?;

                self.tasks
                    .get(task_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("task {task_id}")))?;

                let pos = match position {
                    Some(p) => p,
                    None => {
                        let existing = plan_repo.list_plan_tasks_ordered(plan_id).await?;
                        existing.last().map_or(0, |t| t.position + 1)
                    }
                };

                let active_run_id = self.active_run_for_plan(plan_id).await;

                Ok(vec![
                    Event::PlanTaskAdded {
                        plan_id,
                        task_id,
                        position: pos,
                        depends_on: depends_on.unwrap_or_default(),
                    },
                    Event::PlanModifiedByHuman {
                        plan_id,
                        during_run_id: active_run_id,
                    },
                ])
            }

            Command::RemovePlanTask { plan_id, task_id } => {
                let plan_repo = self
                    .plans
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
                plan_repo
                    .get(plan_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("plan {plan_id}")))?;

                let now = time::now();
                let mut events = vec![Event::PlanTaskRemoved { plan_id, task_id }];

                // Check if the task is the current step of any active run — if so,
                // emit TaskContested + RunStepFinished{Superseded} (§3.7)
                let contested_run = if let Some(run_repo) = &self.runs {
                    let active_runs = run_repo.list_active_for_plan(plan_id).await?;
                    let mut found: Option<(RunId, AgentId)> = None;
                    for run in active_runs {
                        if run_repo.current_step_task(run.id).await? == Some(task_id) {
                            found = Some((run.id, run.agent_id));
                            break;
                        }
                    }
                    found
                } else {
                    None
                };

                if let Some((run_id, agent_id)) = contested_run {
                    events.push(Event::TaskContested {
                        task_id,
                        actors: vec![actor.clone(), Actor::agent(agent_id.to_string())],
                        field: None,
                    });
                    events.push(Event::RunStepFinished {
                        run_id,
                        task_id,
                        outcome: RunOutcome::Superseded,
                        at: now,
                    });
                }

                Ok(events)
            }

            Command::ReorderPlan { plan_id, order } => {
                let plan_repo = self
                    .plans
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
                plan_repo
                    .get(plan_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("plan {plan_id}")))?;

                let active_run_id = self.active_run_for_plan(plan_id).await;

                Ok(vec![
                    Event::PlanReordered { plan_id, order },
                    Event::PlanModifiedByHuman {
                        plan_id,
                        during_run_id: active_run_id,
                    },
                ])
            }

            Command::SetPlanGoal { plan_id, goal } => {
                let plan_repo = self
                    .plans
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
                let plan = plan_repo
                    .get(plan_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("plan {plan_id}")))?;

                if plan.goal == goal {
                    return Ok(vec![]); // no-op
                }

                let from = plan.goal.clone();
                Ok(vec![
                    Event::PlanGoalChanged {
                        plan_id,
                        from,
                        to: goal.clone(),
                    },
                    Event::PlanUpdated {
                        plan_id,
                        patch: PlanPatch {
                            goal: Some(goal),
                            ..Default::default()
                        },
                    },
                ])
            }

            Command::SetPlanStatus {
                plan_id, status, ..
            } => {
                let plan_repo = self
                    .plans
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
                let plan = plan_repo
                    .get(plan_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("plan {plan_id}")))?;

                if plan.status == status {
                    return Ok(vec![]); // no-op
                }

                if status == PlanStatus::Completed {
                    let plan_tasks = plan_repo.list_plan_tasks_ordered(plan_id).await?;
                    for pt in &plan_tasks {
                        if let Some(task) = self.tasks.get(pt.task_id).await? {
                            if !task.status.is_terminal() {
                                return Err(CoreError::validation(
                                    "cannot complete plan: it has unfinished tasks (move them to done/cancelled first)",
                                ));
                            }
                        }
                    }
                }

                Ok(vec![Event::PlanStatusChanged {
                    plan_id,
                    from: plan.status,
                    to: status,
                }])
            }

            // ── Run commands ──────────────────────────────────────────────────
            Command::StartRun {
                plan_id,
                agent_id,
                parent_run_id,
            } => {
                let plan_repo = self
                    .plans
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
                let plan = plan_repo
                    .get(plan_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("plan {plan_id}")))?;

                if plan.status != PlanStatus::Active || plan.archived_at.is_some() {
                    return Err(CoreError::validation("plan must be Active to start a run"));
                }

                let now = time::now();
                let run = Run {
                    id: RunId::new(),
                    plan_id,
                    agent_id,
                    parent_run_id,
                    started_at: now,
                    ended_at: None,
                    status: RunStatus::Active,
                    outcome: None,
                    last_activity_at: Some(now),
                    unresponsive_at: None,
                    stale_at: None,
                };
                Ok(vec![Event::RunStarted { run }])
            }

            Command::RunStartStep { run_id, task_id } => {
                let run_repo = self
                    .runs
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("run repository not configured"))?;
                let run = run_repo
                    .get(run_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("run {run_id}")))?;

                if run.status != RunStatus::Active {
                    return Err(CoreError::validation("run is not active"));
                }

                let now = time::now();
                Ok(vec![Event::RunStepStarted {
                    run_id,
                    task_id,
                    at: now,
                }])
            }

            Command::RunFinishStep {
                run_id,
                task_id,
                outcome,
            } => {
                let runs = self
                    .runs
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("run repository not configured"))?;
                runs.get(run_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("run {run_id}")))?;

                // A retry after a lost response: the task's latest attempt is
                // already closed with this exact outcome. Recording it again
                // would add a synthetic attempt to the timeline.
                let latest = runs
                    .list_steps(run_id)
                    .await?
                    .into_iter()
                    .rev()
                    .find(|step| step.task_id == task_id);
                if let Some(step) = latest.filter(|s| s.finished_at.is_some()) {
                    let requested = serde_json::to_value(&outcome)
                        .map_err(|e| CoreError::serde(e.to_string()))?;
                    if step.outcome == Some(requested) {
                        return Ok(vec![]);
                    }
                }

                let now = time::now();
                Ok(vec![Event::RunStepFinished {
                    run_id,
                    task_id,
                    outcome,
                    at: now,
                }])
            }

            Command::CompleteRun { run_id } => {
                let runs = self
                    .runs
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("run repository not configured"))?;
                let run = runs
                    .get(run_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("run {run_id}")))?;

                if run.status != RunStatus::Active {
                    return Err(CoreError::conflict("run is not active"));
                }
                self.ensure_run_postconditions(run_id, runs.as_ref())
                    .await?;

                let now = time::now();
                Ok(vec![Event::RunCompleted { run_id, at: now }])
            }

            Command::FailRun { run_id, reason } => {
                self.runs
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("run repository not configured"))?
                    .get(run_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("run {run_id}")))?;

                let now = time::now();
                Ok(vec![Event::RunFailed {
                    run_id,
                    reason,
                    at: now,
                }])
            }

            Command::AbortRun { run_id, reason } => {
                self.runs
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("run repository not configured"))?
                    .get(run_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("run {run_id}")))?;

                let now = time::now();
                Ok(vec![Event::RunAborted {
                    run_id,
                    reason,
                    at: now,
                }])
            }

            // ── Run notes (§3.8.2) ────────────────────────────────────────────
            Command::AppendRunNote { run_id, body } => {
                // body validation: non-empty after trim, ≤ 4 KiB raw bytes.
                let trimmed = body.trim();
                if trimmed.is_empty() {
                    return Err(CoreError::validation("run note body must not be empty"));
                }
                if body.len() > RUN_NOTE_MAX_BYTES {
                    return Err(CoreError::validation(format!(
                        "run note body must not exceed {RUN_NOTE_MAX_BYTES} bytes",
                    )));
                }

                let run = self
                    .runs
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("run repository not configured"))?
                    .get(run_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("run {run_id}")))?;

                if run.status != RunStatus::Active {
                    return Err(CoreError::validation(
                        "cannot append a note to a terminal run",
                    ));
                }

                let now = time::now();
                Ok(vec![Event::RunNoteAppended {
                    run_id,
                    note_id: RunNoteId::new(),
                    body,
                    by_actor: actor.clone(),
                    at: now,
                }])
            }

            // ── Agent session commands ────────────────────────────────────────
            Command::StartAgentSession {
                agent_id,
                parent_agent_id,
                metadata,
            } => {
                let now = time::now();
                let session = AgentSession {
                    id: AgentSessionId::new(),
                    agent_id,
                    parent_agent_id,
                    started_at: now,
                    ended_at: None,
                    plan_steps: vec![],
                    metadata: metadata.unwrap_or(serde_json::Value::Null),
                };
                Ok(vec![Event::AgentSessionStarted { session }])
            }

            Command::EndAgentSession { id } => {
                self.sessions
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("session repository not configured"))?
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("session {id}")))?;

                let now = time::now();
                Ok(vec![Event::AgentSessionEnded {
                    session_id: id,
                    at: now,
                }])
            }

            Command::UpdateAgentSessionPlan { id, steps } => {
                // Validate: Linear B.1 — max 100 steps
                if steps.len() > 100 {
                    return Err(CoreError::validation(
                        "plan_steps must not exceed 100 entries",
                    ));
                }

                self.sessions
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("session repository not configured"))?
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("session {id}")))?;

                Ok(vec![Event::AgentSessionPlanUpdated {
                    session_id: id,
                    steps,
                }])
            }

            Command::AttachSessionArtifact {
                session_id,
                kind,
                reference,
                metadata,
            } => {
                let reference = reference.trim().to_string();
                if reference.is_empty() {
                    return Err(CoreError::validation("artifact ref must not be empty"));
                }
                self.sessions
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("session repository not configured"))?
                    .get(session_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("session {session_id}")))?;

                let artifact = SessionArtifact {
                    id: SessionArtifactId::new(),
                    session_id,
                    kind,
                    reference,
                    metadata: metadata.unwrap_or(serde_json::Value::Null),
                    created_at: time::now(),
                };
                Ok(vec![Event::SessionArtifactAttached { artifact }])
            }

            // ── Run signal commands — Linear B.5 ─────────────────────────────
            Command::SendRunSignal { run_id, kind } => {
                self.runs
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("run repository not configured"))?
                    .get(run_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("run {run_id}")))?;

                let event = match kind {
                    SignalKind::Stop { reason } => Event::RunStopRequested {
                        run_id,
                        reason,
                        by: actor.clone(),
                    },
                    SignalKind::Elicit { prompt, choices } => Event::RunElicitationRequested {
                        run_id,
                        prompt,
                        choices,
                    },
                    SignalKind::AuthRequired { scope } => Event::RunAuthRequired { run_id, scope },
                    SignalKind::InterventionAccepted { .. } => {
                        return Err(CoreError::validation(
                            "use RespondRunSignal to respond to an elicitation",
                        ));
                    }
                };
                Ok(vec![event])
            }

            Command::RespondRunSignal { run_id, choice } => {
                self.runs
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("run repository not configured"))?
                    .get(run_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("run {run_id}")))?;

                Ok(vec![Event::RunInterventionAccepted {
                    run_id,
                    choice,
                    by: actor.clone(),
                }])
            }

            // ── Relation commands (§3.2 W2.1) ────────────────────────────────
            Command::LinkTasks { from, to, kind } => {
                let relations = self
                    .relations
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("relation repository not configured"))?;

                // Cycle detection (only for Blocks kind; DFS up to MAX_DEPTH).
                relation_enforcement::detect_cycle(relations, from, to, kind).await?;

                let now = time::now();
                let relation = Relation {
                    id: RelationId::new(),
                    from,
                    to,
                    kind,
                    created_at: now,
                    created_by: actor.clone(),
                };
                let relation_id = relation.id;

                // Insert — UNIQUE violation is already mapped to CoreError::Conflict
                // by RelationRepo::insert; just propagate.
                relations.insert(&relation).await?;

                Ok(vec![Event::TaskLinked {
                    relation_id,
                    from,
                    to,
                    kind,
                    actor: actor.clone(),
                    occurred_at: now,
                }])
            }

            Command::UnlinkTasks { id } => {
                let relations = self
                    .relations
                    .as_ref()
                    .ok_or_else(|| CoreError::storage("relation repository not configured"))?;

                // Load relation to populate event fields.
                let relation = relations
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("relation {id}")))?;

                let now = time::now();
                let from = relation.from;
                let to = relation.to;
                let kind = relation.kind;

                // Dropping the last active blocker frees `to` the same way
                // the blocker reaching Done does; an edge from a task already
                // Done was not holding it. Computed BEFORE the delete, like
                // the `DeleteTask` cascade.
                let unblocked = kind == daruma_domain::RelationKind::Blocks
                    && relation_enforcement::list_downstream_to_unblock(
                        relations,
                        &self.tasks,
                        from,
                    )
                    .await?
                    .contains(&to);

                relations.delete(id).await?;

                let mut events = vec![Event::TaskUnlinked {
                    relation_id: id,
                    from,
                    to,
                    kind,
                    occurred_at: now,
                }];
                if unblocked {
                    events.push(Event::TaskUnblocked {
                        task_id: to,
                        unblocked_by: from,
                        occurred_at: now,
                    });
                }
                Ok(events)
            }

            // ── Claim commands ────────────────────────────────────────────────
            Command::AcquireClaim {
                agent_id,
                task_id,
                claim_id,
                expires_at,
            } => Ok(vec![Event::AgentClaimed {
                agent_id,
                task_id,
                claim_id: Some(claim_id),
                expires_at,
                session_id: None,
            }]),

            Command::ReleaseClaim { agent_id, task_id } => Ok(vec![Event::AgentReleased {
                agent_id,
                task_id,
                claim_id: None,
            }]),

            // ── Work-lease commands ───────────────────────────────────────────
            // The atomic reservation already happened in the repo; these commands
            // project it into the event log for audit + WS sync (idempotent).
            Command::ReserveFiles { leases } => Ok(vec![Event::FilesReserved { leases }]),

            Command::ReleaseFiles {
                agent_id,
                task_id,
                lease_ids,
            } => Ok(vec![Event::FilesReleased {
                agent_id,
                task_id,
                lease_ids,
            }]),

            // ── Handoff contracts (P5) ─────────────────────────────────────────
            Command::RequestHandoff { handoff } => {
                let repo = self
                    .handoffs
                    .as_ref()
                    .ok_or_else(|| CoreError::validation("handoff repository not configured"))?;
                if handoff.from_work_unit_id == handoff.to_work_unit_id {
                    return Err(CoreError::validation(
                        "handoff must connect two distinct work units",
                    ));
                }
                // Both endpoints must exist (same NotFound the drain uses).
                self.work_unit(handoff.from_work_unit_id).await?;
                self.work_unit(handoff.to_work_unit_id).await?;

                // One live contract per (from, to): re-requesting reuses the
                // existing id (reopens it); an accepted contract is settled
                // history and cannot be silently reopened.
                let id = match repo
                    .get_by_pair(handoff.from_work_unit_id, handoff.to_work_unit_id)
                    .await?
                {
                    Some(existing) if existing.status == daruma_domain::HandoffStatus::Accepted => {
                        return Err(CoreError::conflict(format!(
                            "handoff {} for this pair is already accepted",
                            existing.id
                        )));
                    }
                    Some(existing) => existing.id,
                    None => daruma_shared::HandoffId::new(),
                };
                Ok(vec![Event::HandoffRequested {
                    handoff: handoff.into_contract(id, time::now()),
                }])
            }

            Command::AcceptHandoff { handoff_id, notes } => {
                let repo = self
                    .handoffs
                    .as_ref()
                    .ok_or_else(|| CoreError::validation("handoff repository not configured"))?;
                let contract = repo
                    .get(handoff_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("handoff {handoff_id}")))?;
                match contract.status {
                    daruma_domain::HandoffStatus::Accepted => Ok(vec![]), // no-op
                    daruma_domain::HandoffStatus::Open => {
                        let by = match actor {
                            Actor::Agent { id, .. } => Some(*id),
                            _ => None,
                        };
                        let now = time::now();
                        Ok(vec![Event::HandoffAccepted {
                            handoff_id,
                            by,
                            notes,
                            latency_ms: Some((now - contract.updated_at).num_milliseconds()),
                            at: now,
                        }])
                    }
                    other => Err(CoreError::conflict(format!(
                        "handoff {handoff_id} is {}; only an open handoff can be accepted \
                         (re-request after rejection)",
                        other.as_str()
                    ))),
                }
            }

            Command::RejectHandoff {
                handoff_id,
                reason,
                required_changes,
            } => {
                let repo = self
                    .handoffs
                    .as_ref()
                    .ok_or_else(|| CoreError::validation("handoff repository not configured"))?;
                if reason.trim().is_empty() {
                    return Err(CoreError::validation("rejection reason must not be empty"));
                }
                let contract = repo
                    .get(handoff_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("handoff {handoff_id}")))?;
                match contract.status {
                    daruma_domain::HandoffStatus::Rejected => Ok(vec![]), // no-op
                    daruma_domain::HandoffStatus::Open => {
                        let now = time::now();
                        Ok(vec![Event::HandoffRejected {
                            handoff_id,
                            reason,
                            required_changes,
                            latency_ms: Some((now - contract.updated_at).num_milliseconds()),
                            at: now,
                        }])
                    }
                    other => Err(CoreError::conflict(format!(
                        "handoff {handoff_id} is {}; only an open handoff can be rejected",
                        other.as_str()
                    ))),
                }
            }

            // ── Document commands (PR1 §6.2) ──────────────────────────────────
            Command::CreateDocument { new_doc } => {
                let title = new_doc.title.trim().to_string();
                if title.is_empty() {
                    return Err(CoreError::validation("document title must not be empty"));
                }
                if title.len() > 500 {
                    return Err(CoreError::validation(
                        "document title must not exceed 500 characters",
                    ));
                }
                let id = new_doc.id.unwrap_or_else(DocumentId::new);
                let now = time::now();
                // Barrier (task 019f6ad2; canon daruma invariant 5, "живой
                // документ ⇔ живой якорь"): a document is born anchored to a
                // task or not at all. `Document::task_id` stays `Option` for
                // legacy pre-barrier rows, but new creation requires it.
                let task_id = new_doc.task_id.ok_or_else(|| {
                    CoreError::validation(
                        "document must be anchored to a task_id on creation \
                         (canon daruma invariant 5: \"живой документ ⇔ живой якорь\")",
                    )
                })?;
                if self.tasks.get(task_id).await?.is_none() {
                    return Err(CoreError::not_found(format!("task {task_id}")));
                }
                self.require_live_document_anchor(
                    new_doc.status.unwrap_or_default(),
                    Some(task_id),
                )
                .await?;
                let document = daruma_domain::NewDocument {
                    id: Some(id),
                    project_id: new_doc.project_id,
                    kind: new_doc.kind,
                    title,
                    content: new_doc.content,
                    status: new_doc.status,
                    task_id: new_doc.task_id,
                    trigger_kind: new_doc.trigger_kind,
                    consumer: new_doc.consumer,
                }
                .into_document(id, now);
                Ok(vec![Event::DocumentCreated { document }])
            }

            Command::ReplaceDocumentContent {
                document_id,
                content,
            } => {
                require_document(&self.documents, document_id).await?;
                Ok(vec![Event::DocumentContentReplaced {
                    document_id,
                    content,
                    at: time::now(),
                }])
            }

            Command::AppendDocumentContent {
                document_id,
                append,
            } => {
                require_document(&self.documents, document_id).await?;
                Ok(vec![Event::DocumentContentAppended {
                    document_id,
                    append,
                    at: time::now(),
                }])
            }

            Command::RenameDocument { document_id, title } => {
                let trimmed = title.trim().to_string();
                if trimmed.is_empty() {
                    return Err(CoreError::validation("document title must not be empty"));
                }
                if trimmed.len() > 500 {
                    return Err(CoreError::validation(
                        "document title must not exceed 500 characters",
                    ));
                }
                require_document(&self.documents, document_id).await?;
                Ok(vec![Event::DocumentRenamed {
                    document_id,
                    title: trimmed,
                    at: time::now(),
                }])
            }

            Command::ArchiveDocument { document_id } => {
                let doc = require_document(&self.documents, document_id).await?;
                if doc.archived_at.is_some() {
                    return Ok(vec![]); // already archived — no-op
                }
                Ok(vec![Event::DocumentArchived {
                    document_id,
                    at: time::now(),
                }])
            }

            Command::SetDocumentStatus {
                document_id,
                status,
            } => {
                let doc = require_document(&self.documents, document_id).await?;
                self.require_live_document_anchor(status, doc.task_id)
                    .await?;
                if doc.status == status {
                    return Ok(vec![]); // no-op — same status
                }
                Ok(vec![Event::DocumentStatusChanged {
                    document_id,
                    from: doc.status,
                    to: status,
                    at: time::now(),
                }])
            }

            Command::LinkDocumentToTask {
                document_id,
                task_id,
            } => {
                let doc = require_document(&self.documents, document_id).await?;
                if let Some(task_id) = task_id {
                    if self.tasks.get(task_id).await?.is_none() {
                        return Err(CoreError::not_found(format!("task {task_id}")));
                    }
                }
                self.require_live_document_anchor(doc.status, task_id)
                    .await?;
                if doc.task_id == task_id {
                    return Ok(vec![]); // no-op — link unchanged
                }
                Ok(vec![Event::DocumentTaskLinkChanged {
                    document_id,
                    task_id,
                    at: time::now(),
                }])
            }

            // ── Lifecycle rules (docs/LIFECYCLE_RULES_SPEC.md §4) ──────────────
            Command::CreateRule { rule } => {
                let repo = require_rules(&self.rules)?;
                if rule.rule_key.trim().is_empty() {
                    return Err(CoreError::validation("rule_key must not be empty"));
                }
                if let Some(err) = rule.requirement.placement_error(&rule.scope, rule.trigger) {
                    return Err(CoreError::validation(err));
                }
                // Keep this invariant at the command boundary so HTTP, MCP and
                // future ingress paths cannot create rules with dangling scopes.
                let scope_exists = match &rule.scope {
                    RuleScope::Tenant => true,
                    RuleScope::Project { id } => self.projects.get(*id).await?.is_some(),
                    RuleScope::Plan { id } => self
                        .plans
                        .as_ref()
                        .ok_or_else(|| CoreError::storage("plan repository not configured"))?
                        .get(*id)
                        .await?
                        .is_some(),
                    RuleScope::Task { id } => self.tasks.get(*id).await?.is_some(),
                };
                if !scope_exists {
                    let id = rule
                        .scope
                        .id_string()
                        .expect("non-tenant rule scopes always have an id");
                    return Err(CoreError::validation(format!(
                        "rule {} scope target {id} does not exist",
                        rule.scope.kind()
                    )));
                }
                // Spec §2: one rule_key per scope level (also enforced by the
                // unique index; checked here for a clean error).
                if repo
                    .list_for_scope(&rule.scope)
                    .await?
                    .iter()
                    .any(|r| r.rule_key == rule.rule_key)
                {
                    return Err(CoreError::conflict(format!(
                        "rule_key `{}` already exists at this scope",
                        rule.rule_key
                    )));
                }
                let mut rule = rule.into_rule(time::now());
                if rule.id == daruma_shared::RuleId::default() {
                    rule.id = daruma_shared::RuleId::new();
                }
                Ok(vec![Event::RuleCreated { rule }])
            }

            Command::UpdateRule { id, patch } => {
                let repo = require_rules(&self.rules)?;
                if patch.is_empty() {
                    return Err(CoreError::validation("update must set at least one field"));
                }
                let current = repo
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("rule {id}")))?;
                let updated = patch.apply(current, time::now());
                if let Some(err) = updated
                    .requirement
                    .placement_error(&updated.scope, updated.trigger)
                {
                    return Err(CoreError::validation(err));
                }
                Ok(vec![Event::RuleUpdated { rule: updated }])
            }

            Command::DisableRule { id } => {
                let repo = require_rules(&self.rules)?;
                let current = repo
                    .get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("rule {id}")))?;
                if !current.enabled {
                    return Ok(vec![]); // already disabled — no-op
                }
                Ok(vec![Event::RuleDisabled {
                    rule_id: id,
                    at: time::now(),
                }])
            }

            Command::DeleteRule { id } => {
                let repo = require_rules(&self.rules)?;
                repo.get(id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("rule {id}")))?;
                Ok(vec![Event::RuleDeleted { rule_id: id }])
            }

            // ── Evidence registry (OSS task 019eb65a-3185; spec §1.3) ──────────
            Command::RecordEvidence { evidence } => {
                let _repo = require_evidence(&self.evidence)?;
                // Keep this invariant at the command boundary so HTTP, MCP and
                // future ingress paths cannot record evidence with dangling scopes.
                let scope_exists = match &evidence.scope {
                    RuleScope::Tenant => true,
                    RuleScope::Project { id } => self.projects.get(*id).await?.is_some(),
                    RuleScope::Plan { id } => self
                        .plans
                        .as_ref()
                        .ok_or_else(|| CoreError::storage("plan repository not configured"))?
                        .get(*id)
                        .await?
                        .is_some(),
                    RuleScope::Task { id } => self.tasks.get(*id).await?.is_some(),
                };
                if !scope_exists {
                    let id = evidence
                        .scope
                        .id_string()
                        .expect("non-tenant evidence scopes always have an id");
                    return Err(CoreError::validation(format!(
                        "evidence {} scope target {id} does not exist",
                        evidence.scope.kind()
                    )));
                }
                let supersedes = evidence.supersedes;
                let mut record = evidence.into_evidence(ActorRef::from_actor(actor), time::now());
                if record.id == daruma_shared::EvidenceId::default() {
                    record.id = daruma_shared::EvidenceId::new();
                }
                let new_id = record.id;
                let mut events = vec![Event::EvidenceRecorded { evidence: record }];
                // Immutability: a correction marks the old record, never edits.
                if let Some(old) = supersedes {
                    events.push(Event::EvidenceSuperseded {
                        evidence_id: old,
                        superseded_by: new_id,
                        at: time::now(),
                    });
                }
                Ok(events)
            }

            // ── Artifact registry (P4) ─────────────────────────────────────────
            Command::RegisterArtifact { artifact } => {
                let repo = require_artifacts(&self.artifacts)?;
                if artifact.uri.trim().is_empty() {
                    return Err(CoreError::validation("artifact uri must not be empty"));
                }
                if artifact.title.trim().is_empty() {
                    return Err(CoreError::validation("artifact title must not be empty"));
                }
                // Reject duplicate `uri`. The projection upserts by PRIMARY KEY
                // `id`; a re-register with the same `uri` but a fresh id would
                // resolve the `uri` UNIQUE conflict via delete-then-insert and
                // cascade-drop the old row's relations. Guard at the command
                // layer so that never happens.
                if repo.get_by_uri(&artifact.uri).await?.is_some() {
                    return Err(CoreError::conflict(format!(
                        "artifact with uri {} already registered",
                        artifact.uri
                    )));
                }
                let mut record = artifact.into_artifact(time::now());
                if record.id == daruma_shared::ArtifactId::default() {
                    record.id = daruma_shared::ArtifactId::new();
                }
                Ok(vec![Event::ArtifactRegistered { artifact: record }])
            }

            Command::UpdateArtifact {
                artifact_id,
                title,
                description,
            } => {
                let repo = require_artifacts(&self.artifacts)?;
                if title.is_none() && description.is_none() {
                    return Err(CoreError::validation("update must set at least one field"));
                }
                if title.as_ref().is_some_and(|title| title.trim().is_empty()) {
                    return Err(CoreError::validation("artifact title must not be empty"));
                }
                repo.get(artifact_id).await?.ok_or_else(|| {
                    CoreError::not_found(format!("artifact {artifact_id} not found"))
                })?;
                Ok(vec![Event::ArtifactChanged {
                    artifact_id,
                    title,
                    description,
                    at: time::now(),
                }])
            }

            Command::CommitArtifactWrite {
                artifact_id,
                agent_id,
                fencing_token,
                version,
            } => {
                let repo = require_artifacts(&self.artifacts)?;
                repo.get(artifact_id).await?.ok_or_else(|| {
                    CoreError::not_found(format!("artifact {artifact_id} not found"))
                })?;
                if !repo
                    .write_fencing_token_is_live(artifact_id, agent_id, fencing_token)
                    .await?
                {
                    return Err(CoreError::conflict(format!(
                        "stale or foreign fencing token for artifact {artifact_id}"
                    )));
                }
                Ok(vec![Event::ArtifactWriteCommitted {
                    artifact_id,
                    agent_id,
                    fencing_token,
                    version,
                    at: time::now(),
                }])
            }

            Command::DeprecateArtifact {
                artifact_id,
                reason,
            } => {
                let repo = require_artifacts(&self.artifacts)?;
                let current = repo.get(artifact_id).await?.ok_or_else(|| {
                    CoreError::not_found(format!("artifact {artifact_id} not found"))
                })?;
                if current.status == daruma_domain::ArtifactStatus::Deprecated {
                    return Ok(vec![]);
                }
                let reason = reason
                    .map(|reason| reason.trim().to_string())
                    .filter(|reason| !reason.is_empty());
                if reason.is_none() {
                    require_artifact_replacement(repo, artifact_id).await?;
                }
                Ok(vec![Event::ArtifactDeprecated {
                    artifact_id,
                    reason,
                    at: time::now(),
                }])
            }

            Command::AddArtifactRelation { from, to, kind } => {
                let repo = require_artifacts(&self.artifacts)?;
                if from == to {
                    return Err(CoreError::validation(
                        "artifact relation endpoints must differ",
                    ));
                }
                let from_artifact = repo
                    .get(from)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("artifact {from} not found")))?;
                let to_artifact = repo
                    .get(to)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("artifact {to} not found")))?;
                if repo
                    .relations_for(from)
                    .await?
                    .iter()
                    .any(|relation| relation.to_id == to && relation.kind == kind)
                {
                    return Err(CoreError::conflict(format!(
                        "artifact relation {from} -> {to} ({}) already exists",
                        kind.as_str()
                    )));
                }
                let supersedes = kind == daruma_domain::ArtifactRelationKind::Supersedes;
                if supersedes && from_artifact.status == daruma_domain::ArtifactStatus::Deprecated {
                    return Err(CoreError::validation(format!(
                        "deprecated artifact {from} cannot supersede {to}"
                    )));
                }
                let mut events = vec![Event::ArtifactRelationAdded {
                    relation: ArtifactRelation {
                        id: daruma_shared::ArtifactRelationId::new(),
                        from_id: from,
                        to_id: to,
                        kind,
                        created_at: time::now(),
                    },
                }];
                // ADR-0019 п.3: declaring the replacement retires the old
                // record in the same command, like `RecordEvidence{supersedes}`.
                if supersedes && to_artifact.status != daruma_domain::ArtifactStatus::Deprecated {
                    events.push(Event::ArtifactDeprecated {
                        artifact_id: to,
                        reason: Some(format!("superseded by {}", from_artifact.uri)),
                        at: time::now(),
                    });
                }
                Ok(events)
            }

            Command::RemoveArtifactRelation { from, to, kind } => {
                let repo = require_artifacts(&self.artifacts)?;
                let relation = repo
                    .relations_for(from)
                    .await?
                    .into_iter()
                    .find(|relation| relation.to_id == to && relation.kind == kind)
                    .ok_or_else(|| {
                        CoreError::not_found(format!(
                            "artifact relation {from} -> {to} ({}) not found",
                            kind.as_str()
                        ))
                    })?;
                Ok(vec![Event::ArtifactRelationRemoved {
                    relation_id: relation.id,
                    from_id: from,
                    to_id: to,
                    kind,
                    at: time::now(),
                }])
            }

            Command::AssignArtifactOwner {
                artifact_id,
                owner_agent_id,
            } => {
                let repo = require_artifacts(&self.artifacts)?;
                repo.get(artifact_id).await?.ok_or_else(|| {
                    CoreError::not_found(format!("artifact {artifact_id} not found"))
                })?;
                Ok(vec![Event::ArtifactOwnerAssigned {
                    artifact_id,
                    owner_agent_id,
                    at: time::now(),
                }])
            }

            Command::ChangeArtifactStatus { artifact_id, to } => {
                let repo = require_artifacts(&self.artifacts)?;
                let current = repo.get(artifact_id).await?.ok_or_else(|| {
                    CoreError::not_found(format!("artifact {artifact_id} not found"))
                })?;
                let from = current.status;
                if from == to {
                    // Already in the requested status — no-op.
                    return Ok(vec![]);
                }
                if to == daruma_domain::ArtifactStatus::Deprecated {
                    require_artifact_replacement(repo, artifact_id).await?;
                }
                Ok(vec![Event::ArtifactStatusChanged {
                    artifact_id,
                    from,
                    to,
                    at: time::now(),
                }])
            }

            // ── Role artifacts (ADR-0011 п.3) ──────────────────────────────────
            Command::ProposeRoleArtifact {
                task_id,
                role,
                kind,
                payload,
                title,
                supersedes,
                artifact_id,
            } => {
                let repo = require_artifacts(&self.artifacts)?;
                let role = role.trim().to_string();
                let kind = kind.trim().to_string();
                for (field, value) in [("role", &role), ("kind", &kind)] {
                    if value.is_empty() {
                        return Err(CoreError::validation(format!(
                            "role artifact {field} must not be empty"
                        )));
                    }
                    // Both are URI segments: keep them path-safe.
                    if !value
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                    {
                        return Err(CoreError::validation(format!(
                            "role artifact {field} must use [A-Za-z0-9_.-] only: {value}"
                        )));
                    }
                }
                let task = self
                    .tasks
                    .get(task_id)
                    .await?
                    .ok_or_else(|| CoreError::not_found(format!("task {task_id} not found")))?;
                let superseded = match supersedes {
                    None => None,
                    Some(prev_id) => {
                        let prev = repo.get(prev_id).await?.ok_or_else(|| {
                            CoreError::not_found(format!("artifact {prev_id} not found"))
                        })?;
                        let same_slot = prev.task_id == Some(task_id)
                            && prev
                                .role_artifact
                                .as_ref()
                                .is_some_and(|r| r.role == role && r.kind == kind);
                        if !same_slot {
                            return Err(CoreError::validation(format!(
                                "artifact {prev_id} is not a {role}/{kind} role artifact of task {task_id}"
                            )));
                        }
                        let from = prev.role_artifact.map(|r| r.status).unwrap_or_default();
                        if !from.can_transition_to(daruma_domain::RoleArtifactStatus::Superseded) {
                            return Err(CoreError::conflict(format!(
                                "role artifact {prev_id} is {}, only proposed can be superseded",
                                from.as_str()
                            )));
                        }
                        Some(prev_id)
                    }
                };
                let generation = repo.next_role_generation(task_id, &role, &kind).await?;
                let uri = daruma_domain::RoleArtifact::uri(task_id, &role, &kind, generation);
                if repo.get_by_uri(&uri).await?.is_some() {
                    return Err(CoreError::conflict(format!(
                        "artifact with uri {uri} already registered"
                    )));
                }
                let now = time::now();
                let id = artifact_id.unwrap_or_else(daruma_shared::ArtifactId::new);
                let record = daruma_domain::Artifact {
                    content_state: daruma_domain::ContentState::Local,
                    owner_link: None,
                    id,
                    uri,
                    title: title
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                        .unwrap_or_else(|| format!("{role} {kind} #{generation}")),
                    description: String::new(),
                    // The payload is present at registration: the registry
                    // lifecycle is `committed` from the start.
                    status: daruma_domain::ArtifactStatus::Committed,
                    owner_agent_id: None,
                    task_id: Some(task_id),
                    project_id: task.project_id,
                    version: None,
                    last_write_token: None,
                    role_artifact: Some(daruma_domain::RoleArtifact {
                        role,
                        kind,
                        generation,
                        status: daruma_domain::RoleArtifactStatus::Proposed,
                        payload,
                    }),
                    created_at: now,
                    updated_at: now,
                };
                let mut events = vec![Event::ArtifactRegistered { artifact: record }];
                if let Some(prev_id) = superseded {
                    events.push(Event::RoleArtifactStatusChanged {
                        artifact_id: prev_id,
                        from: daruma_domain::RoleArtifactStatus::Proposed,
                        to: daruma_domain::RoleArtifactStatus::Superseded,
                        at: now,
                    });
                    events.push(Event::ArtifactRelationAdded {
                        relation: ArtifactRelation {
                            id: daruma_shared::ArtifactRelationId::new(),
                            from_id: id,
                            to_id: prev_id,
                            kind: daruma_domain::ArtifactRelationKind::Supersedes,
                            created_at: now,
                        },
                    });
                }
                Ok(events)
            }

            Command::SetRoleArtifactStatus { artifact_id, to } => {
                let repo = require_artifacts(&self.artifacts)?;
                let current = repo.get(artifact_id).await?.ok_or_else(|| {
                    CoreError::not_found(format!("artifact {artifact_id} not found"))
                })?;
                let Some(role_artifact) = current.role_artifact else {
                    return Err(CoreError::validation(format!(
                        "artifact {artifact_id} is not a role artifact"
                    )));
                };
                let from = role_artifact.status;
                if from == to {
                    return Ok(vec![]);
                }
                if !from.can_transition_to(to) {
                    return Err(CoreError::conflict(format!(
                        "role artifact transition {} -> {} is not allowed",
                        from.as_str(),
                        to.as_str()
                    )));
                }
                Ok(vec![Event::RoleArtifactStatusChanged {
                    artifact_id,
                    from,
                    to,
                    at: time::now(),
                }])
            }
        }
    }
}

/// Where a `MaterializePlan` batch lands its tasks: a fresh plan (position 0,
/// no members) or an existing one (`plan_id` append).
struct MaterializeTarget<'a> {
    plan_id: PlanId,
    project_id: ProjectId,
    git_context: Option<&'a daruma_domain::GitContext>,
    first_position: u32,
    /// Tasks already in the plan: a re-delivered one is not added twice.
    members: &'a std::collections::HashSet<TaskId>,
    /// Commented on every new task (append from a differing source).
    source_note: Option<&'a str>,
}

impl CommandHandler {
    /// ADR-0007 Q5: one `TaskCreated` (or, for a known `external_key`, the
    /// re-delivery comment) plus one `PlanTaskAdded` per task, in order.
    async fn materialized_task_events(
        &self,
        target: MaterializeTarget<'_>,
        tasks: Vec<daruma_domain::NewTask>,
        actor: &Actor,
    ) -> Result<Vec<Event>> {
        let project_id = target.project_id;
        let mut events = Vec::new();
        let mut position = target.first_position;
        let mut batch_external_keys = std::collections::HashSet::new();
        let graph = tasks
            .iter()
            .any(|t| t.key.is_some() || !t.depends_on.is_empty() || !t.blocks.is_empty());
        let mut ids = std::collections::HashMap::new();
        let mut requests = Vec::new();
        for mut task in tasks {
            let key = task.key.take();
            let depends_on = std::mem::take(&mut task.depends_on);
            let blocks = std::mem::take(&mut task.blocks);
            if graph && (task.id.is_some() || task.project_id.is_some_and(|p| p != project_id)) {
                return Err(CoreError::validation(
                    "graph tasks use local keys and the plan project",
                ));
            }
            let t_title = task.title.trim().to_string();
            if t_title.is_empty() {
                return Err(CoreError::validation("task title must not be empty"));
            }
            if t_title.len() > 500 {
                return Err(CoreError::validation(
                    "task title must not exceed 500 characters",
                ));
            }
            task.title = t_title;
            normalize_external_key(&mut task);
            if let Some(external_key) = task.external_key.as_ref() {
                if !batch_external_keys.insert(external_key.clone()) {
                    return Err(CoreError::validation(format!(
                        "duplicate_external_key_in_materialize_plan: `{external_key}`"
                    )));
                }
            }
            // Та же причина: задача приехала внутри решённого плана, с
            // позицией и зависимостями — она уже разобрана. `Inbox` по
            // умолчанию ставил бы её в очередь на триаж, которого для
            // плановой задачи не бывает.
            if task.status.is_none() {
                task.status = Some(Status::Todo);
            }
            // A materialised task is plan-owned (Q1): its project is
            // always the plan project, regardless of caller input.
            task.project_id = Some(project_id);
            let existing = match task.external_key.clone() {
                Some(key) => self
                    .tasks
                    .find_by_external_key(&key)
                    .await?
                    .map(|task| (key, task)),
                None => None,
            };
            let task_id = if let Some((ext_key, existing)) = existing {
                if existing.project_id != Some(project_id) {
                    return Err(CoreError::validation(format!(
                        "external_key_project_mismatch: external_key `{ext_key}` belongs to project {:?}, not plan project {project_id}",
                        existing.project_id
                    )));
                }
                events.extend(redelivered_create_events(
                    existing.id,
                    &ext_key,
                    &task,
                    actor,
                ));
                existing.id
            } else {
                let task_id = task.id.unwrap_or_else(TaskId::new);
                task.id = Some(task_id);
                events.push(Event::TaskCreated { task });
                // NewTask has no git_context; inherit through the existing
                // update event in the same batch, only for new tasks.
                if let Some(context) = target.git_context {
                    events.push(Event::TaskUpdated {
                        task_id,
                        patch: daruma_domain::TaskPatch {
                            git_context: Some(Some(context.clone())),
                            ..Default::default()
                        },
                    });
                }
                if let Some(note) = target.source_note {
                    events.extend(task_comment_events(task_id, note.to_string(), actor));
                }
                task_id
            };
            if graph {
                let key = key
                    .filter(|k| !k.trim().is_empty() && k.trim() == k)
                    .ok_or_else(|| {
                        CoreError::validation("every graph task needs a non-empty key")
                    })?;
                if ids.insert(key, task_id).is_some() {
                    return Err(CoreError::validation("duplicate task key"));
                }
                requests.push((task_id, depends_on, blocks));
            }
            if target.members.contains(&task_id) {
                continue;
            }
            events.push(Event::PlanTaskAdded {
                plan_id: target.plan_id,
                task_id,
                position,
                depends_on: Vec::new(),
            });
            position += 1;
        }
        let resolve = |key: &String| {
            ids.get(key)
                .copied()
                .ok_or_else(|| CoreError::validation(format!("unknown local task key: {key}")))
        };
        let mut edges = std::collections::HashSet::new();
        let mut memberships = std::collections::HashMap::new();
        for (task_id, deps, blocks) in requests {
            for dep in deps {
                let from = resolve(&dep)?;
                if !edges.insert((from, task_id)) {
                    return Err(CoreError::validation("duplicate dependency"));
                }
                if target.members.contains(&task_id) {
                    return Err(CoreError::validation(
                        "cannot replace dependencies of an existing member",
                    ));
                }
                memberships
                    .entry(task_id)
                    .or_insert_with(Vec::new)
                    .push(from);
            }
            for key in blocks {
                let to = resolve(&key)?;
                if !edges.insert((task_id, to)) {
                    return Err(CoreError::validation("duplicate dependency"));
                }
                events.push(Event::TaskLinked {
                    relation_id: RelationId::new(),
                    from: task_id,
                    to,
                    kind: daruma_domain::RelationKind::Blocks,
                    actor: actor.clone(),
                    occurred_at: time::now(),
                });
            }
        }
        for event in &mut events {
            if let Event::PlanTaskAdded {
                task_id,
                depends_on,
                ..
            } = event
            {
                if let Some(deps) = memberships.remove(task_id) {
                    *depends_on = deps;
                }
            }
        }
        Ok(events)
    }

    /// `MaterializePlan` with `plan_id`: append the tasks to that existing
    /// plan, so follow-up work on one issue stays in one plan. The plan keeps
    /// its own title, project and source; a completed plan is reopened in the
    /// same batch, an abandoned or archived one is refused.
    async fn append_materialized_tasks(
        &self,
        plan_id: PlanId,
        plan: daruma_domain::NewPlan,
        tasks: Vec<daruma_domain::NewTask>,
        actor: &Actor,
    ) -> Result<Vec<Event>> {
        let plan_repo = self
            .plans
            .as_ref()
            .ok_or_else(|| CoreError::storage("plan repository not configured"))?;
        let existing = plan_repo
            .get(plan_id)
            .await?
            .ok_or_else(|| CoreError::not_found(format!("plan {plan_id}")))?;
        if plan.project_id != existing.project_id
            && tasks.iter().any(|task| {
                task.key.is_some() || !task.depends_on.is_empty() || !task.blocks.is_empty()
            })
        {
            return Err(CoreError::validation(
                "graph project does not match existing plan",
            ));
        }
        if existing.archived_at.is_some() {
            return Err(CoreError::validation(format!(
                "plan {plan_id} is archived: tasks cannot be added to it, materialize a new plan"
            )));
        }
        let mut events = Vec::new();
        match existing.status {
            PlanStatus::Abandoned => {
                return Err(CoreError::validation(format!(
                "plan {plan_id} is abandoned: tasks cannot be added to it, materialize a new plan"
            )))
            }
            PlanStatus::Completed => events.push(Event::PlanStatusChanged {
                plan_id,
                from: PlanStatus::Completed,
                to: PlanStatus::Active,
            }),
            PlanStatus::Draft | PlanStatus::Active => {}
        }
        let source_note = self.appended_source_note(&existing, &plan).await?;
        let members = plan_repo.list_plan_tasks_ordered(plan_id).await?;
        // The plan stores no git context: the request's wins, else the latest
        // one its tasks carry.
        let git_context = match plan.git_context {
            Some(context) => Some(context.normalized().map_err(CoreError::validation)?),
            None => {
                let mut found = None;
                for member in members.iter().rev() {
                    if let Some(task) = self.tasks.get(member.task_id).await? {
                        if task.git_context.is_some() {
                            found = task.git_context;
                            break;
                        }
                    }
                }
                found
            }
        };
        let member_ids = members.iter().map(|member| member.task_id).collect();
        events.extend(
            self.materialized_task_events(
                MaterializeTarget {
                    plan_id,
                    project_id: existing.project_id,
                    git_context: git_context.as_ref(),
                    first_position: members.last().map_or(0, |member| member.position + 1),
                    members: &member_ids,
                    source_note: source_note.as_deref(),
                },
                tasks,
                actor,
            )
            .await?,
        );
        Ok(events)
    }
}

/// Borrow the rule repo or return a clean "not configured" error. Every rule
/// CRUD command needs it; centralised so the message stays consistent.
fn require_rules(rules: &Option<Arc<RuleRepo>>) -> Result<&Arc<RuleRepo>> {
    rules
        .as_ref()
        .ok_or_else(|| CoreError::storage("rule repository not configured"))
}

/// ADR-0007 Q5: bind every `TaskCreated` in a `MaterializePlan` batch to the
/// batch's `PlanCreated` event id, so a plan-derived task's `source_event_id`
/// points at the real event that created its plan. An append to an existing
/// plan (`plan_id`) has no `PlanCreated`: its anchor is the batch's reopening
/// `PlanStatusChanged`, else its first `PlanTaskAdded`. Runs after envelope
/// ids are assigned (they are unknown while the events are still bare
/// payloads) and before persistence. No-op without an anchor (defensive).
fn relink_materialised_provenance(envelopes: &mut [EventEnvelope]) {
    let anchor = |wanted: fn(&Event) -> bool| {
        envelopes
            .iter()
            .find(|env| wanted(&env.payload))
            .map(|env| env.id)
    };
    let plan_event_id = anchor(|e| matches!(e, Event::PlanCreated { .. }))
        .or_else(|| anchor(|e| matches!(e, Event::PlanStatusChanged { .. })))
        .or_else(|| anchor(|e| matches!(e, Event::PlanTaskAdded { .. })));
    let Some(plan_event_id) = plan_event_id else {
        return;
    };
    for env in envelopes.iter_mut() {
        if let Event::TaskCreated { task } = &mut env.payload {
            task.source_event_id = Some(plan_event_id);
        }
    }
}

/// §3.8.10: bind every `TaskCreated` in a `SplitTask` batch to the batch's
/// `TaskSplitGenerated` event id. The two events project the same children, and
/// the later `TaskCreated` is a full upsert, so it has to state the same origin
/// the split projection recorded. Runs after envelope ids are assigned and
/// before persistence, so the stored log replays to the same links. No-op
/// without a split event (defensive).
fn relink_split_provenance(envelopes: &mut [EventEnvelope]) {
    let split_event_id = envelopes
        .iter()
        .find(|env| matches!(env.payload, Event::TaskSplitGenerated { .. }))
        .map(|env| env.id);
    let Some(split_event_id) = split_event_id else {
        return;
    };
    for env in envelopes.iter_mut() {
        if let Event::TaskCreated { task } = &mut env.payload {
            task.source_event_id = Some(split_event_id);
        }
    }
}

/// Build one `RuleFired` audit event per acting rule from a gate decision.
///
/// `outcomes` yields `(details, message)` for each rule that warned, blocked or
/// was overridden; `details` is the per-rule JSON the gate already assembled
/// (`rule_id`, `rule_key`). A rule whose `details` carries no parseable
/// `rule_id` is skipped — the audit log records identified rules, never
/// guesses. `override_reason` rides every event of an `overridden` batch.
fn rule_fired_events<'a>(
    check: &GateCheck,
    actor: &Actor,
    decision: EventRuleDecision,
    override_reason: Option<&str>,
    outcomes: impl Iterator<Item = (&'a serde_json::Value, &'a str)>,
) -> Vec<Event> {
    let now = time::now();
    let trigger = check.trigger.as_str().to_string();
    outcomes
        .filter_map(|(details, message)| {
            let rule_id: daruma_shared::RuleId = details
                .get("rule_id")
                .and_then(|v| v.as_str())?
                .parse()
                .ok()?;
            let rule_key = details
                .get("rule_key")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            Some(Event::RuleFired {
                rule_id,
                rule_key,
                decision,
                trigger: trigger.clone(),
                actor: actor.clone(),
                project_id: check.project_id,
                plan_id: check.plan_id,
                task_id: check.task_id,
                message: message.to_string(),
                override_reason: override_reason.map(str::to_string),
                at: now,
            })
        })
        .collect()
}

/// Flatten a `GateDecision::Blocked` `details` into `(per-rule details, message)`
/// pairs for [`rule_fired_events`]. The bundled `RuleEngine` packs every blocked
/// rule into `details.outcomes`; the fallback to the top-level `details` keeps a
/// single `RuleFired` for any other `LifecycleGate` impl whose `Blocked` payload
/// has no structured outcomes (e.g. a custom gate, exercised by the tests).
pub(crate) fn blocked_outcomes(
    details: &serde_json::Value,
    message: &str,
) -> Vec<(serde_json::Value, String)> {
    if let Some(outcomes) = details.get("outcomes").and_then(|v| v.as_array()) {
        let blocked: Vec<_> = outcomes
            .iter()
            .filter(|o| o.get("decision").and_then(|d| d.as_str()) == Some("blocked"))
            .map(|o| {
                let msg = o
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or(message)
                    .to_string();
                (o.clone(), msg)
            })
            .collect();
        if !blocked.is_empty() {
            return blocked;
        }
    }
    vec![(details.clone(), message.to_string())]
}

/// Borrow the evidence repo or return a clean "not configured" error.
fn require_evidence(evidence: &Option<Arc<EvidenceRepo>>) -> Result<&Arc<EvidenceRepo>> {
    evidence
        .as_ref()
        .ok_or_else(|| CoreError::storage("evidence repository not configured"))
}

/// Borrow the artifact repo or return a clean "not configured" error.
fn require_artifacts(artifacts: &Option<Arc<ArtifactRepo>>) -> Result<&Arc<ArtifactRepo>> {
    artifacts
        .as_ref()
        .ok_or_else(|| CoreError::storage("artifact repository not configured"))
}

/// ADR-0019 п.4: a deprecation without a reason must point at its replacement
/// through an incoming `supersedes` relation.
async fn require_artifact_replacement(
    repo: &ArtifactRepo,
    artifact_id: daruma_shared::ArtifactId,
) -> Result<()> {
    let replaced = repo
        .relations_for(artifact_id)
        .await?
        .iter()
        .any(|relation| {
            relation.to_id == artifact_id
                && relation.kind == daruma_domain::ArtifactRelationKind::Supersedes
        });
    if replaced {
        return Ok(());
    }
    Err(CoreError::validation(format!(
        "deprecating artifact {artifact_id} needs a reason or an incoming supersedes relation"
    )))
}

/// Fetch the document or return `not_found`. Used by every Document-mutation
/// command except `CreateDocument`. Centralised so the "no repo wired" and
/// "no such id" error messages stay consistent.
async fn require_document(
    documents: &Option<Arc<DocumentRepo>>,
    id: DocumentId,
) -> Result<daruma_domain::Document> {
    let repo = documents
        .as_ref()
        .ok_or_else(|| CoreError::storage("document repository not configured"))?;
    repo.get(id)
        .await?
        .ok_or_else(|| CoreError::not_found(format!("document {id}")))
}

// ── bulk-op helpers (§3.7.7 / LIN B.7) ────────────────────────────────────────

/// Hard cap on the number of ids accepted by a single bulk command.
const BULK_OP_CAP: usize = 50;

/// §3.8.2 — maximum byte length of a `RunNoteAppended.body` payload.
/// Free-form narrative, not full markdown documents; 4 KiB keeps any single
/// note small enough to embed inline in WS / inbox frames.
const RUN_NOTE_MAX_BYTES: usize = 4096;

/// Validate that a deduped bulk-op id list is non-empty and within the cap.
fn validate_bulk_cap(n: usize) -> Result<()> {
    if n == 0 {
        return Err(CoreError::validation("bulk op requires at least 1 id"));
    }
    if n > BULK_OP_CAP {
        return Err(CoreError::validation(format!(
            "bulk size {n} exceeds cap of {BULK_OP_CAP}"
        )));
    }
    Ok(())
}

/// Deduplicate `TaskId`s while preserving first-seen order.
fn dedupe_ids(ids: &[TaskId]) -> Vec<TaskId> {
    let mut seen = std::collections::HashSet::with_capacity(ids.len());
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if seen.insert(*id) {
            out.push(*id);
        }
    }
    out
}

/// Render the audit-comment body appended to an existing task when a create
/// is re-delivered under a known `external_key`. Captures the incoming
/// context (title / description) so nothing is lost, without overwriting the
/// task's own fields.
fn redelivered_create_comment_body(external_key: &str, task: &daruma_domain::NewTask) -> String {
    let mut body = format!(
        "Re-delivered create for external_key `{external_key}` (existing task kept; \
         context recorded here instead of duplicating).\nTitle: {}",
        task.title
    );
    if let Some(desc) = task.description.as_deref() {
        let desc = desc.trim();
        if !desc.is_empty() {
            body.push_str("\nDescription: ");
            body.push_str(desc);
        }
    }
    for criterion in &task.acceptance_criteria {
        body.push_str("\nAcceptance criterion: ");
        body.push_str(criterion);
    }
    body
}

fn normalize_external_key(task: &mut daruma_domain::NewTask) {
    task.external_key = task
        .external_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned);
}

fn redelivered_create_events(
    task_id: TaskId,
    external_key: &str,
    task: &daruma_domain::NewTask,
    actor: &Actor,
) -> Vec<Event> {
    task_comment_events(
        task_id,
        redelivered_create_comment_body(external_key, task),
        actor,
    )
}

/// A research comment on `task_id` written inside a command batch.
fn task_comment_events(task_id: TaskId, body: String, actor: &Actor) -> Vec<Event> {
    let preview: String = body.chars().take(80).collect();
    let comment = Comment::from_new(
        daruma_domain::NewComment {
            id: None,
            task_id,
            body,
            parent_id: None,
            kind: Some(daruma_domain::CommentKind::Research),
        },
        actor.clone(),
        time::now(),
    );
    let comment_id = comment.id;
    vec![
        Event::CommentAdded { comment },
        Event::TaskCommented {
            task_id,
            comment_id,
            author: actor.clone(),
            preview,
        },
    ]
}

// ── tests ─────────────────────────────────────────────────────────────────────

/// A position set by the pipeline caller starts with an empty fan-in: only
/// `close_pipeline_stage` records closed instances (ADR-0011 п.4).
fn validate_pipeline_target(position: &daruma_domain::PipelinePosition) -> Result<()> {
    position.validate().map_err(CoreError::validation)?;
    if !position.closed.is_empty() {
        return Err(CoreError::validation(
            "pipeline_position.closed is filled only by close_pipeline_stage",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use daruma_domain::{Actor, AgentSession, NewTask, PlanStatus as PS, Run, SessionArtifactKind};
    use daruma_events::{Event, EventStore};
    use daruma_shared::{EventId, ProjectId, RunId, TaskId};
    use daruma_storage::{
        ActivityRepo, AgentClaimRepo, CommentRepo, Db, PlanRepo, ProjectRepo, RunRepo,
        SqliteEventStore, TaskRepo,
    };
    use std::{collections::HashMap, sync::Mutex};

    use crate::{
        repos::{ExternalRefRepository, PlanRepository, RunRepository, SessionRepository},
        search::{SearchHit, SearchIndexItem, SearchProvider, SearchQuery},
    };

    // ── Original task/project test stack (unchanged) ──────────────────────────

    async fn build_stack() -> (CommandHandler, Arc<dyn EventStore>, Arc<TaskRepo>) {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let pool = db.pool().clone();
        let store: Arc<dyn EventStore> = Arc::new(SqliteEventStore::new(pool.clone()));
        let tasks = Arc::new(TaskRepo::new(pool.clone()));
        let projects = Arc::new(ProjectRepo::new(pool.clone()));
        let comments = Arc::new(CommentRepo::new(pool.clone()));
        let activity = Arc::new(ActivityRepo::new(pool.clone()));
        let bus = EventBus::default();
        let handler = CommandHandler::new(
            store.clone(),
            tasks.clone(),
            projects.clone(),
            comments,
            activity,
            bus,
        );
        (handler, store, tasks)
    }

    // ── In-memory stub repos ──────────────────────────────────────────────────

    #[derive(Default)]
    struct MemRunRepo {
        runs: Mutex<HashMap<RunId, Run>>,
        steps: Mutex<HashMap<RunId, Vec<daruma_domain::RunStep>>>,
    }

    #[async_trait]
    impl RunRepository for MemRunRepo {
        async fn get(&self, id: RunId) -> daruma_shared::Result<Option<Run>> {
            Ok(self.runs.lock().unwrap().get(&id).cloned())
        }

        async fn list_active_for_plan(&self, plan_id: PlanId) -> daruma_shared::Result<Vec<Run>> {
            Ok(self
                .runs
                .lock()
                .unwrap()
                .values()
                .filter(|r| r.plan_id == plan_id && r.status == RunStatus::Active)
                .cloned()
                .collect())
        }

        async fn list_steps(
            &self,
            run_id: RunId,
        ) -> daruma_shared::Result<Vec<daruma_domain::RunStep>> {
            Ok(self
                .steps
                .lock()
                .unwrap()
                .get(&run_id)
                .cloned()
                .unwrap_or_default())
        }

        async fn current_step_task(&self, run_id: RunId) -> daruma_shared::Result<Option<TaskId>> {
            // Steps are kept in start order, so the last open one is current.
            Ok(self.steps.lock().unwrap().get(&run_id).and_then(|steps| {
                steps
                    .iter()
                    .rev()
                    .find(|s| s.finished_at.is_none())
                    .map(|s| s.task_id)
            }))
        }

        async fn list_unresponsive_candidates(
            &self,
            _threshold: std::time::Duration,
            _now: daruma_shared::Timestamp,
        ) -> daruma_shared::Result<Vec<RunId>> {
            Ok(vec![])
        }

        async fn list_stale_candidates(
            &self,
            _threshold: std::time::Duration,
            _now: daruma_shared::Timestamp,
        ) -> daruma_shared::Result<Vec<RunId>> {
            Ok(vec![])
        }

        async fn apply_event(&self, env: &EventEnvelope) -> daruma_shared::Result<()> {
            match &env.payload {
                Event::RunStarted { run } => {
                    self.runs.lock().unwrap().insert(run.id, run.clone());
                }
                Event::RunStepStarted {
                    run_id,
                    task_id,
                    at,
                } => {
                    self.steps.lock().unwrap().entry(*run_id).or_default().push(
                        daruma_domain::RunStep {
                            task_id: *task_id,
                            started_at: *at,
                            finished_at: None,
                            outcome: None,
                        },
                    );
                }
                Event::RunStepFinished {
                    run_id,
                    task_id,
                    outcome,
                    at,
                } => {
                    // Mirrors the storage projection: close the latest open
                    // step of this task.
                    let mut steps = self.steps.lock().unwrap();
                    if let Some(step) = steps.get_mut(run_id).and_then(|steps| {
                        steps
                            .iter_mut()
                            .rev()
                            .find(|s| s.task_id == *task_id && s.finished_at.is_none())
                    }) {
                        step.finished_at = Some(*at);
                        step.outcome = serde_json::to_value(outcome).ok();
                    }
                }
                Event::RunCompleted { run_id, at } => {
                    if let Some(r) = self.runs.lock().unwrap().get_mut(run_id) {
                        r.status = RunStatus::Completed;
                        r.ended_at = Some(*at);
                    }
                }
                Event::RunFailed { run_id, reason, at } => {
                    if let Some(r) = self.runs.lock().unwrap().get_mut(run_id) {
                        r.status = RunStatus::Failed;
                        r.ended_at = Some(*at);
                        r.outcome = Some(reason.clone());
                    }
                }
                Event::RunAborted { run_id, reason, at } => {
                    if let Some(r) = self.runs.lock().unwrap().get_mut(run_id) {
                        r.status = RunStatus::Aborted;
                        r.ended_at = Some(*at);
                        r.outcome = Some(reason.clone());
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct MemSessionRepo {
        sessions: Mutex<HashMap<AgentSessionId, AgentSession>>,
    }

    #[async_trait]
    impl SessionRepository for MemSessionRepo {
        async fn get(&self, id: AgentSessionId) -> daruma_shared::Result<Option<AgentSession>> {
            Ok(self.sessions.lock().unwrap().get(&id).cloned())
        }

        async fn apply_event(&self, env: &EventEnvelope) -> daruma_shared::Result<()> {
            match &env.payload {
                Event::AgentSessionStarted { session } => {
                    self.sessions
                        .lock()
                        .unwrap()
                        .insert(session.id, session.clone());
                }
                Event::AgentSessionEnded { session_id, at } => {
                    if let Some(s) = self.sessions.lock().unwrap().get_mut(session_id) {
                        s.ended_at = Some(*at);
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct MemExtRefRepo {
        refs: Mutex<HashMap<(String, String, String), String>>,
    }

    impl MemExtRefRepo {
        fn seed(&self, tenant: &str, kind: &str, ext_id: &str, internal_id: &str) {
            self.refs.lock().unwrap().insert(
                (tenant.into(), kind.into(), ext_id.into()),
                internal_id.into(),
            );
        }
    }

    #[async_trait]
    impl ExternalRefRepository for MemExtRefRepo {
        async fn lookup(
            &self,
            tenant: &str,
            kind: &str,
            external_id: &str,
        ) -> daruma_shared::Result<Option<String>> {
            Ok(self
                .refs
                .lock()
                .unwrap()
                .get(&(tenant.into(), kind.into(), external_id.into()))
                .cloned())
        }

        async fn apply_event(&self, _env: &EventEnvelope) -> daruma_shared::Result<()> {
            Ok(())
        }
    }

    struct RecordingSearchProvider {
        tx: tokio::sync::mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl SearchProvider for RecordingSearchProvider {
        async fn search(&self, _query: SearchQuery) -> daruma_shared::Result<Vec<SearchHit>> {
            Ok(Vec::new())
        }

        async fn index(&self, item: SearchIndexItem) -> daruma_shared::Result<()> {
            if let SearchIndexItem::Task(task) = item {
                let _ = self.tx.send(format!("task:{}", task.title));
            }
            Ok(())
        }
    }

    /// Use the same SQLite plan projection as the materialization transaction.
    async fn build_plan_stack() -> (
        CommandHandler,
        Arc<PlanRepo>,
        Arc<MemRunRepo>,
        Arc<MemSessionRepo>,
        Arc<MemExtRefRepo>,
        Arc<TaskRepo>,
    ) {
        let db = Db::memory().await.unwrap();
        db.migrate().await.unwrap();
        let pool = db.pool().clone();
        let store: Arc<dyn EventStore> = Arc::new(SqliteEventStore::new(pool.clone()));
        let tasks = Arc::new(TaskRepo::new(pool.clone()));
        let projects = Arc::new(ProjectRepo::new(pool.clone()));
        let comments = Arc::new(CommentRepo::new(pool.clone()));
        let activity = Arc::new(ActivityRepo::new(pool.clone()));
        let bus = EventBus::default();

        let plans = Arc::new(PlanRepo::new(pool.clone()));
        let runs = Arc::new(MemRunRepo::default());
        let sessions = Arc::new(MemSessionRepo::default());
        let ext_refs = Arc::new(MemExtRefRepo::default());

        let handler = CommandHandler::new(store, tasks.clone(), projects, comments, activity, bus)
            .with_plans(plans.clone() as Arc<dyn PlanRepository>)
            .with_runs(runs.clone() as Arc<dyn RunRepository>)
            .with_sessions(sessions.clone() as Arc<dyn SessionRepository>)
            .with_external_refs(ext_refs.clone() as Arc<dyn ExternalRefRepository>)
            .with_claims(Arc::new(AgentClaimRepo::new(pool)));

        (handler, plans, runs, sessions, ext_refs, tasks)
    }

    // ── Original task / project tests (unchanged) ─────────────────────────────

    #[tokio::test]
    async fn create_task_produces_event_and_projection() {
        let (handler, store, tasks) = build_stack().await;

        let envs = handler
            .handle(
                Command::CreateTask {
                    task: NewTask::new("Integration test"),
                },
                Actor::user(),
            )
            .await
            .unwrap();

        assert_eq!(envs.len(), 1);
        assert!(envs[0].seq > 0);

        let events = store.load_since(0, 100).await.unwrap();
        assert_eq!(events.len(), 1);

        let all = tasks.list_all().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].title, "Integration test");
    }

    #[tokio::test]
    async fn create_task_updates_search_index_asynchronously() {
        let (handler, _store, _tasks) = build_stack().await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let handler = handler.with_search_provider(Arc::new(RecordingSearchProvider { tx }));

        handler
            .handle(
                Command::CreateTask {
                    task: NewTask::new("Indexed task"),
                },
                Actor::user(),
            )
            .await
            .unwrap();

        let indexed = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(indexed, "task:Indexed task");
    }

    /// Idempotent create by `external_key`: two creates carrying the same key
    /// in one workspace yield EXACTLY one task (same id), and two distinct
    /// events — one per call: `TaskCreated` for the first, `CommentAdded` for
    /// the re-delivery (context appended to the existing task, not a duplicate).
    /// Mirrors `create_plan_with_existing_external_ref_is_idempotent`.
    #[tokio::test]
    async fn create_task_with_existing_external_key_is_idempotent() {
        let (handler, _store, tasks) = build_stack().await;

        let make = |title: &str| Command::CreateTask {
            task: NewTask {
                external_key: Some("wh-123".into()),
                description: Some(format!("payload for {title}")),
                ..NewTask::new(title)
            },
        };

        // First delivery → a real task is created.
        let first = handler
            .handle(make("Imported task"), Actor::user())
            .await
            .unwrap();
        let task_id = match &first[0].payload {
            Event::TaskCreated { task } => task.id.unwrap(),
            other => panic!("expected TaskCreated, got {other:?}"),
        };
        assert!(
            first
                .iter()
                .all(|e| !matches!(e.payload, Event::CommentAdded { .. })),
            "first create must not add a comment"
        );

        // Second delivery with the same key → NO new task; the incoming
        // context lands as a comment on the existing task.
        let second = handler
            .handle(make("Imported task (redelivered)"), Actor::user())
            .await
            .unwrap();
        assert!(
            second
                .iter()
                .all(|e| !matches!(e.payload, Event::TaskCreated { .. })),
            "re-delivery must not spawn a second task"
        );
        let comment_task_id = match &second[0].payload {
            Event::CommentAdded { comment } => comment.task_id,
            other => panic!("expected CommentAdded, got {other:?}"),
        };
        assert_eq!(
            comment_task_id, task_id,
            "comment must attach to the existing task"
        );

        // Two distinct events across the two calls (one per create).
        assert_ne!(first[0].id, second[0].id);

        // EXACTLY one task in the workspace, carrying the external key.
        let all = tasks.list_all().await.unwrap();
        assert_eq!(all.len(), 1, "external_key must dedupe to a single task");
        assert_eq!(all[0].id, task_id);
        assert_eq!(all[0].external_key.as_deref(), Some("wh-123"));

        // Lookup by key resolves to the same task.
        let found = tasks.find_by_external_key("wh-123").await.unwrap();
        assert_eq!(found.map(|t| t.id), Some(task_id));
    }

    #[tokio::test]
    async fn create_task_without_external_key_is_unchanged() {
        let (handler, _store, tasks) = build_stack().await;

        // Two ordinary creates (no external_key) remain two independent tasks.
        for title in ["one", "two"] {
            handler
                .handle(
                    Command::CreateTask {
                        task: NewTask::new(title),
                    },
                    Actor::user(),
                )
                .await
                .unwrap();
        }
        assert_eq!(tasks.list_all().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn complete_task_emits_three_events_and_conflicts_on_repeat() {
        let (handler, store, tasks) = build_stack().await;

        let task_id = {
            let envs = handler
                .handle(
                    Command::CreateTask {
                        task: NewTask::new("Complete me"),
                    },
                    Actor::user(),
                )
                .await
                .unwrap();
            match &envs[0].payload {
                Event::TaskCreated { task } => task.id.unwrap(),
                _ => panic!("expected TaskCreated"),
            }
        };

        let complete_envs = handler
            .handle(
                Command::CompleteTask {
                    id: task_id,
                    note: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
        assert_eq!(complete_envs.len(), 3);

        assert_eq!(store.load_since(0, 100).await.unwrap().len(), 4);

        let task = tasks.get(task_id).await.unwrap().unwrap();
        assert_eq!(task.status, daruma_domain::Status::Done);
        assert!(task.completed_at.is_some());

        let err = handler
            .handle(
                Command::CompleteTask {
                    id: task_id,
                    note: None,
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, daruma_shared::CoreError::Conflict(_)));
    }

    #[tokio::test]
    async fn split_task_creates_subtasks_in_projection() {
        let (handler, store, tasks) = build_stack().await;

        let parent_id = {
            let envs = handler
                .handle(
                    Command::CreateTask {
                        task: NewTask::new("Parent"),
                    },
                    Actor::user(),
                )
                .await
                .unwrap();
            match &envs[0].payload {
                Event::TaskCreated { task } => task.id.unwrap(),
                _ => panic!("expected TaskCreated"),
            }
        };

        let split_envs = handler
            .handle(
                Command::SplitTask {
                    parent: parent_id,
                    subtasks: vec![NewTask::new("Sub A"), NewTask::new("Sub B")],
                },
                Actor::user(),
            )
            .await
            .unwrap();

        assert_eq!(split_envs.len(), 3);
        assert_eq!(store.load_since(0, 100).await.unwrap().len(), 4);
        assert_eq!(tasks.list_all().await.unwrap().len(), 3);
    }

    /// §3.8.10: every child of a split points at that split's
    /// `TaskSplitGenerated`, and a nested split at its own event, both in the
    /// live projection and when the stored log is replayed into a clean store.
    #[tokio::test]
    async fn split_children_keep_split_provenance_through_replay() {
        fn split_event(envs: &[EventEnvelope]) -> EventId {
            envs.iter()
                .find(|env| matches!(env.payload, Event::TaskSplitGenerated { .. }))
                .expect("batch has TaskSplitGenerated")
                .id
        }

        let (handler, store, tasks) = build_stack().await;
        let parent = created_task_ids(
            &handler
                .handle(
                    Command::CreateTask {
                        task: NewTask::new("Parent"),
                    },
                    Actor::user(),
                )
                .await
                .unwrap(),
        )[0];

        let split = handler
            .handle(
                Command::SplitTask {
                    parent,
                    subtasks: vec![NewTask::new("Sub A"), NewTask::new("Sub B")],
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let children = created_task_ids(&split);
        let split_id = split_event(&split);
        assert_eq!(children.len(), 2);

        let nested = handler
            .handle(
                Command::SplitTask {
                    parent: children[0],
                    subtasks: vec![NewTask::new("Sub A1"), NewTask::new("Sub A2")],
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let grandchildren = created_task_ids(&nested);
        let nested_id = split_event(&nested);
        assert_ne!(nested_id, split_id);

        let expected: Vec<(TaskId, Option<EventId>)> = vec![
            (parent, None),
            (children[0], Some(split_id)),
            (children[1], Some(split_id)),
            (grandchildren[0], Some(nested_id)),
            (grandchildren[1], Some(nested_id)),
        ];
        for (task_id, source) in &expected {
            let task = tasks.get(*task_id).await.unwrap().unwrap();
            assert_eq!(task.source_event_id, *source, "{}", task.title);
        }

        let (_, _, clean) = build_stack().await;
        for env in store.load_since(0, 100).await.unwrap() {
            clean.apply_event(&env).await.unwrap();
        }
        for (task_id, source) in &expected {
            let task = clean.get(*task_id).await.unwrap().unwrap();
            assert_eq!(task.source_event_id, *source, "replay {}", task.title);
        }
    }

    #[tokio::test]
    async fn add_comment_emits_comment_added() {
        use daruma_domain::NewComment;

        let (handler, _store, _tasks) = build_stack().await;

        let task_id = TaskId::new();
        let envs = handler
            .handle(
                Command::AddComment {
                    comment: NewComment {
                        id: None,
                        task_id,
                        body: "looks good".to_string(),
                        parent_id: None,
                        kind: None,
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap();

        assert_eq!(envs.len(), 2);
        assert!(
            matches!(&envs[0].payload, Event::CommentAdded { comment } if comment.task_id == task_id)
        );
        assert!(
            matches!(&envs[1].payload, Event::TaskCommented { task_id: t, .. } if *t == task_id)
        );
    }

    #[tokio::test]
    async fn add_comment_rejects_empty_body() {
        use daruma_domain::NewComment;

        let (handler, _store, _tasks) = build_stack().await;

        let err = handler
            .handle(
                Command::AddComment {
                    comment: NewComment {
                        id: None,
                        task_id: TaskId::new(),
                        body: "   ".to_string(),
                        parent_id: None,
                        kind: None,
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap_err();

        assert!(matches!(err, CoreError::Validation(_)));
    }

    #[tokio::test]
    async fn edit_deleted_comment_returns_not_found() {
        use daruma_domain::{CommentPatch, NewComment};

        let (handler, _store, _tasks) = build_stack().await;

        let task_id = TaskId::new();

        let envs = handler
            .handle(
                Command::AddComment {
                    comment: NewComment {
                        id: None,
                        task_id,
                        body: "original".to_string(),
                        parent_id: None,
                        kind: None,
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let comment_id = match &envs[0].payload {
            Event::CommentAdded { comment } => comment.id,
            _ => panic!("expected CommentAdded"),
        };

        handler
            .handle(Command::DeleteComment { id: comment_id }, Actor::user())
            .await
            .unwrap();

        let err = handler
            .handle(
                Command::EditComment {
                    id: comment_id,
                    patch: CommentPatch {
                        body: Some("new body".to_string()),
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap_err();

        assert!(matches!(err, CoreError::NotFound(_)));
    }

    // ── Plan / Run / Session / Claim tests (W2.2) ─────────────────────────────

    /// Helper: create a plan and return its id.
    async fn create_active_plan(handler: &CommandHandler, project_id: ProjectId) -> PlanId {
        use daruma_domain::NewPlan;

        let envs = handler
            .handle(
                Command::CreatePlan {
                    plan: NewPlan::new("Test plan", project_id, Actor::user()),
                    external_ref: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let plan_id = match &envs[0].payload {
            Event::PlanCreated { plan } => plan.id,
            _ => panic!("expected PlanCreated"),
        };

        handler
            .handle(
                Command::SetPlanStatus {
                    plan_id,
                    status: PS::Active,
                    force: false,
                    override_reason: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();

        plan_id
    }

    #[tokio::test]
    async fn create_plan_happy_path_emits_plan_created() {
        use daruma_domain::NewPlan;

        let (handler, plans, ..) = build_plan_stack().await;
        let project_id = ProjectId::new();

        let envs = handler
            .handle(
                Command::CreatePlan {
                    plan: NewPlan::new("My plan", project_id, Actor::user()),
                    external_ref: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();

        assert_eq!(envs.len(), 1);
        let plan_id = match &envs[0].payload {
            Event::PlanCreated { plan } => {
                assert_eq!(plan.title, "My plan");
                assert_eq!(plan.project_id, project_id);
                plan.id
            }
            _ => panic!("expected PlanCreated"),
        };

        // Projection was updated via apply_event
        let stored = plans.get(plan_id).await.unwrap();
        assert!(stored.is_some());
        assert_eq!(stored.unwrap().title, "My plan");
    }

    #[tokio::test]
    async fn create_plan_rejects_empty_title() {
        use daruma_domain::NewPlan;

        let (handler, ..) = build_plan_stack().await;
        let err = handler
            .handle(
                Command::CreatePlan {
                    plan: NewPlan::new("   ", ProjectId::new(), Actor::user()),
                    external_ref: None,
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)));
    }

    #[tokio::test]
    async fn create_plan_with_existing_external_ref_is_idempotent() {
        use daruma_domain::NewPlan;

        let (handler, _, _, _, ext_refs, _) = build_plan_stack().await;
        ext_refs.seed(
            "omc",
            "plan",
            "plan-abc-001",
            "pln_00000000-0000-0000-0000-000000000001",
        );

        let envs = handler
            .handle(
                Command::CreatePlan {
                    plan: NewPlan::new("Duplicate", ProjectId::new(), Actor::user()),
                    external_ref: Some(("omc".into(), "plan".into(), "plan-abc-001".into())),
                },
                Actor::user(),
            )
            .await
            .unwrap();

        // No events emitted — idempotent no-op
        assert!(envs.is_empty());
    }

    #[tokio::test]
    async fn remove_plan_task_current_step_emits_three_events() {
        let (handler, _, runs, _, _, _tasks_repo) = build_plan_stack().await;
        let project_id = ProjectId::new();

        // Create a task in SQLite so task existence check passes
        let task_envs = handler
            .handle(
                Command::CreateTask {
                    task: NewTask::new("Step task"),
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let task_id = match &task_envs[0].payload {
            Event::TaskCreated { task } => task.id.unwrap(),
            _ => panic!(),
        };

        let plan_id = create_active_plan(&handler, project_id).await;

        // Attach task to plan
        handler
            .handle(
                Command::AddPlanTask {
                    plan_id,
                    task_id,
                    position: Some(0),
                    depends_on: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();

        // Start a run
        let agent_id = AgentId::new();
        let run_envs = handler
            .handle(
                Command::StartRun {
                    plan_id,
                    agent_id,
                    parent_run_id: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let run_id = match &run_envs[0].payload {
            Event::RunStarted { run } => run.id,
            _ => panic!(),
        };

        // Mark the task as the current step
        handler
            .handle(
                Command::RunStartStep { run_id, task_id },
                Actor::agent("agent-1"),
            )
            .await
            .unwrap();

        // Verify stub state
        assert_eq!(runs.current_step_task(run_id).await.unwrap(), Some(task_id));

        // RemovePlanTask — should detect contest and emit 3 events
        let remove_envs = handler
            .handle(Command::RemovePlanTask { plan_id, task_id }, Actor::user())
            .await
            .unwrap();

        assert_eq!(
            remove_envs.len(),
            3,
            "expected PlanTaskRemoved + TaskContested + RunStepFinished"
        );

        assert!(matches!(
            &remove_envs[0].payload,
            Event::PlanTaskRemoved { task_id: t, .. } if *t == task_id
        ));
        assert!(matches!(
            &remove_envs[1].payload,
            Event::TaskContested { task_id: t, .. } if *t == task_id
        ));
        assert!(matches!(
            &remove_envs[2].payload,
            Event::RunStepFinished {
                outcome: RunOutcome::Superseded,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn archive_plan_with_active_run_emits_three_events() {
        let (handler, _, _runs, ..) = build_plan_stack().await;
        let project_id = ProjectId::new();
        let plan_id = create_active_plan(&handler, project_id).await;

        // Start a run
        handler
            .handle(
                Command::StartRun {
                    plan_id,
                    agent_id: AgentId::new(),
                    parent_run_id: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();

        // Archive plan — should abort the run atomically
        let envs = handler
            .handle(Command::ArchivePlan { id: plan_id }, Actor::user())
            .await
            .unwrap();

        // PlanArchived + RunAborted + RunObsolescedByPlanEdit = 3
        assert_eq!(envs.len(), 3);
        assert!(matches!(&envs[0].payload, Event::PlanArchived { .. }));
        assert!(
            matches!(&envs[1].payload, Event::RunAborted { reason, .. } if reason == "plan_archived")
        );
        assert!(matches!(
            &envs[2].payload,
            Event::RunObsolescedByPlanEdit {
                kind: ObsolescenceKind::Archived,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn plan_terminal_barrier_makes_concurrent_start_lose_cleanly() {
        for delete in [false, true] {
            let db = Db::memory().await.unwrap();
            db.migrate().await.unwrap();
            let pool = db.pool().clone();
            let store: Arc<dyn EventStore> = Arc::new(SqliteEventStore::new(pool.clone()));
            let tasks = Arc::new(TaskRepo::new(pool.clone()));
            let plans = Arc::new(PlanRepo::new(pool.clone()));
            let runs = Arc::new(RunRepo::new(pool.clone()));
            let handler = Arc::new(
                CommandHandler::new(
                    store,
                    tasks,
                    Arc::new(ProjectRepo::new(pool.clone())),
                    Arc::new(CommentRepo::new(pool.clone())),
                    Arc::new(ActivityRepo::new(pool.clone())),
                    EventBus::default(),
                )
                .with_plans(plans as Arc<dyn PlanRepository>)
                .with_runs(runs.clone() as Arc<dyn RunRepository>)
                .with_claims(Arc::new(AgentClaimRepo::new(pool))),
            );
            let plan_id = create_active_plan(&handler, ProjectId::new()).await;

            let barrier = handler.plan_run_lifecycle.lock().await;
            let terminal = tokio::spawn({
                let handler = handler.clone();
                async move {
                    let command = if delete {
                        Command::DeletePlan { id: plan_id }
                    } else {
                        Command::ArchivePlan { id: plan_id }
                    };
                    handler.handle(command, Actor::user()).await
                }
            });
            tokio::task::yield_now().await;
            let owner = AgentId::new();
            let start = tokio::spawn({
                let handler = handler.clone();
                async move {
                    handler
                        .handle_authenticated_with_warnings(
                            Command::StartRun {
                                plan_id,
                                agent_id: owner,
                                parent_run_id: None,
                            },
                            Actor::agent(owner.to_string()),
                            owner,
                            false,
                        )
                        .await
                }
            });
            tokio::task::yield_now().await;
            drop(barrier);

            terminal.await.unwrap().unwrap();
            let error = start.await.unwrap().unwrap_err();
            assert!(matches!(error.code(), "validation" | "not_found"));
            assert!(runs.list_active_for_plan(plan_id).await.unwrap().is_empty());
            assert!(handler
                .claims
                .as_ref()
                .unwrap()
                .list_active(None)
                .await
                .unwrap()
                .is_empty());
        }
    }

    #[tokio::test]
    async fn delete_empty_plan_emits_event_and_removes_projection() {
        let (handler, plans, ..) = build_plan_stack().await;
        let plan_id = create_active_plan(&handler, ProjectId::new()).await;

        let envs = handler
            .handle(Command::DeletePlan { id: plan_id }, Actor::user())
            .await
            .unwrap();

        assert_eq!(envs.len(), 1);
        assert!(matches!(
            &envs[0].payload,
            Event::PlanDeleted { plan_id: id, .. } if *id == plan_id
        ));
        assert!(plans.get(plan_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_non_empty_plan_conflicts() {
        let (handler, ..) = build_plan_stack().await;
        let plan_id = create_active_plan(&handler, ProjectId::new()).await;
        let task_envs = handler
            .handle(
                Command::CreateTask {
                    task: NewTask::new("Attached task"),
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let task_id = match &task_envs[0].payload {
            Event::TaskCreated { task } => task.id.unwrap(),
            _ => panic!("expected TaskCreated"),
        };
        handler
            .handle(
                Command::AddPlanTask {
                    plan_id,
                    task_id,
                    position: None,
                    depends_on: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();

        let err = handler
            .handle(Command::DeletePlan { id: plan_id }, Actor::user())
            .await
            .unwrap_err();

        assert_eq!(err.code(), "conflict");
        assert!(err
            .to_string()
            .contains("plan_not_empty: 1 task(s) attached"));
    }

    #[tokio::test]
    async fn delete_plan_with_active_run_aborts_it() {
        let (handler, ..) = build_plan_stack().await;
        let plan_id = create_active_plan(&handler, ProjectId::new()).await;
        handler
            .handle(
                Command::StartRun {
                    plan_id,
                    agent_id: AgentId::new(),
                    parent_run_id: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();

        let envs = handler
            .handle(Command::DeletePlan { id: plan_id }, Actor::user())
            .await
            .unwrap();

        assert_eq!(envs.len(), 3);
        assert!(matches!(&envs[0].payload, Event::PlanDeleted { .. }));
        assert!(
            matches!(&envs[1].payload, Event::RunAborted { reason, .. } if reason == "plan_deleted")
        );
        assert!(matches!(
            &envs[2].payload,
            Event::RunObsolescedByPlanEdit {
                kind: ObsolescenceKind::Archived,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn repeated_delete_plan_returns_not_found() {
        let (handler, ..) = build_plan_stack().await;
        let plan_id = create_active_plan(&handler, ProjectId::new()).await;
        handler
            .handle(Command::DeletePlan { id: plan_id }, Actor::user())
            .await
            .unwrap();

        let err = handler
            .handle(Command::DeletePlan { id: plan_id }, Actor::user())
            .await
            .unwrap_err();

        assert_eq!(err.code(), "not_found");
    }

    #[tokio::test]
    async fn update_agent_session_plan_rejects_over_100_steps() {
        use daruma_domain::AgentSessionPlanStep;
        use daruma_domain::SessionStepStatus;

        let (handler, _, _, _sessions, ..) = build_plan_stack().await;

        // Start a session
        let sess_envs = handler
            .handle(
                Command::StartAgentSession {
                    agent_id: AgentId::new(),
                    parent_agent_id: None,
                    metadata: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let session_id = match &sess_envs[0].payload {
            Event::AgentSessionStarted { session } => session.id,
            _ => panic!(),
        };

        // 101 steps → validation error
        let steps: Vec<AgentSessionPlanStep> = (0..=100)
            .map(|i| AgentSessionPlanStep {
                content: format!("step {i}"),
                status: SessionStepStatus::Pending,
            })
            .collect();
        assert_eq!(steps.len(), 101);

        let err = handler
            .handle(
                Command::UpdateAgentSessionPlan {
                    id: session_id,
                    steps,
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)));
    }

    #[tokio::test]
    async fn attach_session_artifact_emits_event() {
        let (handler, _, _, _sessions, ..) = build_plan_stack().await;

        let sess_envs = handler
            .handle(
                Command::StartAgentSession {
                    agent_id: AgentId::new(),
                    parent_agent_id: None,
                    metadata: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let session_id = match &sess_envs[0].payload {
            Event::AgentSessionStarted { session } => session.id,
            _ => panic!(),
        };

        let envs = handler
            .handle(
                Command::AttachSessionArtifact {
                    session_id,
                    kind: SessionArtifactKind::File,
                    reference: "target/report.txt".into(),
                    metadata: Some(serde_json::json!({"bytes": 42})),
                },
                Actor::user(),
            )
            .await
            .unwrap();

        assert_eq!(envs.len(), 1);
        assert!(matches!(
            &envs[0].payload,
            Event::SessionArtifactAttached { artifact }
                if artifact.session_id == session_id
                    && artifact.kind == SessionArtifactKind::File
                    && artifact.reference == "target/report.txt"
                    && artifact.metadata["bytes"] == serde_json::json!(42)
        ));
    }

    #[tokio::test]
    async fn acquire_and_release_claim_emit_events() {
        let (handler, ..) = build_plan_stack().await;
        let agent_id = AgentId::new();
        let task_id = match handler
            .handle(
                Command::CreateTask {
                    task: NewTask::new("claim target"),
                },
                Actor::user(),
            )
            .await
            .unwrap()[0]
            .payload
        {
            Event::TaskCreated { ref task } => task.id.unwrap(),
            ref other => panic!("expected task_created, got {other:?}"),
        };

        let claim = handler
            .try_acquire_claim(
                Actor::user(),
                agent_id,
                task_id,
                chrono::Duration::seconds(60),
                None,
            )
            .await
            .unwrap();
        let (claim_id, claim_event) = match claim {
            RecordedClaimOutcome::Acquired {
                claim_id, event, ..
            } => (claim_id, event),
            other => panic!("expected acquired claim, got {other:?}"),
        };
        assert!(matches!(
            claim_event.payload,
            Event::AgentClaimed {
                agent_id: a,
                task_id: t,
                claim_id: Some(generation),
                ..
            } if a == agent_id && t == task_id && generation == claim_id
        ));
        assert_eq!(
            handler
                .claims
                .as_ref()
                .unwrap()
                .list_active(None)
                .await
                .unwrap()[0]
                .claim_id,
            claim_id,
            "returned, audited, and stored generation must match"
        );

        assert!(handler
            .release_claim(Actor::user(), agent_id, task_id, ClaimId::new())
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            handler
                .claims
                .as_ref()
                .unwrap()
                .list_active(None)
                .await
                .unwrap()[0]
                .claim_id,
            claim_id,
            "a stale generation cannot release the live claim"
        );

        let release_event = handler
            .release_claim(Actor::user(), agent_id, task_id, claim_id)
            .await
            .unwrap()
            .expect("matching generation releases");
        assert!(matches!(
            release_event.payload,
            Event::AgentReleased {
                agent_id: a,
                task_id: t,
                claim_id: Some(generation),
            } if a == agent_id && t == task_id && generation == claim_id
        ));
    }

    #[tokio::test]
    async fn closing_task_releases_exact_claim_generation() {
        let (handler, ..) = build_plan_stack().await;
        let task_id = match handler
            .handle(
                Command::CreateTask {
                    task: NewTask::new("claim lifecycle target"),
                },
                Actor::user(),
            )
            .await
            .unwrap()[0]
            .payload
        {
            Event::TaskCreated { ref task } => task.id.unwrap(),
            ref other => panic!("expected task_created, got {other:?}"),
        };
        let agent_id = AgentId::new();
        let claim_id = match handler
            .try_acquire_claim(
                Actor::user(),
                agent_id,
                task_id,
                chrono::Duration::seconds(60),
                None,
            )
            .await
            .unwrap()
        {
            RecordedClaimOutcome::Acquired { claim_id, .. } => claim_id,
            other => panic!("expected acquired claim, got {other:?}"),
        };

        let events = handler
            .handle(
                Command::SetStatus {
                    id: task_id,
                    status: Status::Done,
                    force: false,
                    override_reason: None,
                    comment: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();

        assert!(events.iter().any(|event| matches!(
            event.payload,
            Event::AgentReleased {
                agent_id: a,
                task_id: t,
                claim_id: Some(generation),
            } if a == agent_id && t == task_id && generation == claim_id
        )));
        assert!(handler
            .claims
            .as_ref()
            .unwrap()
            .list_active(None)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn send_run_signal_stop_emits_run_stop_requested() {
        let (handler, ..) = build_plan_stack().await;
        let plan_id = create_active_plan(&handler, ProjectId::new()).await;

        let run_envs = handler
            .handle(
                Command::StartRun {
                    plan_id,
                    agent_id: AgentId::new(),
                    parent_run_id: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let run_id = match &run_envs[0].payload {
            Event::RunStarted { run } => run.id,
            _ => panic!(),
        };

        let sig_envs = handler
            .handle(
                Command::SendRunSignal {
                    run_id,
                    kind: SignalKind::Stop {
                        reason: Some("user request".into()),
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap();
        assert_eq!(sig_envs.len(), 1);
        assert!(matches!(
            &sig_envs[0].payload,
            Event::RunStopRequested { run_id: r, reason: Some(msg), .. }
            if *r == run_id && msg == "user request"
        ));
    }

    #[tokio::test]
    async fn set_plan_status_completed_blocked_by_unfinished_task() {
        let (handler, _, _, _, _, _tasks_repo) = build_plan_stack().await;
        let project_id = ProjectId::new();

        // Create a task (stays in default/non-terminal status)
        let task_envs = handler
            .handle(
                Command::CreateTask {
                    task: NewTask::new("Unfinished task"),
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let task_id = match &task_envs[0].payload {
            Event::TaskCreated { task } => task.id.unwrap(),
            _ => panic!("expected TaskCreated"),
        };

        let plan_id = create_active_plan(&handler, project_id).await;

        handler
            .handle(
                Command::AddPlanTask {
                    plan_id,
                    task_id,
                    position: Some(0),
                    depends_on: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();

        let err = handler
            .handle(
                Command::SetPlanStatus {
                    plan_id,
                    status: PS::Completed,
                    force: false,
                    override_reason: None,
                },
                Actor::user(),
            )
            .await
            .unwrap_err();

        assert!(
            matches!(err, daruma_shared::CoreError::Validation(_)),
            "expected Validation error, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn set_plan_status_completed_allowed_when_all_tasks_terminal() {
        let (handler, _, _, _, _, _tasks_repo) = build_plan_stack().await;
        let project_id = ProjectId::new();

        // Create two tasks and move them to terminal states
        let mut task_ids = Vec::new();
        for title in ["Task A", "Task B"] {
            let envs = handler
                .handle(
                    Command::CreateTask {
                        task: NewTask::new(title),
                    },
                    Actor::user(),
                )
                .await
                .unwrap();
            let id = match &envs[0].payload {
                Event::TaskCreated { task } => task.id.unwrap(),
                _ => panic!("expected TaskCreated"),
            };
            task_ids.push(id);
        }

        // Complete task A (Done), cancel task B (Cancelled)
        handler
            .handle(
                Command::CompleteTask {
                    id: task_ids[0],
                    note: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
        handler
            .handle(
                Command::SetStatus {
                    id: task_ids[1],
                    status: daruma_domain::Status::Cancelled,
                    force: false,
                    override_reason: None,
                    comment: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();

        let plan_id = create_active_plan(&handler, project_id).await;

        for (pos, &task_id) in task_ids.iter().enumerate() {
            handler
                .handle(
                    Command::AddPlanTask {
                        plan_id,
                        task_id,
                        position: Some(pos as u32),
                        depends_on: None,
                    },
                    Actor::user(),
                )
                .await
                .unwrap();
        }

        let envs = handler
            .handle(
                Command::SetPlanStatus {
                    plan_id,
                    status: PS::Completed,
                    force: false,
                    override_reason: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();

        assert_eq!(envs.len(), 1);
        assert!(matches!(
            &envs[0].payload,
            Event::PlanStatusChanged { plan_id: p, to: PS::Completed, .. } if *p == plan_id
        ));
    }

    // ── ADR-0007 plan-only intake (core) ─────────────────────────────────────

    fn plan_created_id(envs: &[EventEnvelope]) -> (daruma_shared::PlanId, daruma_shared::EventId) {
        let env = envs
            .iter()
            .find(|e| matches!(e.payload, Event::PlanCreated { .. }))
            .expect("a PlanCreated event");
        match &env.payload {
            Event::PlanCreated { plan } => (plan.id, env.id),
            _ => unreachable!(),
        }
    }

    fn created_task_ids(envs: &[EventEnvelope]) -> Vec<TaskId> {
        envs.iter()
            .filter_map(|e| match &e.payload {
                Event::TaskCreated { task } => task.id,
                _ => None,
            })
            .collect()
    }

    /// Q5: `MaterializePlan` atomically emits PlanCreated + N×TaskCreated +
    /// N×PlanTaskAdded, with each task's `source_event_id` bound to the real
    /// PlanCreated event id.
    #[tokio::test]
    async fn materialize_plan_atomic_with_provenance() {
        use daruma_domain::NewPlan;
        let (handler, plans, _runs, _sessions, _ext, tasks) = build_plan_stack().await;
        let project_id = ProjectId::new();

        let envs = handler
            .handle(
                Command::MaterializePlan {
                    plan: NewPlan::new("Roadmap", project_id, Actor::user()),
                    tasks: vec![NewTask::new("t1"), NewTask::new("t2"), NewTask::new("t3")],
                    plan_id: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();

        // 1 PlanCreated + 3×(TaskCreated + PlanTaskAdded).
        let (plan_id, plan_event_id) = plan_created_id(&envs);
        let task_ids = created_task_ids(&envs);
        assert_eq!(task_ids.len(), 3);
        assert_eq!(
            envs.iter()
                .filter(|e| matches!(e.payload, Event::PlanTaskAdded { .. }))
                .count(),
            3
        );

        // Every created task carries the PlanCreated event id as provenance.
        for e in &envs {
            if let Event::TaskCreated { task } = &e.payload {
                assert_eq!(task.source_event_id, Some(plan_event_id));
            }
        }

        // Projection: plan + ordered membership + task rows with provenance.
        assert!(plans.get(plan_id).await.unwrap().is_some());
        let members = plans.list_plan_tasks_ordered(plan_id).await.unwrap();
        assert_eq!(members.len(), 3);
        assert_eq!(members[0].position, 0);
        assert_eq!(members[2].position, 2);
        for tid in task_ids {
            let stored = tasks.get(tid).await.unwrap().unwrap();
            assert_eq!(stored.source_event_id, Some(plan_event_id));
            assert_eq!(stored.project_id, Some(project_id));
            // Не `Inbox`: плановая задача приезжает уже разобранной.
            assert_eq!(stored.status, Status::Todo);
        }

        // Не `Draft`: черновиковый план недренируем, а материализация — вход
        // для уже решённой работы.
        assert_eq!(
            plans.get(plan_id).await.unwrap().unwrap().status,
            PlanStatus::Active
        );
    }

    /// Seed an active plan with `titles` (issue source + branch) for the
    /// `plan_id` append tests; returns its id and the plan project.
    async fn seed_append_plan(
        handler: &CommandHandler,
        titles: &[&str],
        keyed: Option<&str>,
    ) -> (daruma_shared::PlanId, ProjectId) {
        use daruma_domain::NewPlan;
        let project_id = ProjectId::new();
        let mut plan = NewPlan::new("Issue 7", project_id, Actor::user());
        plan.source_ref = Some("https://gitlab.x/g/p/-/issues/7".into());
        plan.git_context = Some(daruma_domain::GitContext {
            branch: Some("7_fix_login".into()),
            ..Default::default()
        });
        let tasks = titles
            .iter()
            .map(|title| NewTask {
                external_key: keyed.map(str::to_string),
                ..NewTask::new(*title)
            })
            .collect();
        let envs = handler
            .handle(
                Command::MaterializePlan {
                    plan,
                    tasks,
                    plan_id: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
        (plan_created_id(&envs).0, project_id)
    }

    /// `plan_id` appends to an existing active plan: no new plan, the plan's
    /// project and title win, positions continue, git context is inherited
    /// from the plan's tasks, provenance points at the batch's first
    /// `PlanTaskAdded`; the same source adds no comment.
    #[tokio::test]
    async fn materialize_plan_appends_to_active_plan_by_plan_id() {
        use daruma_domain::NewPlan;
        let (handler, plans, _runs, _sessions, _ext, tasks) = build_plan_stack().await;
        let (plan_id, project_id) = seed_append_plan(&handler, &["t1", "t2"], None).await;

        let mut incoming = NewPlan::new("", ProjectId::new(), Actor::user());
        incoming.source_ref = Some("https://gitlab.x/g/p/-/issues/7".into());
        let envs = handler
            .handle(
                Command::MaterializePlan {
                    plan: incoming,
                    tasks: vec![NewTask::new("follow-up")],
                    plan_id: Some(plan_id),
                },
                Actor::user(),
            )
            .await
            .unwrap();

        assert!(!envs
            .iter()
            .any(|e| matches!(e.payload, Event::PlanCreated { .. })));
        assert!(!envs
            .iter()
            .any(|e| matches!(e.payload, Event::CommentAdded { .. })));
        let added = envs
            .iter()
            .find(|e| matches!(e.payload, Event::PlanTaskAdded { .. }))
            .expect("PlanTaskAdded");
        let [task_id] = created_task_ids(&envs)[..] else {
            panic!("one new task expected");
        };
        assert_eq!(plans.list_all(None).await.unwrap().len(), 1);
        let stored_plan = plans.get(plan_id).await.unwrap().unwrap();
        assert_eq!(stored_plan.title, "Issue 7");
        assert_eq!(stored_plan.status, PlanStatus::Active);
        let members = plans.list_plan_tasks_ordered(plan_id).await.unwrap();
        assert_eq!(members.len(), 3);
        assert_eq!(members[2].task_id, task_id);
        assert_eq!(members[2].position, 2);
        let stored = tasks.get(task_id).await.unwrap().unwrap();
        assert_eq!(stored.project_id, Some(project_id));
        assert_eq!(stored.status, Status::Todo);
        assert_eq!(stored.source_event_id, Some(added.id));
        assert_eq!(
            stored.git_context.and_then(|c| c.branch).as_deref(),
            Some("7_fix_login")
        );
    }

    /// Appending from another source keeps the plan's source and records the
    /// incoming ref, label and brief on every new task.
    #[tokio::test]
    async fn materialize_plan_append_notes_a_differing_source() {
        use daruma_domain::NewPlan;
        let (handler, plans, _runs, _sessions, _ext, _tasks) = build_plan_stack().await;
        let (plan_id, project_id) = seed_append_plan(&handler, &["t1"], None).await;

        let mut incoming = NewPlan::new("", project_id, Actor::user());
        incoming.source = Some(daruma_domain::SourceInput {
            source_ref: Some("https://gitlab.x/g/p/-/issues/8".into()),
            label: Some("Linked issue".into()),
            ..Default::default()
        });
        incoming.source_brief = Some("owner asked in chat".into());
        let envs = handler
            .handle(
                Command::MaterializePlan {
                    plan: incoming,
                    tasks: vec![NewTask::new("a"), NewTask::new("b")],
                    plan_id: Some(plan_id),
                },
                Actor::user(),
            )
            .await
            .unwrap();

        let new_tasks = created_task_ids(&envs);
        let notes: Vec<_> = envs
            .iter()
            .filter_map(|e| match &e.payload {
                Event::CommentAdded { comment } => Some(comment),
                _ => None,
            })
            .collect();
        assert_eq!(notes.len(), 2);
        for (note, task_id) in notes.iter().zip(&new_tasks) {
            assert_eq!(note.task_id, *task_id);
            assert!(note
                .body
                .contains("Source: https://gitlab.x/g/p/-/issues/8"));
            assert!(note.body.contains("Source label: Linked issue"));
            assert!(note.body.contains("Brief: owner asked in chat"));
        }
        assert_eq!(
            plans
                .get(plan_id)
                .await
                .unwrap()
                .unwrap()
                .source_ref
                .as_deref(),
            Some("https://gitlab.x/g/p/-/issues/7")
        );
    }

    /// A completed plan is reopened in the same batch; provenance points at
    /// that `PlanStatusChanged`.
    #[tokio::test]
    async fn materialize_plan_append_reopens_completed_plan() {
        use daruma_domain::NewPlan;
        let (handler, plans, _runs, _sessions, _ext, tasks) = build_plan_stack().await;
        let (plan_id, project_id) = seed_append_plan(&handler, &["t1"], None).await;
        plans.update_status(plan_id, PS::Completed).await.unwrap();

        let envs = handler
            .handle(
                Command::MaterializePlan {
                    plan: NewPlan::new("", project_id, Actor::user()),
                    tasks: vec![NewTask::new("late fix")],
                    plan_id: Some(plan_id),
                },
                Actor::user(),
            )
            .await
            .unwrap();

        let reopened = envs
            .iter()
            .find(|e| {
                matches!(
                    e.payload,
                    Event::PlanStatusChanged {
                        from: PS::Completed,
                        to: PS::Active,
                        ..
                    }
                )
            })
            .expect("completed → active in the same batch");
        assert_eq!(
            plans.get(plan_id).await.unwrap().unwrap().status,
            PS::Active
        );
        let [task_id] = created_task_ids(&envs)[..] else {
            panic!("one new task expected");
        };
        let stored = tasks.get(task_id).await.unwrap().unwrap();
        assert_eq!(stored.source_event_id, Some(reopened.id));
        assert_eq!(
            plans.list_plan_tasks_ordered(plan_id).await.unwrap().len(),
            2
        );
    }

    /// Abandoned and archived plans refuse appends and write nothing.
    #[tokio::test]
    async fn materialize_plan_append_refuses_abandoned_and_archived_plans() {
        use daruma_domain::NewPlan;
        let (handler, plans, _runs, _sessions, _ext, tasks) = build_plan_stack().await;
        let (plan_id, project_id) = seed_append_plan(&handler, &["t1"], None).await;
        let append = || Command::MaterializePlan {
            plan: NewPlan::new("", project_id, Actor::user()),
            tasks: vec![NewTask::new("too late")],
            plan_id: Some(plan_id),
        };

        plans.update_status(plan_id, PS::Abandoned).await.unwrap();
        let err = handler.handle(append(), Actor::user()).await.unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)), "{err:?}");
        assert!(err.to_string().contains("abandoned"), "{err}");

        plans.archive(plan_id, time::now()).await.unwrap();
        plans.update_status(plan_id, PS::Active).await.unwrap();
        let err = handler.handle(append(), Actor::user()).await.unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)), "{err:?}");
        assert!(err.to_string().contains("archived"), "{err}");

        assert_eq!(tasks.list_all().await.unwrap().len(), 1);
        assert_eq!(
            plans.list_plan_tasks_ordered(plan_id).await.unwrap().len(),
            1
        );

        let err = handler
            .handle(
                Command::MaterializePlan {
                    plan: NewPlan::new("", project_id, Actor::user()),
                    tasks: vec![NewTask::new("x")],
                    plan_id: Some(daruma_shared::PlanId::new()),
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::NotFound(_)), "{err:?}");
    }

    /// A repeated `external_key` in an append reuses the member task: the
    /// incoming context becomes a comment, membership is not duplicated, and
    /// a new task in the same batch takes the next position.
    #[tokio::test]
    async fn materialize_plan_append_reuses_external_key_member() {
        use daruma_domain::NewPlan;
        let (handler, plans, _runs, _sessions, _ext, tasks) = build_plan_stack().await;
        let (plan_id, project_id) =
            seed_append_plan(&handler, &["imported"], Some("gitlab:g/p#7")).await;
        let original = tasks.list_all().await.unwrap()[0].id;

        let envs = handler
            .handle(
                Command::MaterializePlan {
                    plan: NewPlan::new("", project_id, Actor::user()),
                    tasks: vec![
                        NewTask {
                            external_key: Some("gitlab:g/p#7".into()),
                            ..NewTask::new("imported again")
                        },
                        NewTask::new("new step"),
                    ],
                    plan_id: Some(plan_id),
                },
                Actor::user(),
            )
            .await
            .unwrap();

        let [new_task] = created_task_ids(&envs)[..] else {
            panic!("only the unkeyed task is new");
        };
        assert!(envs.iter().any(|e| matches!(
            &e.payload,
            Event::CommentAdded { comment } if comment.task_id == original
        )));
        let members = plans.list_plan_tasks_ordered(plan_id).await.unwrap();
        assert_eq!(
            members
                .iter()
                .map(|m| (m.task_id, m.position))
                .collect::<Vec<_>>(),
            vec![(original, 0), (new_task, 1)]
        );
        assert_eq!(tasks.list_all().await.unwrap().len(), 2);
    }

    /// A repeated task `external_key` reuses the existing task, records the
    /// incoming context as a comment, and attaches it to the new plan.
    #[tokio::test]
    async fn materialize_plan_with_existing_external_key_is_idempotent() {
        use daruma_domain::NewPlan;
        let (mut handler, plans, _runs, _sessions, _ext, tasks) = build_plan_stack().await;
        handler.plan_only_intake = true;
        let project_id = ProjectId::new();
        let make = |plan_title: &str, task_title: &str| Command::MaterializePlan {
            plan: NewPlan::new(plan_title, project_id, Actor::user()),
            tasks: vec![NewTask {
                external_key: Some("delivery-1".into()),
                description: Some(format!("payload for {task_title}")),
                ..NewTask::new(task_title)
            }],
            plan_id: None,
        };

        let first = handler
            .handle(make("First plan", "Original task"), Actor::user())
            .await
            .unwrap();
        let task_id = created_task_ids(&first)[0];

        let second = handler
            .handle(make("Redelivery", "Changed task"), Actor::user())
            .await
            .expect("re-delivery must not expose the unique-index error");
        assert!(
            second
                .iter()
                .all(|e| !matches!(e.payload, Event::TaskCreated { .. })),
            "re-delivery must not create a second task"
        );
        assert!(second.iter().any(|e| matches!(
            &e.payload,
            Event::CommentAdded { comment } if comment.task_id == task_id
        )));
        let (second_plan_id, _) = plan_created_id(&second);
        assert_eq!(
            plans.list_plan_tasks_ordered(second_plan_id).await.unwrap()[0].task_id,
            task_id
        );

        let all = tasks.list_all().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, task_id);
        assert_eq!(all[0].title, "Original task");
        assert_eq!(all[0].external_key.as_deref(), Some("delivery-1"));
    }

    /// Concurrent deliveries of the same key must converge on one task. The
    /// second command observes the first command's completed projection and
    /// records a re-delivery instead of emitting another `TaskCreated`.
    #[tokio::test]
    async fn concurrent_materialize_plan_with_same_external_key_is_idempotent() {
        use daruma_domain::NewPlan;
        let (handler, _plans, _runs, _sessions, _ext, tasks) = build_plan_stack().await;
        let handler = std::sync::Arc::new(handler);
        let project_id = ProjectId::new();
        let make = |plan_title: &str| Command::MaterializePlan {
            plan: NewPlan::new(plan_title, project_id, Actor::user()),
            tasks: vec![NewTask {
                external_key: Some("concurrent-delivery".into()),
                ..NewTask::new("Imported task")
            }],
            plan_id: None,
        };

        let (first, second) = tokio::join!(
            handler.handle(make("First plan"), Actor::user()),
            handler.handle(make("Second plan"), Actor::user()),
        );
        let first = first.expect("first delivery must succeed");
        let second = second.expect("concurrent re-delivery must succeed");
        let created = first
            .iter()
            .chain(second.iter())
            .filter(|event| matches!(event.payload, Event::TaskCreated { .. }))
            .count();
        let redelivered = first
            .iter()
            .chain(second.iter())
            .filter(|event| matches!(event.payload, Event::CommentAdded { .. }))
            .count();

        assert_eq!(created, 1, "exactly one delivery may create the task");
        assert_eq!(redelivered, 1, "the losing delivery must be recorded");
        assert_eq!(tasks.list_all().await.unwrap().len(), 1);
    }

    /// A workspace-unique key cannot silently attach a task owned by one
    /// project to a plan owned by another project.
    #[tokio::test]
    async fn materialize_plan_rejects_external_key_from_another_project() {
        use daruma_domain::NewPlan;
        let (handler, plans, _runs, _sessions, _ext, tasks) = build_plan_stack().await;
        let first_project = ProjectId::new();
        let second_project = ProjectId::new();
        let task = || NewTask {
            external_key: Some("workspace-delivery".into()),
            ..NewTask::new("Imported task")
        };

        handler
            .handle(
                Command::MaterializePlan {
                    plan: NewPlan::new("First plan", first_project, Actor::user()),
                    tasks: vec![task()],
                    plan_id: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();

        let err = handler
            .handle(
                Command::MaterializePlan {
                    plan: NewPlan::new("Foreign plan", second_project, Actor::user()),
                    tasks: vec![task()],
                    plan_id: None,
                },
                Actor::user(),
            )
            .await
            .expect_err("cross-project key reuse must fail closed");

        assert!(
            err.to_string().contains("external_key_project_mismatch"),
            "unexpected error: {err}"
        );
        assert_eq!(plans.list_all(None).await.unwrap().len(), 1);
        let stored = tasks.list_all().await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].project_id, Some(first_project));
    }

    /// A single materialisation batch cannot contain the same external key
    /// twice: one task cannot occupy two plan positions.
    #[tokio::test]
    async fn materialize_plan_rejects_duplicate_external_keys_in_one_batch() {
        use daruma_domain::NewPlan;
        let (handler, plans, _runs, _sessions, _ext, tasks) = build_plan_stack().await;
        let project_id = ProjectId::new();
        let keyed = |title: &str| NewTask {
            external_key: Some("duplicate-in-batch".into()),
            ..NewTask::new(title)
        };

        let err = handler
            .handle(
                Command::MaterializePlan {
                    plan: NewPlan::new("Invalid batch", project_id, Actor::user()),
                    tasks: vec![keyed("First"), keyed("Second")],
                    plan_id: None,
                },
                Actor::user(),
            )
            .await
            .expect_err("duplicate keys in one batch must fail before persistence");

        assert!(
            err.to_string()
                .contains("duplicate_external_key_in_materialize_plan"),
            "unexpected error: {err}"
        );
        assert!(plans.list_all(None).await.unwrap().is_empty());
        assert!(tasks.list_all().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn materialize_plan_rejects_empty_tasks() {
        use daruma_domain::NewPlan;
        let (handler, ..) = build_plan_stack().await;
        let err = handler
            .handle(
                Command::MaterializePlan {
                    plan: NewPlan::new("p", ProjectId::new(), Actor::user()),
                    tasks: vec![],
                    plan_id: None,
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("at least one task"), "{err}");
    }

    /// Q1: with plan-only intake on, `UpdateTask` rejects plan-owned fields but
    /// leaves execution-owned fields free.
    #[tokio::test]
    async fn update_task_gates_plan_owned_fields_when_plan_only() {
        use daruma_domain::{NewPlan, Priority, TaskPatch};
        let (mut handler, _plans, _runs, _sessions, _ext, tasks) = build_plan_stack().await;
        handler.plan_only_intake = true;
        let project_id = ProjectId::new();

        let envs = handler
            .handle(
                Command::MaterializePlan {
                    plan: NewPlan::new("p", project_id, Actor::user()),
                    tasks: vec![NewTask::new("t1")],
                    plan_id: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let task_id = created_task_ids(&envs)[0];

        // plan-owned: title is rejected.
        let err = handler
            .handle(
                Command::UpdateTask {
                    id: task_id,
                    patch: TaskPatch {
                        title: Some("renamed".into()),
                        ..Default::default()
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("plan_owned_immutable"), "{err}");
        // The error names the reachable command (`amend_plan_task`), not a
        // vague "amend the plan" prose advice.
        assert!(
            !err.to_string().contains("amend the plan"),
            "error advises a non-existent amend path: {err}"
        );

        // execution-owned: priority is allowed.
        handler
            .handle(
                Command::UpdateTask {
                    id: task_id,
                    patch: TaskPatch {
                        priority: Some(Priority::P0),
                        ..Default::default()
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap();
        assert_eq!(
            tasks.get(task_id).await.unwrap().unwrap().priority,
            Priority::P0
        );
    }

    /// Q1, second half: `AmendPlanTask` patches plan-owned fields of a plan
    /// member and records the amend at the plan level (`PlanTaskAmended`).
    #[tokio::test]
    async fn amend_plan_task_patches_member_and_records_amend() {
        use daruma_domain::{NewPlan, Priority, TaskPatch};
        let (mut handler, _plans, _runs, _sessions, _ext, tasks) = build_plan_stack().await;
        handler.plan_only_intake = true;
        let project_id = ProjectId::new();

        let envs = handler
            .handle(
                Command::MaterializePlan {
                    plan: NewPlan::new("p", project_id, Actor::user()),
                    tasks: vec![NewTask::new("t1")],
                    plan_id: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let (plan_id, _) = plan_created_id(&envs);
        let task_id = created_task_ids(&envs)[0];

        let envs = handler
            .handle(
                Command::AmendPlanTask {
                    plan_id,
                    task_id,
                    patch: TaskPatch {
                        title: Some("renamed".into()),
                        description: Some("amended why".into()),
                        ..Default::default()
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap();

        // Plan-level amend is recorded…
        assert!(
            envs.iter().any(|e| matches!(
                &e.payload,
                Event::PlanTaskAmended {
                    plan_id: p,
                    task_id: t,
                    ..
                } if *p == plan_id && *t == task_id
            )),
            "expected PlanTaskAmended for ({plan_id}, {task_id})"
        );
        // …alongside the task-level update that drives the projection.
        assert!(envs
            .iter()
            .any(|e| matches!(e.payload, Event::TaskUpdated { .. })));

        let stored = tasks.get(task_id).await.unwrap().unwrap();
        assert_eq!(stored.title, "renamed");
        assert_eq!(stored.description, "amended why");

        // Execution-owned fields do not ride the amend path.
        let err = handler
            .handle(
                Command::AmendPlanTask {
                    plan_id,
                    task_id,
                    patch: TaskPatch {
                        priority: Some(Priority::P0),
                        ..Default::default()
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("execution"),
            "expected execution-field rejection: {err}"
        );

        // A non-existent task is not_found (checked before membership).
        let err = handler
            .handle(
                Command::AmendPlanTask {
                    plan_id,
                    task_id: TaskId::new(),
                    patch: TaskPatch {
                        title: Some("ghost".into()),
                        ..Default::default()
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "not_found");
        assert!(err.to_string().contains("task"), "{err}");

        // A real task from another plan exists but is not a member here.
        let other_envs = handler
            .handle(
                Command::MaterializePlan {
                    plan: NewPlan::new("other", project_id, Actor::user()),
                    tasks: vec![NewTask::new("outsider")],
                    plan_id: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let outsider = created_task_ids(&other_envs)[0];
        let err = handler
            .handle(
                Command::AmendPlanTask {
                    plan_id,
                    task_id: outsider,
                    patch: TaskPatch {
                        title: Some("smuggled".into()),
                        ..Default::default()
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("task_not_in_plan"), "{err}");

        // An empty patch carries nothing to amend.
        let err = handler
            .handle(
                Command::AmendPlanTask {
                    plan_id,
                    task_id,
                    patch: TaskPatch::default(),
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("must not be empty"),
            "expected empty-patch rejection: {err}"
        );

        // A mixed patch (title + priority) smuggles an execution field and
        // must be rejected outright, not silently split.
        let err = handler
            .handle(
                Command::AmendPlanTask {
                    plan_id,
                    task_id,
                    patch: TaskPatch {
                        title: Some("renamed again".into()),
                        priority: Some(Priority::P0),
                        ..Default::default()
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("execution"),
            "expected execution-field rejection for mixed patch: {err}"
        );

        // A non-existent plan is not_found, not a membership error.
        let ghost_plan = daruma_shared::PlanId::new();
        let err = handler
            .handle(
                Command::AmendPlanTask {
                    plan_id: ghost_plan,
                    task_id,
                    patch: TaskPatch {
                        title: Some("renamed".into()),
                        ..Default::default()
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "not_found");
        assert!(err.to_string().contains("plan"), "{err}");

        // Clearing the project (`project_id: Some(None)`) is a plan-owned
        // change that applies and detaches the task from its project.
        let envs = handler
            .handle(
                Command::AmendPlanTask {
                    plan_id,
                    task_id,
                    patch: TaskPatch {
                        project_id: Some(None),
                        ..Default::default()
                    },
                },
                Actor::user(),
            )
            .await
            .unwrap();
        assert!(
            envs.iter()
                .any(|e| matches!(e.payload, Event::TaskUpdated { .. })),
            "expected TaskUpdated for project_id clear"
        );
        let stored = tasks.get(task_id).await.unwrap().unwrap();
        assert!(
            stored.project_id.is_none(),
            "project_id must be cleared, got {:?}",
            stored.project_id
        );
    }

    /// Q4: the CreateTask bridge only fires under plan-only intake; the default
    /// (off) keeps legacy direct creation working.
    #[tokio::test]
    async fn create_task_bridged_only_under_plan_only_intake() {
        let (mut handler, ..) = build_plan_stack().await;

        // default (off): legacy create still works.
        let ok = handler
            .handle(
                Command::CreateTask {
                    task: NewTask::new("legacy ok"),
                },
                Actor::user(),
            )
            .await
            .unwrap();
        assert!(ok
            .iter()
            .any(|e| matches!(e.payload, Event::TaskCreated { .. })));

        // on: bridged to a structured error.
        handler.plan_only_intake = true;
        let err = handler
            .handle(
                Command::CreateTask {
                    task: NewTask::new("nope"),
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("plan_only_intake"), "{err}");
    }

    /// Q3: under plan-only intake a split is a plan amend — children join the
    /// parent's plan and a `PlanModifiedByHuman` is recorded.
    #[tokio::test]
    async fn split_task_amends_plan_when_plan_only() {
        use daruma_domain::NewPlan;
        let (mut handler, plans, _runs, _sessions, _ext, _tasks) = build_plan_stack().await;
        handler.plan_only_intake = true;

        let envs = handler
            .handle(
                Command::MaterializePlan {
                    plan: NewPlan::new("p", ProjectId::new(), Actor::user()),
                    tasks: vec![NewTask::new("parent")],
                    plan_id: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let (plan_id, _) = plan_created_id(&envs);
        let parent = created_task_ids(&envs)[0];

        let split = handler
            .handle(
                Command::SplitTask {
                    parent,
                    subtasks: vec![NewTask::new("c1"), NewTask::new("c2")],
                },
                Actor::user(),
            )
            .await
            .unwrap();
        assert!(
            split
                .iter()
                .any(|e| matches!(e.payload, Event::PlanModifiedByHuman { .. })),
            "split must record a plan amend"
        );
        assert_eq!(
            split
                .iter()
                .filter(|e| matches!(e.payload, Event::PlanTaskAdded { .. }))
                .count(),
            2,
            "both children attach to the parent's plan"
        );
        // parent + 2 children now in the plan.
        assert_eq!(
            plans.list_plan_tasks_ordered(plan_id).await.unwrap().len(),
            3
        );
    }

    /// Q3: a split of a plan-less parent is rejected under plan-only intake.
    #[tokio::test]
    async fn split_task_rejects_planless_parent_when_plan_only() {
        let (mut handler, ..) = build_plan_stack().await;
        // create a plan-less parent while the flag is off.
        let created = handler
            .handle(
                Command::CreateTask {
                    task: NewTask::new("orphan"),
                },
                Actor::user(),
            )
            .await
            .unwrap();
        let parent = created_task_ids(&created)[0];

        handler.plan_only_intake = true;
        let err = handler
            .handle(
                Command::SplitTask {
                    parent,
                    subtasks: vec![NewTask::new("c1"), NewTask::new("c2")],
                },
                Actor::user(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("split_requires_plan"), "{err}");
    }
}
