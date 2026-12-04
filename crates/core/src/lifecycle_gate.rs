//! Lifecycle gate — pluggable pre-persist checks for lifecycle transitions.
//!
//! Contract (docs/LIFECYCLE_RULES_SPEC.md §1.1/§1.5): on selected lifecycle
//! points a gate can return `allowed | warning | blocked`. Warnings ride the
//! existing [`MutationResponse::warnings`] channel; `blocked` aborts the
//! command BEFORE persist with `CoreError::Conflict("rule_blocked: …")`.
//!
//! Trigger points are derived from the events a command *would* persist
//! (built but not yet appended), so every path to a transition is covered by
//! a single call site in [`CommandHandler::handle_with_warnings`] — e.g.
//! `SetStatus(done)`, `CompleteTask` and `plan_drain_next` all emit
//! `TaskStatusChanged` and therefore all hit `task.before_complete` /
//! `task.before_start` without per-arm wiring.
//!
//! No gate wired (the default) is zero-cost: the handler skips derivation
//! entirely. The rule engine implements [`LifecycleGate`]; tests use stubs.
//!
//! [`MutationResponse::warnings`]: daruma_api_dto::MutationResponse

use async_trait::async_trait;
use daruma_api_dto::MutationWarning;
use daruma_domain::{Actor, PlanStatus, Status};
use daruma_events::{Event, EventEnvelope};
use daruma_shared::{DocumentId, HandoffId, PlanId, ProjectId, Result, RunId, TaskId};
use serde::{Deserialize, Serialize};

use crate::Command;

/// Lifecycle trigger taxonomy, v1-active subset (spec §1.1) plus two
/// triggers not yet reflected in the spec table: `document.created`
/// (Document domain, PR1) and `task.handoff` (P5 Handoff contracts — fires
/// on `Event::HandoffAccepted`, i.e. "handoff about to change the task's
/// active owner"). Reserved events (`plan.before_start`, `run.created`,
/// `decision.created`, `artifact.*`) are intentionally absent until the
/// core grows their command paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TriggerEvent {
    #[serde(rename = "project.created")]
    ProjectCreated,
    #[serde(rename = "plan.created")]
    PlanCreated,
    #[serde(rename = "plan.before_approve")]
    PlanBeforeApprove,
    #[serde(rename = "task.created")]
    TaskCreated,
    #[serde(rename = "task.before_start")]
    TaskBeforeStart,
    #[serde(rename = "task.before_complete")]
    TaskBeforeComplete,
    #[serde(rename = "run.before_execute")]
    RunBeforeExecute,
    #[serde(rename = "run.before_complete")]
    RunBeforeComplete,
    #[serde(rename = "document.created")]
    DocumentCreated,
    #[serde(rename = "task.handoff")]
    TaskHandoff,
}

impl TriggerEvent {
    pub fn as_str(&self) -> &'static str {
        match self {
            TriggerEvent::ProjectCreated => "project.created",
            TriggerEvent::PlanCreated => "plan.created",
            TriggerEvent::PlanBeforeApprove => "plan.before_approve",
            TriggerEvent::TaskCreated => "task.created",
            TriggerEvent::TaskBeforeStart => "task.before_start",
            TriggerEvent::TaskBeforeComplete => "task.before_complete",
            TriggerEvent::RunBeforeExecute => "run.before_execute",
            TriggerEvent::RunBeforeComplete => "run.before_complete",
            TriggerEvent::DocumentCreated => "document.created",
            TriggerEvent::TaskHandoff => "task.handoff",
        }
    }
}

/// One derived check point: the trigger plus entity refs and (for status
/// transitions) the from/to pair, taken from the *not yet persisted* events
/// built for the current command.
#[derive(Debug, Clone, Serialize)]
pub struct GateCheck {
    pub trigger: TriggerEvent,
    pub project_id: Option<ProjectId>,
    pub task_id: Option<TaskId>,
    pub plan_id: Option<PlanId>,
    pub run_id: Option<RunId>,
    pub document_id: Option<DocumentId>,
    pub handoff_id: Option<HandoffId>,
    pub status_from: Option<Status>,
    pub status_to: Option<Status>,
    pub plan_status_from: Option<PlanStatus>,
    pub plan_status_to: Option<PlanStatus>,
    /// Task title for `Condition.title_prefix`. Set from `TaskCreated`; for
    /// transitions the rule engine resolves it (with `project_id`) from the
    /// persisted task, since the status event carries only the id.
    pub task_title: Option<String>,
    /// Plan memberships the same not-yet-persisted batch adds for `task_id`
    /// (`PlanTaskAdded`). Persisted memberships are resolved by the gate; these
    /// exist only in the batch, e.g. `MaterializePlan`'s new tasks.
    #[serde(skip)]
    pub pending_plan_ids: Vec<PlanId>,
    /// Plans the same batch creates, as `(plan id, parent plan id)`, so the
    /// gate can walk a staged plan's ancestry before its row exists.
    #[serde(skip)]
    pub pending_plans: Vec<(PlanId, Option<PlanId>)>,
    /// Evidence derived for this task in the same uncommitted command batch.
    #[serde(skip)]
    pub pending_evidence: Option<daruma_domain::Evidence>,
    /// Final status the same batch gives each task it transitions, so a
    /// state-based requirement (`wip_limit`) counts the batch, not only the
    /// projection: `BulkSetStatus` starting two tasks must see both.
    #[serde(skip)]
    pub pending_statuses: Vec<(TaskId, Status)>,
}

impl GateCheck {
    fn new(trigger: TriggerEvent) -> Self {
        Self {
            trigger,
            project_id: None,
            task_id: None,
            plan_id: None,
            run_id: None,
            document_id: None,
            handoff_id: None,
            status_from: None,
            status_to: None,
            plan_status_from: None,
            plan_status_to: None,
            task_title: None,
            pending_plan_ids: Vec::new(),
            pending_plans: Vec::new(),
            pending_statuses: Vec::new(),
            pending_evidence: None,
        }
    }
}

/// Command-level override signal (spec §1.5). `force` alone only soft-acks
/// `can_start` blockers; passing a *blocked rule* additionally requires a
/// non-empty `override_reason` and per-rule `override_allowed` — both enforced
/// by the gate implementation. A granted override comes back as
/// [`GateDecision::Overridden`], and the core records every bypassed rule as
/// `RuleFired { decision: overridden, override_reason }`.
///
/// Both fields come straight off task or plan status commands.
/// `override_reason` is an escape hatch, not the normal way past a rule: the
/// normal way is to satisfy the requirement with evidence.
#[derive(Debug, Clone, Default, Serialize)]
pub struct GateOverride {
    pub force: bool,
    pub override_reason: Option<String>,
}

/// Extract the override signal from a command (spec §1.5).
pub fn gate_override_of(cmd: &Command) -> GateOverride {
    match cmd {
        Command::SetStatus {
            force,
            override_reason,
            ..
        }
        | Command::SetPlanStatus {
            force,
            override_reason,
            ..
        } => GateOverride {
            force: *force,
            override_reason: override_reason.clone(),
        },
        _ => GateOverride::default(),
    }
}

/// Decision returned by a gate for a single [`GateCheck`].
#[derive(Debug, Clone)]
pub enum GateDecision {
    Allowed,
    /// Mutation proceeds; warnings ride `MutationResponse.warnings`.
    Warning(Vec<MutationWarning>),
    /// Mutation proceeds past `required` rules on an explicit override (spec
    /// §1.5). `overridden` are the bypassed blocks, `warnings` the plain
    /// recommendations; both ride `MutationResponse.warnings` (recommendations
    /// first). `reason` is the trimmed, non-empty `override_reason` the core
    /// persists on each bypassed rule's audit event.
    Overridden {
        overridden: Vec<MutationWarning>,
        warnings: Vec<MutationWarning>,
        reason: String,
    },
    /// Mutation is rejected before persist. `message` is shown to the
    /// executor ("what to do to pass"); `details` may carry the structured
    /// outcome list (all blocked rules) for richer clients.
    Blocked {
        message: String,
        details: serde_json::Value,
    },
}

/// One advisory rule opportunity, including checks that did not warn.
/// Returned as data; only command dispatch persists observations.
#[derive(Debug, Clone, Serialize)]
pub struct RuleObservation {
    pub rule_id: daruma_shared::RuleId,
    pub rule_key: String,
    pub rule_revision: daruma_shared::Timestamp,
    pub triggered: bool,
}

/// Pre-persist lifecycle gate. Implementations must be read-only and
/// deterministic (spec §0 anti-goal checklist, §3 invariant 8): no nested
/// commands, no mutations — the only outputs are the decision and the
/// audit events the *core* (not the gate) emits.
#[async_trait]
pub trait LifecycleGate: Send + Sync {
    async fn check(
        &self,
        actor: &Actor,
        check: &GateCheck,
        gate_override: &GateOverride,
    ) -> Result<GateDecision>;

    async fn check_observed(
        &self,
        actor: &Actor,
        check: &GateCheck,
        gate_override: &GateOverride,
    ) -> Result<(GateDecision, Vec<RuleObservation>)> {
        Ok((self.check(actor, check, gate_override).await?, vec![]))
    }
}

/// Outcome of [`crate::CommandHandler::handle_with_warnings`].
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct DispatchOutcome {
    pub events: Vec<EventEnvelope>,
    pub warnings: Vec<MutationWarning>,
}

/// Derive gate checks from built (not yet persisted) events. Pure function:
/// the mapping is the single source of truth for trigger coverage — any
/// command emitting these events is gated, including bulk and drain paths.
pub fn derive_gate_checks(events: &[Event]) -> Vec<GateCheck> {
    // Plan context staged by the same batch: projections do not hold it yet,
    // so the gate could not discover it (e.g. `MaterializePlan` stages
    // PlanCreated + TaskCreated + PlanTaskAdded together).
    let mut staged_plans: Vec<(PlanId, Option<PlanId>)> = Vec::new();
    let mut staged_memberships: Vec<(TaskId, PlanId)> = Vec::new();
    let mut staged_statuses: Vec<(TaskId, Status)> = Vec::new();
    let mut evidence_by_task = std::collections::HashMap::new();
    for event in events {
        match event {
            Event::EvidenceRecorded { evidence } => {
                if let daruma_domain::RuleScope::Task { id } = evidence.scope {
                    evidence_by_task.insert(id, evidence);
                }
            }
            Event::PlanCreated { plan } => staged_plans.push((plan.id, plan.parent_plan_id)),
            Event::PlanTaskAdded {
                plan_id, task_id, ..
            } => staged_memberships.push((*task_id, *plan_id)),
            Event::TaskStatusChanged { task_id, to, .. } => {
                // Last transition wins: it is the status the batch persists.
                staged_statuses.retain(|(task, _)| task != task_id);
                staged_statuses.push((*task_id, *to));
            }
            _ => {}
        }
    }
    let mut checks = derive_checks(events);
    for check in &mut checks {
        if let Some(task_id) = check.task_id {
            check.pending_evidence = evidence_by_task.get(&task_id).copied().cloned();
            check.pending_plan_ids = staged_memberships
                .iter()
                .filter(|(task, _)| *task == task_id)
                .map(|(_, plan)| *plan)
                .collect();
        }
        check.pending_plans = staged_plans.clone();
        check.pending_statuses = staged_statuses.clone();
    }
    checks
}

fn derive_checks(events: &[Event]) -> Vec<GateCheck> {
    let mut checks = Vec::new();
    for event in events {
        match event {
            Event::ProjectCreated { project } => {
                let mut check = GateCheck::new(TriggerEvent::ProjectCreated);
                check.project_id = Some(project.id);
                checks.push(check);
            }
            Event::PlanCreated { plan } => {
                let mut check = GateCheck::new(TriggerEvent::PlanCreated);
                check.plan_id = Some(plan.id);
                check.project_id = Some(plan.project_id);
                checks.push(check);
            }
            Event::PlanStatusChanged {
                plan_id, from, to, ..
            } if *from == PlanStatus::Draft && *to == PlanStatus::Active => {
                let mut check = GateCheck::new(TriggerEvent::PlanBeforeApprove);
                check.plan_id = Some(*plan_id);
                check.plan_status_from = Some(*from);
                check.plan_status_to = Some(*to);
                checks.push(check);
            }
            Event::TaskCreated { task } => {
                let mut check = GateCheck::new(TriggerEvent::TaskCreated);
                check.task_id = task.id;
                check.project_id = task.project_id;
                check.task_title = Some(task.title.clone());
                checks.push(check);
            }
            Event::TaskStatusChanged { task_id, from, to }
                if *to == Status::InProgress || *to == Status::Done =>
            {
                let trigger = if *to == Status::InProgress {
                    TriggerEvent::TaskBeforeStart
                } else {
                    TriggerEvent::TaskBeforeComplete
                };
                let mut check = GateCheck::new(trigger);
                check.task_id = Some(*task_id);
                check.status_from = Some(*from);
                check.status_to = Some(*to);
                checks.push(check);
            }
            Event::RunStarted { run } => {
                let mut check = GateCheck::new(TriggerEvent::RunBeforeExecute);
                check.run_id = Some(run.id);
                check.plan_id = Some(run.plan_id);
                checks.push(check);
            }
            Event::RunCompleted { run_id, .. } => {
                let mut check = GateCheck::new(TriggerEvent::RunBeforeComplete);
                check.run_id = Some(*run_id);
                checks.push(check);
            }
            Event::DocumentCreated { document } => {
                let mut check = GateCheck::new(TriggerEvent::DocumentCreated);
                check.document_id = Some(document.id);
                check.project_id = Some(document.project_id);
                checks.push(check);
            }
            // `task.handoff`: gated on acceptance, not on the initial request
            // (`HandoffRequested` is not a trigger point — a rule here checks
            // "ok to change owner", which only matters once the transfer is
            // actually happening). `Event::HandoffAccepted` carries only
            // `handoff_id`, not the contract's work units, so `task_id` /
            // `project_id` cannot be derived here without a repository call —
            // out of reach for this pure function (see module doc). A gate
            // that needs project/task scoping for this trigger must resolve
            // it itself from `handoff_id`.
            Event::HandoffAccepted { handoff_id, .. } => {
                let mut check = GateCheck::new(TriggerEvent::TaskHandoff);
                check.handoff_id = Some(*handoff_id);
                checks.push(check);
            }
            _ => {}
        }
    }
    checks
}
