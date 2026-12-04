//! Rule-engine gate — the deterministic [`LifecycleGate`] implementation
//! backed by stored lifecycle rules (docs/LIFECYCLE_RULES_SPEC.md).
//!
//! Flow for one [`GateCheck`]: map the trigger, assemble the scope chain from
//! the entity refs the check carries, ask the repo for effective enabled rules
//! (`mode != off`), match each rule's condition against the check, then turn
//! matched rules into a decision:
//!
//! - `required`    → [`GateDecision::Blocked`]
//! - `recommendation` → [`GateDecision::Warning`]
//! - `required` + granted override → [`GateDecision::Overridden`]
//!
//! Determinism (spec invariant 8): no clock, no network — the only inputs are
//! the check, the stored rules, and recorded evidence. Evidence-based
//! *satisfaction* (spec §1.3) is wired through an [`EvidenceRepo`]: for
//! each `required` rule whose condition matches, the gate maps the rule's
//! [`Requirement`] to the evidence kind that satisfies it and asks the registry
//! whether live (non-superseded) evidence exists anywhere in the scope chain. A
//! satisfied requirement drops the rule (the transition is allowed); an
//! unsatisfied one blocks. With no evidence repo wired the gate degrades to the
//! honest v1 behaviour (every requirement unsatisfied → `required` blocks).
//! Override (`force` + `override_reason`) is honoured per spec §1.5 for rules
//! with `override_allowed=true`. `wip_limit` (ADR-0015) is the one requirement
//! read from task state rather than evidence: the in-progress tasks of the
//! rule's scope, adjusted for the current batch.
//!
//! Zero-cost when no rules exist: a check whose scope chains have no matching
//! rows resolves to `Allowed` after one indexed query per chain element, plus
//! the indexed lookups that build the chains — task row and plan memberships
//! for task transitions (they carry only the task id), run row for run
//! completion, one plan row per ancestor (the handler only calls the gate at
//! all when one is wired). Evidence is only queried for rules that
//! both match and would otherwise block, so an unconstrained workspace pays
//! nothing extra.

use std::sync::Arc;

use async_trait::async_trait;
use daruma_api_dto::MutationWarning;
use daruma_domain::{
    Actor, Condition, EvidenceKind, EvidenceReach, Requirement, Rule, RuleMode, RuleScope,
    RuleTrigger, Status,
};
use daruma_shared::{CoreError, PlanId, Result, TaskId};
use serde_json::json;

use crate::lifecycle_gate::{
    GateCheck, GateDecision, GateOverride, LifecycleGate, RuleObservation, TriggerEvent,
};
use daruma_storage::{evidence_repo::EvidenceCheck, EvidenceRepo, RuleRepo};

/// Rule engine over a [`RuleRepo`] and, optionally, an [`EvidenceRepo`]
/// for requirement satisfaction.
pub struct RuleEngineGate {
    rules: Arc<RuleRepo>,
    evidence: Option<Arc<EvidenceRepo>>,
}

impl RuleEngineGate {
    /// Construct without evidence: every requirement is treated as unsatisfied
    /// (honest v1 behaviour). Prefer [`RuleEngineGate::with_evidence`].
    pub fn new(rules: Arc<RuleRepo>) -> Self {
        Self {
            rules,
            evidence: None,
        }
    }

    /// Construct with an evidence registry so satisfied `required` requirements
    /// unblock the transition (spec §1.3).
    pub fn with_evidence(rules: Arc<RuleRepo>, evidence: Arc<EvidenceRepo>) -> Self {
        Self {
            rules,
            evidence: Some(evidence),
        }
    }

    /// Is `rule`'s requirement satisfied by recorded evidence in `chain`? With
    /// no evidence repo wired, nothing is ever satisfied.
    async fn requirement_satisfied(
        &self,
        rule: &Rule,
        chain: &[RuleScope],
        pending: Option<&daruma_domain::Evidence>,
    ) -> Result<EvidenceCheck> {
        let Some(evidence) = &self.evidence else {
            return Ok(EvidenceCheck::default());
        };
        if let Requirement::IndependentTestVerification {
            executor_id,
            source_revision,
        } = &rule.requirement
        {
            let valid_revision = matches!(source_revision.len(), 40 | 64)
                && source_revision.bytes().all(|byte| byte.is_ascii_hexdigit());
            let satisfied =
                if let Some(RuleScope::Task { id }) = chain.last().filter(|_| valid_revision) {
                    evidence
                        .has_independent_test_verification(*id, *executor_id, source_revision)
                        .await?
                } else {
                    false
                };
            return Ok(EvidenceCheck {
                satisfied,
                reason: (!satisfied).then(|| "requires a live passing test attestation for this task and pinned revision from an authenticated actor other than executor_id".into()),
            });
        }
        if let Requirement::DocumentLinked = rule.requirement {
            let satisfied = match chain.last() {
                Some(RuleScope::Task { id }) => evidence.task_has_live_document(*id).await?,
                _ => false,
            };
            return Ok(EvidenceCheck {
                satisfied,
                reason: (!satisfied).then(|| {
                    "requires at least one non-archived document linked to this task".into()
                }),
            });
        }
        let (kind, target, required_fields, min_version) = requirement_evidence(&rule.requirement);
        let mut missing_field = None;
        if let Some(RuleScope::Task { id }) = chain.last() {
            if kind == EvidenceKind::AcceptanceCriteriaDefined
                && evidence.task_has_work_unit_criteria(*id).await?
            {
                return Ok(EvidenceCheck {
                    satisfied: true,
                    reason: None,
                });
            }
            if let Some(record) = pending.filter(|r| {
                r.kind == kind
                    && matches!(
                        kind,
                        EvidenceKind::AcceptanceCriteriaDefined | EvidenceKind::CompletionNote
                    )
            }) {
                missing_field = required_fields.unwrap_or_default().iter().find(|field| {
                    let payload_has_content = || {
                        record
                            .payload
                            .get(field.as_str())
                            .is_some_and(daruma_storage::evidence_repo::has_content)
                    };
                    match field.as_str() {
                        "actor" => {
                            record.actor.id.is_none()
                                && record
                                    .actor
                                    .name
                                    .as_deref()
                                    .unwrap_or_default()
                                    .trim()
                                    .is_empty()
                        }
                        "reason" => record.reason.trim().is_empty() && !payload_has_content(),
                        "doc_version" => {
                            record.doc_version.as_deref().unwrap_or_default().is_empty()
                        }
                        "target" => record.target.is_none(),
                        _ => !payload_has_content(),
                    }
                });
                if missing_field.is_none() {
                    return Ok(EvidenceCheck {
                        satisfied: true,
                        reason: None,
                    });
                }
            }
        }
        let mut check = evidence
            .has_live_evidence(chain, kind, target.as_deref(), required_fields, min_version)
            .await?;
        if !check.satisfied && check.reason.is_none() {
            check.reason = missing_field
                .map(|field| format!("evidence payload field `{field}` is missing or empty"));
        }
        Ok(check)
    }

    /// `wip_limit` read model (ADR-0015): the tasks holding a WIP slot of the
    /// rule's own `scope` once this batch lands — persisted `in_progress`
    /// tasks the batch does not move elsewhere, plus other tasks the batch
    /// starts inside the scope. The task being started never counts against
    /// itself. Pure reads, no clock (spec invariant 8).
    async fn wip_occupied(&self, scope: &RuleScope, check: &GateCheck) -> Result<Vec<TaskId>> {
        let leaves_batch = |id: &TaskId| {
            check
                .pending_statuses
                .iter()
                .any(|(task, status)| task == id && *status != Status::InProgress)
        };
        let mut occupied: Vec<TaskId> = self
            .rules
            .in_progress_task_ids(scope)
            .await?
            .into_iter()
            .filter(|id| Some(*id) != check.task_id && !leaves_batch(id))
            .collect();
        for (task, status) in &check.pending_statuses {
            if *status != Status::InProgress
                || Some(*task) == check.task_id
                || occupied.contains(task)
            {
                continue;
            }
            let in_scope = match scope {
                RuleScope::Tenant => true,
                RuleScope::Project { id } => matches!(
                    self.rules.task_context(*task).await?,
                    Some((Some(project), _)) if project == *id
                ),
                RuleScope::Plan { id } => self.rules.task_plan_ids(*task).await?.contains(id),
                RuleScope::Task { .. } => false,
            };
            if in_scope {
                occupied.push(*task);
            }
        }
        Ok(occupied)
    }

    /// Build the scope chains (outermost → innermost) for a check: tenant,
    /// project, the plan ancestry root → leaf, task. A check names its plan
    /// directly (plan/run-start triggers) or inherits it: a task through every
    /// plan it is a member of — persisted or staged in the same batch — and a
    /// run through its persisted plan (spec §2: runs have no own scope). One
    /// chain per plan, so each membership resolves inheritance/weakening and
    /// evidence on its own branch and siblings never satisfy each other; with
    /// no plan the chain is just tenant/project/task.
    async fn scope_chains(&self, check: &GateCheck) -> Result<Vec<Vec<RuleScope>>> {
        let mut plans: Vec<PlanId> = Vec::new();
        if let Some(plan_id) = check.plan_id {
            plans.push(plan_id);
        } else if let Some(task_id) = check.task_id {
            plans.extend(check.pending_plan_ids.iter().copied());
            plans.extend(self.rules.task_plan_ids(task_id).await?);
        } else if let Some(run_id) = check.run_id {
            plans.extend(self.rules.run_plan_id(run_id).await?);
        }
        plans.sort();
        plans.dedup();

        if plans.is_empty() {
            return Ok(vec![Self::scope_chain(check, &[])]);
        }
        let mut chains = Vec::with_capacity(plans.len());
        for plan_id in plans {
            let ancestry = self.plan_ancestry(plan_id, &check.pending_plans).await?;
            chains.push(Self::scope_chain(check, &ancestry));
        }
        Ok(chains)
    }

    /// `plan_id` and its ancestors, root first. A plan staged by the current
    /// batch takes its parent from the batch; otherwise from the projection. A
    /// parent with no row (legacy ghost) ends the walk — it stays in the chain
    /// as a scope, only its own ancestry is unknown. A cycle fails closed.
    async fn plan_ancestry(
        &self,
        plan_id: PlanId,
        staged: &[(PlanId, Option<PlanId>)],
    ) -> Result<Vec<PlanId>> {
        let mut path = vec![plan_id];
        let mut current = plan_id;
        loop {
            let parent = match staged.iter().find(|(id, _)| *id == current) {
                Some((_, parent)) => *parent,
                None => self.rules.plan_parent_id(current).await?.flatten(),
            };
            let Some(parent) = parent else { break };
            if path.contains(&parent) {
                return Err(CoreError::conflict(format!(
                    "cyclic plan scope ancestry at plan {parent}"
                )));
            }
            path.push(parent);
            current = parent;
        }
        path.reverse();
        Ok(path)
    }

    fn scope_chain(check: &GateCheck, plans: &[PlanId]) -> Vec<RuleScope> {
        let mut chain = vec![RuleScope::Tenant];
        if let Some(project_id) = check.project_id {
            chain.push(RuleScope::Project { id: project_id });
        }
        chain.extend(plans.iter().map(|id| RuleScope::Plan { id: *id }));
        if let Some(task_id) = check.task_id {
            chain.push(RuleScope::Task { id: task_id });
        }
        chain
    }
}

#[async_trait]
impl LifecycleGate for RuleEngineGate {
    async fn check(
        &self,
        _actor: &Actor,
        check: &GateCheck,
        gate_override: &GateOverride,
    ) -> Result<GateDecision> {
        Ok(self.check_observed(_actor, check, gate_override).await?.0)
    }

    async fn check_observed(
        &self,
        _actor: &Actor,
        check: &GateCheck,
        gate_override: &GateOverride,
    ) -> Result<(GateDecision, Vec<RuleObservation>)> {
        let mut observations: Vec<RuleObservation> = Vec::new();
        let trigger = map_trigger(check.trigger);
        // Task transitions carry only the task id: resolve its project (scope
        // chain) and title (`title_prefix`) from the persisted row.
        let mut resolved;
        let check = match check.task_id {
            Some(task_id) if check.project_id.is_none() || check.task_title.is_none() => {
                resolved = check.clone();
                if let Some((project_id, title)) = self.rules.task_context(task_id).await? {
                    resolved.project_id = resolved.project_id.or(project_id);
                    resolved.task_title.get_or_insert(title);
                }
                &resolved
            }
            _ => check,
        };
        let chains = self.scope_chains(check).await?;

        let mut warnings = Vec::new();
        // (rule, rejection reason, index of the chain it blocked on, tasks
        // holding the slots of a `wip_limit`). A rule effective on several
        // chains acts once: it blocks if any branch leaves it unsatisfied.
        let mut acting: Vec<(Rule, Option<String>, usize, Vec<TaskId>)> = Vec::new();
        // Any blocked rule that forbids override poisons the whole override.
        let mut override_forbidden = false;

        for (chain_index, chain) in chains.iter().enumerate() {
            for rule in self.rules.effective_rules(chain, trigger).await? {
                if rule.mode == RuleMode::Recommendation
                    && !observations.iter().any(|o| o.rule_id == rule.id)
                {
                    observations.push(RuleObservation {
                        rule_id: rule.id,
                        rule_key: rule.rule_key.clone(),
                        rule_revision: rule.updated_at,
                        triggered: false,
                    });
                }
                // `off` is inert and never consults evidence.
                if rule.mode == RuleMode::Off || !condition_matches(rule.condition.as_ref(), check)
                {
                    continue;
                }
                // Spec §1.3: a requirement backed by recorded evidence in this
                // chain is satisfied, so the rule neither blocks nor warns here.
                // `wip_limit` is satisfied from task state instead (ADR-0015):
                // it counts the rule's own scope, whichever chain matched.
                let mut occupied = Vec::new();
                let evidence_check = if let Requirement::WipLimit { max_in_progress } =
                    rule.requirement
                {
                    occupied = self.wip_occupied(&rule.scope, check).await?;
                    let satisfied = occupied.len() < usize::from(max_in_progress);
                    EvidenceCheck {
                            satisfied,
                            reason: (!satisfied).then(|| {
                                format!(
                                    "{} of {max_in_progress} in_progress slots in the {} scope are taken",
                                    occupied.len(),
                                    rule.scope.kind()
                                )
                            }),
                        }
                } else {
                    self.requirement_satisfied(&rule, chain, check.pending_evidence.as_ref())
                        .await?
                };
                if evidence_check.satisfied {
                    continue;
                }
                match rule.mode {
                    RuleMode::Off => {}
                    RuleMode::Recommendation => {
                        let observation = observations
                            .iter_mut()
                            .find(|o| o.rule_id == rule.id)
                            .expect("advisory observation");
                        if !observation.triggered {
                            observation.triggered = true;
                            let mut warning = rule_warning(&rule);
                            if let Requirement::WipLimit { .. } = rule.requirement {
                                warning.details["in_progress_task_ids"] = json!(occupied);
                                warning.details["reason"] = json!(evidence_check.reason);
                            }
                            warnings.push(warning);
                        }
                    }
                    RuleMode::Required => {
                        if acting.iter().any(|(r, _, _, _)| r.id == rule.id) {
                            continue;
                        }
                        if !rule.override_allowed {
                            override_forbidden = true;
                        }
                        acting.push((rule, evidence_check.reason, chain_index, occupied));
                    }
                }
            }
        }
        let blocked: Vec<(&Rule, Option<String>)> = acting
            .iter()
            .map(|(rule, reason, _, _)| (rule, reason.clone()))
            .collect();

        if blocked.is_empty() {
            return Ok((
                if warnings.is_empty() {
                    GateDecision::Allowed
                } else {
                    GateDecision::Warning(warnings)
                },
                observations,
            ));
        }

        // Override path (spec §1.5): force + non-empty reason passes blocked
        // rules, but only when *every* blocked rule allows override. The
        // reason is trimmed here, once, so every transport persists the same
        // value.
        let override_reason = gate_override
            .override_reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty());
        if let (true, Some(reason), false) =
            (gate_override.force, override_reason, override_forbidden)
        {
            // The executor still sees what was bypassed (as a warning), while
            // the core records each bypassed rule as `overridden` with the
            // reason — distinct from an ignored recommendation in the log.
            return Ok((
                GateDecision::Overridden {
                    overridden: blocked.iter().map(|(rule, _)| rule_warning(rule)).collect(),
                    warnings,
                    reason: reason.to_string(),
                },
                observations,
            ));
        }

        // Build the structured outcome list (spec §1.5): all blocked first,
        // then warnings, so a client can show every requirement at once.
        let outcomes: Vec<serde_json::Value> = blocked
            .iter()
            .map(|(rule, reason)| rule_outcome(rule, "blocked", reason.as_deref()))
            .chain(warnings.iter().map(|w| {
                json!({
                    "rule_key": w.code.strip_prefix("rule_warning:").unwrap_or(&w.code),
                    "decision": "warning",
                    "message": w.message,
                })
            }))
            .collect();
        // Machine-readable unblock hints: one per blocked rule, so the caller
        // learns the exact evidence that satisfies each requirement without
        // a trial-and-error loop (the custom rule `message` does not carry
        // the requirement type, let alone the evidence kind/scope).
        // The rejection reason rides along (e.g. which document version a
        // `latest` ack must carry), since it is not derivable from the rule.
        let unblock: Vec<serde_json::Value> = acting
            .iter()
            .map(|(rule, reason, chain_index, occupied)| {
                let mut hint = unblock_hint(
                    rule,
                    &chains[*chain_index],
                    check.trigger,
                    &check.pending_plans,
                    occupied,
                );
                if let (Some(reason), Some(hint)) = (reason, hint.as_object_mut()) {
                    hint.insert("reason".into(), json!(reason));
                }
                hint
            })
            .collect();
        let (first, reason) = &blocked[0];
        Ok((
            GateDecision::Blocked {
                message: blocked_message(&blocked),
                details: json!({
                    "rule_id": first.id.to_string(),
                    "rule_key": first.rule_key,
                    "requirement": first.requirement,
                    "reason": reason,
                    "outcomes": outcomes,
                    "unblock": unblock,
                }),
            },
            observations,
        ))
    }
}

/// Map a [`Requirement`] to the evidence kind (and optional target) that
/// satisfies it. The kind strings match `EvidenceKind::as_str()`, so a rule and
/// the evidence proving it line up without translation (spec §1.3). The target
/// narrows the match (e.g. the document a `read_artifact` rule names); `None`
/// means any evidence of that kind in scope satisfies the rule. Empty field
/// lists are normalized to no additional constraint; `latest` is resolved by
/// the evidence repo against the document's current version.
fn requirement_evidence(
    req: &Requirement,
) -> (
    EvidenceKind,
    Option<String>,
    Option<&[String]>,
    Option<&str>,
) {
    match req {
        Requirement::ReadArtifact {
            doc_ref,
            min_version,
        } => (
            EvidenceKind::DocumentReadAck,
            Some(doc_ref.clone()),
            None,
            Some(min_version.as_str()),
        ),
        Requirement::IndependentTestVerification {
            source_revision, ..
        } => (
            EvidenceKind::ArtifactCreated,
            Some(format!("test-verification:{source_revision}")),
            None,
            None,
        ),
        Requirement::CreateArtifact { artifact_kind } => (
            EvidenceKind::ArtifactCreated,
            Some(artifact_kind.clone()),
            None,
            None,
        ),
        Requirement::ImpactCheck {
            target,
            required_fields,
        } => (
            EvidenceKind::ImpactAssessment,
            Some(target.clone()),
            (!required_fields.is_empty()).then_some(required_fields.as_slice()),
            None,
        ),
        Requirement::DecisionRecord { required_fields } => (
            EvidenceKind::DecisionRecord,
            None,
            (!required_fields.is_empty()).then_some(required_fields.as_slice()),
            None,
        ),
        Requirement::CompletionNote { required_fields } => (
            EvidenceKind::CompletionNote,
            None,
            (!required_fields.is_empty()).then_some(required_fields.as_slice()),
            None,
        ),
        Requirement::OwnerRequired => (EvidenceKind::OwnerAssigned, None, None, None),
        // Never consulted: satisfied from document state (`requirement_satisfied`)
        // and hinted separately (`unblock_hint`).
        Requirement::DocumentLinked => (EvidenceKind::ArtifactCreated, None, None, None),
        // Never consulted: satisfied from task state (`wip_occupied`) and
        // hinted separately (`unblock_hint`).
        Requirement::WipLimit { .. } => (EvidenceKind::ArtifactCreated, None, None, None),
        Requirement::AcceptanceCriteriaRequired => {
            (EvidenceKind::AcceptanceCriteriaDefined, None, None, None)
        }
        Requirement::RiskCheck {
            target,
            required_fields,
        } => (
            EvidenceKind::RiskCheckCompleted,
            Some(target.clone()),
            (!required_fields.is_empty()).then_some(required_fields.as_slice()),
            None,
        ),
    }
}

fn map_trigger(t: TriggerEvent) -> RuleTrigger {
    match t {
        TriggerEvent::ProjectCreated => RuleTrigger::ProjectCreated,
        TriggerEvent::PlanCreated => RuleTrigger::PlanCreated,
        TriggerEvent::PlanBeforeApprove => RuleTrigger::PlanBeforeApprove,
        TriggerEvent::TaskCreated => RuleTrigger::TaskCreated,
        TriggerEvent::TaskBeforeStart => RuleTrigger::TaskBeforeStart,
        TriggerEvent::TaskBeforeComplete => RuleTrigger::TaskBeforeComplete,
        TriggerEvent::RunBeforeExecute => RuleTrigger::RunBeforeExecute,
        TriggerEvent::RunBeforeComplete => RuleTrigger::RunBeforeComplete,
        TriggerEvent::DocumentCreated => RuleTrigger::DocumentCreated,
        TriggerEvent::TaskHandoff => RuleTrigger::TaskHandoff,
    }
}

/// Match a rule condition against a check (spec §1.2 v1 fields). Empty / `None`
/// condition matches everything. Semantics: AND across fields, OR within a
/// list. Only the status-transition and task-title-prefix fields exist in v1;
/// the spec's other
/// targeting fields (priority, changed_paths, …) are omitted from
/// [`Condition`] until their carrier reaches `GateCheck`.
fn condition_matches(condition: Option<&Condition>, check: &GateCheck) -> bool {
    let Some(cond) = condition else {
        return true;
    };
    if cond.is_empty() {
        return true;
    }
    if let Some(allowed) = &cond.status_from {
        match check.status_from {
            Some(s) => {
                if !allowed.contains(&s) {
                    return false;
                }
            }
            None => return false,
        }
    }
    if let Some(allowed) = &cond.status_to {
        match check.status_to {
            Some(s) => {
                if !allowed.contains(&s) {
                    return false;
                }
            }
            None => return false,
        }
    }
    if let Some(prefixes) = &cond.title_prefix {
        match &check.task_title {
            Some(title) if prefixes.iter().any(|p| title.starts_with(p.as_str())) => {}
            _ => return false,
        }
    }
    true
}

fn rule_warning(rule: &Rule) -> MutationWarning {
    MutationWarning {
        code: format!("rule_warning:{}", rule.rule_key),
        message: warn_message(rule),
        details: json!({
            "rule_id": rule.id.to_string(),
            "rule_key": rule.rule_key,
            "requirement": rule.requirement,
        }),
    }
}

fn rule_outcome(rule: &Rule, decision: &str, reason: Option<&str>) -> serde_json::Value {
    let mut outcome = json!({
        "rule_id": rule.id.to_string(),
        "rule_key": rule.rule_key,
        "decision": decision,
        "message": warn_message(rule),
        "requirement": rule.requirement,
    });
    if let Some(reason) = reason {
        outcome["reason"] = json!(reason);
    }
    outcome
}

/// "What unblocks me" for one blocked rule: the requirement type, the evidence
/// kind's reach ceiling, and an `evidence` object shaped exactly like the
/// `evidence` argument of `daruma_evidence_submit` — `{kind, scope, target?}`,
/// where `scope` is the serde form of [`RuleScope`] (`{kind, id}`) — so the
/// hint can be pasted into the tool call without renaming a single field. The
/// handler appends these hints to the `rule_blocked` error so an agent can
/// submit the right evidence on the first attempt.
///
/// Scope choice mirrors `reachable` in `daruma_storage::evidence_repo`: the
/// innermost element of the check's chain that the kind's reach covers (with
/// the same inwards fallback when the chain has no element at the ceiling).
///
/// Creation triggers are special: the gate runs BEFORE persist, so the
/// innermost id belongs to an entity that does not exist yet, and a retry
/// mints a fresh one (`CreateTask`/`CreatePlan` assign ids server-side;
/// `NewPlan` has no id field at all). Evidence recorded against the phantom
/// id would never match, so the element the trigger itself creates is
/// excluded from the advice and the parent scope is hinted instead. The same
/// holds for every plan the batch stages (`staged_plans`, e.g.
/// `MaterializePlan`'s new plan on its tasks' `task.created`): it has no row
/// yet, `daruma_evidence_submit` would reject it as unknown, and a retry mints
/// a fresh id — so the chain is cut at the first staged element and the
/// nearest persisted ancestor in reach is hinted. When no
/// remaining element sits inside the kind's reach — always the case for
/// self-only kinds (`owner_assigned`, `acceptance_criteria_defined`,
/// `completion_note`) on a creation trigger, since the parent is above their
/// ceiling — the requirement cannot be satisfied before creation at all. The
/// hint then carries no `scope` (none would work) and an honest `note`
/// instead of pretending otherwise.
fn unblock_hint(
    rule: &Rule,
    chain: &[RuleScope],
    trigger: TriggerEvent,
    staged_plans: &[(PlanId, Option<PlanId>)],
    wip_occupied: &[TaskId],
) -> serde_json::Value {
    let (kind, target, _, _) = requirement_evidence(&rule.requirement);
    if let Requirement::IndependentTestVerification {
        executor_id,
        source_revision,
    } = &rule.requirement
    {
        return json!({
            "rule_key": rule.rule_key,
            "requirement": "independent_test_verification",
            "executor_id": executor_id,
            "source_revision": source_revision,
            "reach": "self_only",
            "evidence": { "kind": kind, "scope": chain.last(), "target": target, "payload": { "passed": true } },
            "note": "Verifier submits using its own authenticated identity; payload actor fields do not establish independence."
        });
    }
    if let Requirement::DocumentLinked = rule.requirement {
        return json!({
            "rule_key": rule.rule_key,
            "requirement_type": "document_linked",
            "reach": "self_only",
            "note": "no evidence to submit: create a document and link it to this task (LinkDocumentToTask / daruma_doc_link_task); archived documents do not count"
        });
    }
    // ADR-0015 §4: a WIP ceiling has no evidence; the three ways out are a
    // freed slot, a reconciled stuck task, or an explicit override.
    if let Requirement::WipLimit { max_in_progress } = rule.requirement {
        let override_way = if rule.override_allowed {
            "or pass force + override_reason"
        } else {
            "this rule forbids override"
        };
        return json!({
            "rule_key": rule.rule_key,
            "requirement_type": "wip_limit",
            "max_in_progress": max_in_progress,
            "scope": rule.scope,
            "in_progress_task_ids": wip_occupied,
            "note": format!(
                "no evidence to submit: complete one of in_progress_task_ids or return it to todo, reopen a stuck one without a live claim (daruma_stuck / reconciliation), {override_way}"
            ),
        });
    }
    let reach = kind.reach();
    // Sanity on the FULL chain (before any slicing): `scope_chain` always
    // seeds the tenant root.
    let _tenant_root = chain
        .first()
        .expect("scope chain always has the tenant root");

    let creates_innermost = matches!(
        trigger,
        TriggerEvent::ProjectCreated | TriggerEvent::PlanCreated | TriggerEvent::TaskCreated
    );
    // The slice of the chain the kind may be read from (mirrors `reachable`),
    // minus the phantom elements: the one a creation trigger is about to
    // persist and every plan staged by the same batch (with whatever nests
    // inside it).
    let start = match reach {
        EvidenceReach::SelfOnly => chain.len() - 1,
        _ => {
            let ceiling = reach_ceiling(reach);
            chain
                .iter()
                .position(|s| scope_rank(s) >= ceiling)
                .unwrap_or(chain.len() - 1)
        }
    };
    let first_staged = chain.iter().position(|scope| {
        matches!(scope, RuleScope::Plan { id } if staged_plans.iter().any(|(staged, _)| staged == id))
    });
    let end = if creates_innermost {
        chain.len() - 1
    } else {
        chain.len()
    }
    .min(first_staged.unwrap_or(chain.len()));
    // `start > end` when the only in-reach elements are phantoms.
    let advised = chain.get(start..end).and_then(<[RuleScope]>::last);

    let mut evidence = json!({ "kind": kind.as_str() });
    if let Some(target) = target {
        evidence["target"] = json!(target);
    }
    if let Some(scope) = advised {
        evidence["scope"] = json!(scope);
    }
    let mut hint = json!({
        "rule_key": rule.rule_key,
        "requirement_type": rule.requirement.type_str(),
        "reach": reach_str(reach),
        "evidence": evidence,
    });
    if trigger == TriggerEvent::TaskCreated && kind == EvidenceKind::AcceptanceCriteriaDefined {
        hint["note"] = json!("provide non-empty tasks[].acceptance_criteria during materialization with project:write");
    } else if advised.is_none() {
        hint["note"] = json!(if rule.override_allowed {
            "unsatisfiable before creation; requires override"
        } else {
            "unsatisfiable before creation and this rule forbids override; the rule must be relaxed or disabled"
        });
    }
    hint
}

/// Rank of a scope level (tenant outermost … task innermost) — the same table
/// `reachable` in `daruma_storage::evidence_repo` caps chains with.
fn scope_rank(scope: &RuleScope) -> u8 {
    match scope {
        RuleScope::Tenant => 0,
        RuleScope::Project { .. } => 1,
        RuleScope::Plan { .. } => 2,
        RuleScope::Task { .. } => 3,
    }
}

/// Ceiling rank for an evidence reach. `SelfOnly` is handled by slicing to the
/// innermost element, not by rank; its value here is never used.
fn reach_ceiling(reach: EvidenceReach) -> u8 {
    match reach {
        EvidenceReach::Tenant => 0,
        EvidenceReach::Project => 1,
        EvidenceReach::Plan => 2,
        EvidenceReach::SelfOnly => 3,
    }
}

/// Wire form of [`EvidenceReach`] for the unblock hint. A `match` rather than
/// a `Serialize` impl: the domain enum keeps no serde contract until a real
/// consumer needs one.
fn reach_str(reach: EvidenceReach) -> &'static str {
    match reach {
        EvidenceReach::SelfOnly => "self_only",
        EvidenceReach::Plan => "plan",
        EvidenceReach::Project => "project",
        EvidenceReach::Tenant => "tenant",
    }
}

fn warn_message(rule: &Rule) -> String {
    if rule.message.trim().is_empty() {
        format!(
            "rule `{}` requires `{}`",
            rule.rule_key,
            rule.requirement.type_str()
        )
    } else {
        rule.message.clone()
    }
}

fn blocked_message(blocked: &[(&Rule, Option<String>)]) -> String {
    if blocked.len() == 1 {
        warn_message(blocked[0].0)
    } else {
        let keys: Vec<&str> = blocked
            .iter()
            .map(|(rule, _)| rule.rule_key.as_str())
            .collect();
        format!(
            "{} rules block this transition: {}",
            blocked.len(),
            keys.join(", ")
        )
    }
}
