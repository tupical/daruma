//! Rule-engine integration tests (docs/LIFECYCLE_RULES_SPEC.md §5).
//!
//! Wires the real `RuleRepo` + `RuleEngineGate` into a `CommandHandler` and
//! exercises the three example rules from the spec:
//!   1. read-architecture-md  (read_artifact, required)   → blocks plan approve
//!   2. auth-impact-check      (impact_check, required)    → blocks task start
//!   3. completion-note        (completion_note, required) → blocks task complete
//!
//! Also covers the mode matrix (off / recommendation / required) and the
//! determinism / override semantics. Decisions are deterministic: the same
//! rules + transition always yield the same result.

use std::sync::Arc;

use daruma_core::lifecycle_gate::{
    GateCheck, GateDecision, GateOverride, LifecycleGate, TriggerEvent,
};
use daruma_core::rule_engine::RuleEngineGate;
use daruma_core::{Command, CommandHandler};
use daruma_domain::{
    Actor, CanStart, Condition, EvidenceKind, NewEvidence, NewPlan, NewRule, PlanStatus,
    Requirement, Rule, RuleMode, RuleScope, RuleTrigger, Status,
};
use daruma_events::{Event, EventBus, EventStore};
use daruma_shared::{AgentId, CoreError, PlanId, ProjectId, TaskId};
use daruma_storage::{
    ActivityRepo, CommentRepo, Db, DocumentRepo, EvidenceRepo, PlanRepo, ProjectRepo, RelationRepo,
    RuleRepo, RunRepo, SqliteEventStore, TaskRepo,
};

struct Stack {
    evidence: Arc<EvidenceRepo>,
    handler: CommandHandler,
    relations: Arc<RelationRepo>,
    gate: Arc<dyn LifecycleGate>,
}

impl Stack {
    /// `can_start` as the HTTP route calls it: same gate the command dispatch
    /// uses, so the two answers are comparable.
    async fn can_start(&self, task: TaskId) -> CanStart {
        let actor = Actor::user();
        daruma_core::can_start(
            &self.handler.tasks,
            &self.relations,
            Some((self.gate.as_ref(), &actor)),
            task,
        )
        .await
        .expect("can_start")
    }
}

async fn stack() -> Stack {
    let db = Db::memory().await.unwrap();
    db.migrate().await.unwrap();
    let pool = db.pool().clone();
    let store: Arc<dyn EventStore> = Arc::new(SqliteEventStore::new(pool.clone()));
    let tasks = Arc::new(TaskRepo::new(pool.clone()));
    let projects = Arc::new(ProjectRepo::new(pool.clone()));
    let comments = Arc::new(CommentRepo::new(pool.clone()));
    let activity = Arc::new(ActivityRepo::new(pool.clone()));
    let plans = Arc::new(PlanRepo::new(pool.clone()));
    let rules = Arc::new(RuleRepo::new(pool.clone()));
    let evidence = Arc::new(EvidenceRepo::new(pool.clone()));
    let relations = Arc::new(RelationRepo::new(pool.clone()));
    let documents = Arc::new(DocumentRepo::new(pool.clone()));
    let gate: Arc<dyn LifecycleGate> = Arc::new(RuleEngineGate::with_evidence(
        rules.clone(),
        evidence.clone(),
    ));

    let handler = CommandHandler::new(
        store,
        tasks,
        projects,
        comments,
        activity,
        EventBus::default(),
    )
    .with_plans(plans)
    .with_runs(Arc::new(RunRepo::new(pool.clone())))
    .with_rules(rules.clone())
    .with_evidence(evidence.clone())
    .with_documents(documents)
    // The gate reads evidence so a satisfied `required` requirement unblocks.
    // The same instance answers `can_start`: two gates could drift, one cannot.
    .with_lifecycle_gate(gate.clone());

    Stack {
        evidence,
        handler,
        relations,
        gate,
    }
}

/// Record a piece of evidence through the command bus (so it lands in the same
/// projection the gate reads).
async fn record_evidence(stack: &Stack, evidence: NewEvidence) {
    stack
        .handler
        .handle(Command::RecordEvidence { evidence }, Actor::user())
        .await
        .expect("record evidence");
}

fn new_evidence(kind: EvidenceKind, scope: RuleScope, target: Option<&str>) -> NewEvidence {
    NewEvidence {
        id: None,
        kind,
        scope,
        target: target.map(|s| s.to_string()),
        doc_version: None,
        reason: "test evidence".into(),
        payload: serde_json::Value::Null,
        project_id: None,
        plan_id: None,
        task_id: None,
        run_id: None,
        artifact_id: None,
        rule_id: None,
        supersedes: None,
    }
}

fn new_rule(
    rule_key: &str,
    scope: RuleScope,
    trigger: RuleTrigger,
    requirement: Requirement,
    mode: RuleMode,
    override_allowed: bool,
) -> NewRule {
    NewRule {
        id: None,
        rule_key: rule_key.into(),
        title: rule_key.into(),
        scope,
        trigger,
        condition: None,
        requirement,
        mode,
        message: format!("{rule_key} message"),
        override_allowed,
        enabled: true,
    }
}

async fn install(stack: &Stack, rule: NewRule) -> Rule {
    let envs = stack
        .handler
        .handle(Command::CreateRule { rule }, Actor::user())
        .await
        .expect("create rule");
    match &envs[0].payload {
        Event::RuleCreated { rule } => rule.clone(),
        other => panic!("expected RuleCreated, got {other:?}"),
    }
}

async fn create_task(stack: &Stack, title: &str) -> TaskId {
    let envs = stack
        .handler
        .handle(
            Command::CreateTask {
                task: daruma_domain::NewTask::new(title),
            },
            Actor::user(),
        )
        .await
        .unwrap();
    match &envs[0].payload {
        Event::TaskCreated { task } => task.id.unwrap(),
        other => panic!("expected TaskCreated, got {other:?}"),
    }
}

async fn create_plan(stack: &Stack, project: ProjectId) -> PlanId {
    let new_plan = NewPlan::new("Plan", project, Actor::user());
    let envs = stack
        .handler
        .handle(
            Command::CreatePlan {
                plan: new_plan,
                external_ref: None,
            },
            Actor::user(),
        )
        .await
        .unwrap();
    match &envs[0].payload {
        Event::PlanCreated { plan } => plan.id,
        other => panic!("expected PlanCreated, got {other:?}"),
    }
}

fn is_blocked(err: &CoreError, fragment: &str) -> bool {
    let msg = err.to_string();
    msg.contains("rule_blocked") && msg.contains(fragment)
}

// ── Example 3: completion-note blocks task.before_complete ──────────────────────

#[tokio::test]
async fn example3_completion_note_required_blocks_complete() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec!["actor".into(), "reason".into()],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;

    let task = create_task(&stack, "Ship it").await;
    let err = stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("completion-note required must block");
    assert!(is_blocked(&err, "completion-note message"), "got: {err}");

    // The task did not transition (blocked before persist).
    assert_eq!(
        stack.handler.tasks.get(task).await.unwrap().unwrap().status,
        Status::Inbox,
        "blocked before persist — task unchanged"
    );
}

#[tokio::test]
async fn example3_recommendation_warns_but_proceeds() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Recommendation,
            true,
        ),
    )
    .await;

    let task = create_task(&stack, "Ship it").await;
    let outcome = stack
        .handler
        .handle_with_warnings(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect("recommendation must not block");
    assert_eq!(outcome.warnings.len(), 1, "one rule warning surfaced");
    assert_eq!(outcome.warnings[0].code, "rule_warning:completion-note");
    assert_eq!(
        stack.handler.tasks.get(task).await.unwrap().unwrap().status,
        Status::Done
    );
}

#[tokio::test]
async fn off_mode_not_evaluated() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Off,
            true,
        ),
    )
    .await;

    let task = create_task(&stack, "Ship it").await;
    let outcome = stack
        .handler
        .handle_with_warnings(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect("off rule is inert");
    assert!(outcome.warnings.is_empty(), "off → no warning");
    assert_eq!(
        stack.handler.tasks.get(task).await.unwrap().unwrap().status,
        Status::Done
    );
}

// ── Example 2: auth-impact-check blocks task.before_start ───────────────────────

#[tokio::test]
async fn example2_impact_check_required_blocks_start() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "auth-impact-check",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeStart,
            Requirement::ImpactCheck {
                target: "auth-module".into(),
                required_fields: vec!["risk_level".into()],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;

    let task = create_task(&stack, "Touch auth").await;
    let err = stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::InProgress,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("impact check required must block start");
    assert!(is_blocked(&err, "auth-impact-check message"), "got: {err}");
    assert_eq!(
        stack.handler.tasks.get(task).await.unwrap().unwrap().status,
        Status::Inbox,
        "blocked before persist — task unchanged"
    );
}

// ── Example 1: read-architecture-md blocks plan.before_approve ──────────────────

#[tokio::test]
async fn example1_read_artifact_required_blocks_plan_approve() {
    let stack = stack().await;
    let project = ProjectId::new();
    install(
        &stack,
        new_rule(
            "read-architecture-md",
            RuleScope::Tenant,
            RuleTrigger::PlanBeforeApprove,
            Requirement::ReadArtifact {
                doc_ref: "architecture.md".into(),
                min_version: "latest".into(),
            },
            RuleMode::Required,
            false,
        ),
    )
    .await;

    let plan = create_plan(&stack, project).await;
    let err = stack
        .handler
        .handle(
            Command::SetPlanStatus {
                plan_id: plan,
                status: PlanStatus::Active,
                force: false,
                override_reason: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("read_artifact required must block approve");
    assert!(
        is_blocked(&err, "read-architecture-md message"),
        "got: {err}"
    );
}

#[tokio::test]
async fn plan_approve_override_passes_and_returns_the_bypassed_rule_as_a_warning() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "read-architecture-md",
            RuleScope::Tenant,
            RuleTrigger::PlanBeforeApprove,
            Requirement::ReadArtifact {
                doc_ref: "architecture.md".into(),
                min_version: "latest".into(),
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;

    let plan = create_plan(&stack, ProjectId::new()).await;
    let command = |force, override_reason| Command::SetPlanStatus {
        plan_id: plan,
        status: PlanStatus::Active,
        force,
        override_reason,
    };
    let err = stack
        .handler
        .handle(command(false, None), Actor::user())
        .await
        .expect_err("the rule must block a normal approval");
    assert!(
        is_blocked(&err, "read-architecture-md message"),
        "got: {err}"
    );

    let outcome = stack
        .handler
        .handle_with_warnings(
            command(true, Some("urgent production repair".into())),
            Actor::user(),
        )
        .await
        .expect("force + reason must pass an override_allowed plan rule");
    assert!(outcome.events.iter().any(|event| matches!(
        &event.payload,
        Event::PlanStatusChanged {
            plan_id,
            to: PlanStatus::Active,
            ..
        } if *plan_id == plan
    )));
    assert_eq!(outcome.warnings.len(), 1);
    assert_eq!(
        outcome.warnings[0].code,
        "rule_warning:read-architecture-md"
    );
    // The plan path audits the bypass the same way as the task path.
    assert!(outcome.events.iter().any(|event| matches!(
        &event.payload,
        Event::RuleFired {
            rule_key,
            decision: daruma_events::event::RuleDecision::Overridden,
            override_reason: Some(reason),
            plan_id: Some(fired_on),
            ..
        } if rule_key == "read-architecture-md"
            && reason == "urgent production repair"
            && *fired_on == plan
    )));
}

#[tokio::test]
async fn blank_plan_override_reason_does_not_bypass_the_rule() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "read-architecture-md",
            RuleScope::Tenant,
            RuleTrigger::PlanBeforeApprove,
            Requirement::ReadArtifact {
                doc_ref: "architecture.md".into(),
                min_version: "latest".into(),
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;

    let plan = create_plan(&stack, ProjectId::new()).await;
    let err = stack
        .handler
        .handle(
            Command::SetPlanStatus {
                plan_id: plan,
                status: PlanStatus::Active,
                force: true,
                override_reason: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("force alone must not override a plan rule");
    assert!(is_blocked(&err, "read-architecture-md"), "got: {err}");

    let err = stack
        .handler
        .handle(
            Command::SetPlanStatus {
                plan_id: plan,
                status: PlanStatus::Active,
                force: true,
                override_reason: Some("   ".into()),
            },
            Actor::user(),
        )
        .await
        .expect_err("a whitespace reason must not override a plan rule");
    assert!(is_blocked(&err, "read-architecture-md"), "got: {err}");
}

#[tokio::test]
async fn non_overridable_plan_rule_poisons_the_whole_override() {
    let stack = stack().await;
    for (rule_key, override_allowed) in [("may-bypass", true), ("no-bypass", false)] {
        install(
            &stack,
            new_rule(
                rule_key,
                RuleScope::Tenant,
                RuleTrigger::PlanBeforeApprove,
                Requirement::ReadArtifact {
                    doc_ref: format!("{rule_key}.md"),
                    min_version: "latest".into(),
                },
                RuleMode::Required,
                override_allowed,
            ),
        )
        .await;
    }

    let plan = create_plan(&stack, ProjectId::new()).await;
    let err = stack
        .handler
        .handle(
            Command::SetPlanStatus {
                plan_id: plan,
                status: PlanStatus::Active,
                force: true,
                override_reason: Some("urgent production repair".into()),
            },
            Actor::user(),
        )
        .await
        .expect_err("a non-overridable plan rule must survive force + reason");
    assert!(is_blocked(&err, "may-bypass"), "got: {err}");
    assert!(is_blocked(&err, "no-bypass"), "got: {err}");
}

// ── Override (spec §1.5) ────────────────────────────────────────────────────────

#[tokio::test]
async fn override_allowed_rule_passes_with_force_in_commands_path() {
    // `force` without a reason is a silent override, and the gate refuses it:
    // an escape hatch that leaves no trace is indistinguishable from the rule
    // not existing (spec §1.5).
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;

    let task = create_task(&stack, "Ship it").await;
    let err = stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: true,
                override_reason: None, // force alone, no reason
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("silent force must not bypass a required rule");
    assert!(is_blocked(&err, "completion-note"), "got: {err}");
}

/// `force` + a non-empty reason passes a rule that permits override. This is
/// the whole escape hatch: before `override_reason` had a wire field it was
/// unreachable from any client, so the branch existed only on paper.
#[tokio::test]
async fn force_with_a_reason_overrides_a_rule_that_allows_it() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;

    let task = create_task(&stack, "Ship it").await;
    stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: true,
                override_reason: Some("hotfix: production is down".into()),
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect("force + reason must pass an override_allowed rule");
    assert_eq!(
        stack.handler.tasks.get(task).await.unwrap().unwrap().status,
        Status::Done
    );
}

/// A bypass of a mandatory rule is audited as `overridden` with the trimmed
/// reason, apart from a recommendation that merely warned on the same
/// transition: before, both landed as `RuleFired(warning)` and the reason was
/// dropped, so the log could not tell a bypass from an ignored advisory.
#[tokio::test]
async fn an_override_is_audited_as_overridden_with_its_trimmed_reason() {
    use daruma_events::event::RuleDecision;

    let stack = stack().await;
    let required = install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;
    let advisory = install(
        &stack,
        new_rule(
            "auth-impact-check",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::ImpactCheck {
                target: "auth-module".into(),
                required_fields: vec!["risk_level".into()],
            },
            RuleMode::Recommendation,
            true,
        ),
    )
    .await;

    let task = create_task(&stack, "Ship it").await;
    let before_seq = stack.handler.store.latest_seq().await.unwrap();
    let outcome = stack
        .handler
        .handle_with_warnings(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: true,
                override_reason: Some("  hotfix: production is down \n".into()),
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect("force + reason must pass an override_allowed rule");

    // The executor still sees both rules, recommendation first.
    let codes: Vec<_> = outcome.warnings.iter().map(|w| w.code.as_str()).collect();
    assert_eq!(
        codes,
        [
            "rule_warning:auth-impact-check",
            "rule_warning:completion-note"
        ]
    );

    let fired: Vec<_> = stack
        .handler
        .store
        .load_since(before_seq, 100)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|env| match env.payload {
            Event::RuleFired {
                rule_id,
                decision,
                override_reason,
                task_id,
                ..
            } => Some((rule_id, decision, override_reason, task_id)),
            _ => None,
        })
        .collect();
    assert_eq!(
        fired,
        [
            (advisory.id, RuleDecision::Warning, None, Some(task)),
            (
                required.id,
                RuleDecision::Overridden,
                Some("hotfix: production is down".to_string()),
                Some(task),
            ),
        ]
    );
    assert_eq!(
        stack.handler.tasks.get(task).await.unwrap().unwrap().status,
        Status::Done
    );
}

/// A blank reason is no reason: whitespace must not buy a bypass, or the
/// requirement degrades to "type any character".
#[tokio::test]
async fn a_blank_override_reason_does_not_buy_a_bypass() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;

    let task = create_task(&stack, "Ship it").await;
    let err = stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: true,
                override_reason: Some("   ".into()),
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("a whitespace reason must not override");
    assert!(is_blocked(&err, "completion-note"), "got: {err}");
}

/// One rule that forbids override poisons the whole override, even when every
/// other blocked rule would have allowed it — otherwise the strictest rule in
/// the set could be bypassed by pairing it with a lenient one.
#[tokio::test]
async fn a_single_non_overridable_rule_poisons_the_whole_override() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;
    install(
        &stack,
        new_rule(
            "no-bypass",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::OwnerRequired,
            RuleMode::Required,
            false,
        ),
    )
    .await;

    let task = create_task(&stack, "Ship it").await;
    let err = stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: true,
                override_reason: Some("hotfix: production is down".into()),
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("a non-overridable rule must survive force + reason");
    assert!(is_blocked(&err, "completion-note"), "got: {err}");
    assert!(is_blocked(&err, "no-bypass"), "got: {err}");
    assert_eq!(
        stack.handler.tasks.get(task).await.unwrap().unwrap().status,
        Status::Inbox,
        "blocked before persist"
    );
}

// ── Determinism (spec invariant 8) ──────────────────────────────────────────────

#[tokio::test]
async fn decision_is_deterministic() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;

    for _ in 0..3 {
        let task = create_task(&stack, "repeat").await;
        let err = stack
            .handler
            .handle(
                Command::SetStatus {
                    id: task,
                    status: Status::Done,
                    force: false,
                    override_reason: None,
                    comment: None,
                },
                Actor::user(),
            )
            .await
            .expect_err("same inputs, same block");
        assert!(is_blocked(&err, "completion-note"));
    }
}

// ── Evidence satisfaction (spec §1.3; OSS task 019eb65a-3185) ────────────────────

/// required + matching evidence → the requirement is satisfied → allowed.
#[tokio::test]
async fn required_with_evidence_allows_complete() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;

    let task = create_task(&stack, "Ship it").await;
    // A completion note is a statement about THIS task, so it is recorded on the
    // task — a tenant-wide one is refused, and would not satisfy the rule anyway.
    record_evidence(
        &stack,
        new_evidence(
            EvidenceKind::CompletionNote,
            RuleScope::Task { id: task },
            None,
        ),
    )
    .await;
    let outcome = stack
        .handler
        .handle_with_warnings(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect("evidence satisfies the requirement → allowed");
    assert!(outcome.warnings.is_empty(), "satisfied → no warning");
    assert_eq!(
        stack.handler.tasks.get(task).await.unwrap().unwrap().status,
        Status::Done,
        "requirement satisfied by evidence — transition proceeds"
    );
}

/// required + NO evidence → still blocked (the v1-equivalent honest behaviour).
#[tokio::test]
async fn required_without_evidence_blocks_complete() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;

    let task = create_task(&stack, "Ship it").await;
    let err = stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("no evidence → required still blocks");
    assert!(is_blocked(&err, "completion-note"), "got: {err}");
}

/// Evidence of the wrong kind does not satisfy a requirement.
#[tokio::test]
async fn evidence_of_wrong_kind_does_not_satisfy() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;
    let task = create_task(&stack, "Ship it").await;
    // Wrong kind: a risk check does not satisfy a completion-note requirement.
    record_evidence(
        &stack,
        new_evidence(
            EvidenceKind::RiskCheckCompleted,
            RuleScope::Task { id: task },
            None,
        ),
    )
    .await;
    let err = stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("mismatched evidence kind → still blocked");
    assert!(is_blocked(&err, "completion-note"), "got: {err}");
}

/// A targeted requirement (read_artifact for a named doc) is satisfied only by
/// evidence naming the same target.
#[tokio::test]
async fn targeted_read_artifact_satisfied_by_matching_target() {
    let stack = stack().await;
    let project = ProjectId::new();
    install(
        &stack,
        new_rule(
            "read-architecture-md",
            RuleScope::Tenant,
            RuleTrigger::PlanBeforeApprove,
            Requirement::ReadArtifact {
                doc_ref: "architecture.md".into(),
                min_version: "latest".into(),
            },
            RuleMode::Required,
            false,
        ),
    )
    .await;
    record_evidence(
        &stack,
        new_evidence(
            EvidenceKind::DocumentReadAck,
            RuleScope::Tenant,
            Some("architecture.md"),
        ),
    )
    .await;

    let plan = create_plan(&stack, project).await;
    stack
        .handler
        .handle(
            Command::SetPlanStatus {
                plan_id: plan,
                status: PlanStatus::Active,
                force: false,
                override_reason: None,
            },
            Actor::user(),
        )
        .await
        .expect("matching read-ack satisfies the requirement → approve allowed");
}

#[tokio::test]
async fn required_fields_reject_incomplete_evidence_and_explain_why() {
    let stack = stack().await;
    install(&stack, impact_check_rule()).await;
    let task = create_task(&stack, "Touch auth").await;
    let mut evidence = new_evidence(
        EvidenceKind::ImpactAssessment,
        RuleScope::Task { id: task },
        Some("auth-module"),
    );
    evidence.payload = serde_json::json!({"summary": "checked"});
    record_evidence(&stack, evidence).await;

    let check = GateCheck {
        trigger: TriggerEvent::TaskBeforeStart,
        project_id: None,
        task_id: Some(task),
        plan_id: None,
        run_id: None,
        document_id: None,
        handoff_id: None,
        status_from: Some(Status::Inbox),
        status_to: Some(Status::InProgress),
        plan_status_from: None,
        plan_status_to: None,
        task_title: None,
        pending_plan_ids: vec![],
        pending_plans: vec![],
        pending_evidence: None,
        pending_statuses: vec![],
    };
    let GateDecision::Blocked { details, .. } = stack
        .gate
        .check(&Actor::user(), &check, &GateOverride::default())
        .await
        .unwrap()
    else {
        panic!("missing required payload field must block");
    };
    assert!(details["reason"].as_str().unwrap().contains("risk_level"));
    assert!(details["outcomes"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("risk_level"));

    let mut complete = new_evidence(
        EvidenceKind::ImpactAssessment,
        RuleScope::Task { id: task },
        Some("auth-module"),
    );
    complete.payload = serde_json::json!({"risk_level": "low"});
    record_evidence(&stack, complete).await;
    start(&stack, task)
        .await
        .expect("a non-empty required field must satisfy the rule");
}

#[tokio::test]
async fn read_artifact_min_version_is_enforced_numerically() {
    for (version, expected) in [("1", false), ("3", true), ("v3", true)] {
        let stack = stack().await;
        install(
            &stack,
            new_rule(
                "read-architecture-md",
                RuleScope::Tenant,
                RuleTrigger::TaskBeforeStart,
                Requirement::ReadArtifact {
                    doc_ref: "architecture.md".into(),
                    min_version: "3".into(),
                },
                RuleMode::Required,
                false,
            ),
        )
        .await;
        let task = create_task(&stack, "Implement architecture").await;
        let mut evidence = new_evidence(
            EvidenceKind::DocumentReadAck,
            RuleScope::Task { id: task },
            Some("architecture.md"),
        );
        evidence.doc_version = Some(version.into());
        record_evidence(&stack, evidence).await;

        let check = GateCheck {
            trigger: TriggerEvent::TaskBeforeStart,
            project_id: None,
            task_id: Some(task),
            plan_id: None,
            run_id: None,
            document_id: None,
            handoff_id: None,
            status_from: Some(Status::Inbox),
            status_to: Some(Status::InProgress),
            plan_status_from: None,
            plan_status_to: None,
            task_title: None,
            pending_plan_ids: vec![],
            pending_plans: vec![],
            pending_evidence: None,
            pending_statuses: vec![],
        };
        let decision = stack
            .gate
            .check(&Actor::user(), &check, &GateOverride::default())
            .await
            .unwrap();
        if expected {
            assert!(
                matches!(decision, GateDecision::Allowed),
                "doc_version={version}"
            );
        } else {
            let GateDecision::Blocked { details, .. } = decision else {
                panic!("doc_version={version} must block");
            };
            assert!(details["reason"]
                .as_str()
                .unwrap()
                .contains("older than required 3"));
        }
    }
}

/// Corporate-game repro (task 01a130e4): a task-scoped, non-overridable
/// `read_artifact` rule with `min_version = latest` names a real document. A
/// v1 ack must stop counting once the document changes — through replace or
/// append — and the blocked start (plain or force + reason) leaves the task,
/// its comments and the event log untouched. A fresh ack of the current
/// version unblocks it.
#[tokio::test]
async fn read_artifact_latest_rejects_an_ack_of_a_superseded_document_version() {
    for append in [false, true] {
        let stack = stack().await;
        let task = create_task(&stack, "Follow the policy").await;
        let envs = stack
            .handler
            .handle(
                Command::CreateDocument {
                    new_doc: daruma_domain::NewDocument {
                        id: None,
                        project_id: ProjectId::new(),
                        kind: daruma_domain::DocumentKind::Interview,
                        title: "Policy".into(),
                        content: Some("version one".into()),
                        status: None,
                        task_id: Some(task),
                        trigger_kind: None,
                        consumer: None,
                    },
                },
                Actor::user(),
            )
            .await
            .expect("create document");
        let Event::DocumentCreated { document } = &envs[0].payload else {
            panic!("expected DocumentCreated");
        };
        let doc_id = document.id;
        // Clients name the document by its bare id, as the MCP surface prints it.
        let doc_ref = serde_json::to_value(doc_id)
            .unwrap()
            .as_str()
            .unwrap()
            .to_string();
        install(
            &stack,
            new_rule(
                "read-policy-latest",
                RuleScope::Task { id: task },
                RuleTrigger::TaskBeforeStart,
                Requirement::ReadArtifact {
                    doc_ref: doc_ref.clone(),
                    min_version: "latest".into(),
                },
                RuleMode::Required,
                false,
            ),
        )
        .await;
        let mut ack_v1 = new_evidence(
            EvidenceKind::DocumentReadAck,
            RuleScope::Task { id: task },
            Some(&doc_ref),
        );
        ack_v1.doc_version = Some("1".into());
        record_evidence(&stack, ack_v1).await;
        assert!(stack.can_start(task).await.ready, "v1 ack of v1 is current");

        let change = if append {
            Command::AppendDocumentContent {
                document_id: doc_id,
                append: "version two addendum".into(),
            }
        } else {
            Command::ReplaceDocumentContent {
                document_id: doc_id,
                content: "version two".into(),
            }
        };
        stack.handler.handle(change, Actor::user()).await.unwrap();

        let seq_before = stack.handler.store.latest_seq().await.unwrap();
        let comments_before = stack
            .handler
            .comments
            .list_for_task(task)
            .await
            .unwrap()
            .len();
        let err = start(&stack, task)
            .await
            .expect_err("a stale v1 ack must not satisfy latest");
        assert!(is_blocked(&err, "read-policy-latest"), "got: {err}");
        assert!(
            err.to_string().contains("current document version 2"),
            "got: {err}"
        );
        let err = stack
            .handler
            .handle(
                Command::SetStatus {
                    id: task,
                    status: Status::InProgress,
                    force: true,
                    override_reason: Some("I read it last week".into()),
                    comment: None,
                },
                Actor::user(),
            )
            .await
            .expect_err("force + reason must not bypass a non-overridable rule");
        assert!(is_blocked(&err, "read-policy-latest"), "got: {err}");
        assert!(!stack.can_start(task).await.ready);
        assert_eq!(
            stack.handler.tasks.get(task).await.unwrap().unwrap().status,
            Status::Inbox
        );
        // A block appends only its `rule_*` audit trail — never a task mutation.
        let since = stack
            .handler
            .store
            .load_since(seq_before, 100)
            .await
            .unwrap();
        assert!(
            since
                .iter()
                .all(|env| env.payload.kind().starts_with("rule_")),
            "unexpected events: {:?}",
            since
                .iter()
                .map(|env| env.payload.kind())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            stack
                .handler
                .comments
                .list_for_task(task)
                .await
                .unwrap()
                .len(),
            comments_before
        );

        let mut ack_v2 = new_evidence(
            EvidenceKind::DocumentReadAck,
            RuleScope::Task { id: task },
            Some(&doc_ref),
        );
        ack_v2.doc_version = Some("2".into());
        record_evidence(&stack, ack_v2).await;
        start(&stack, task)
            .await
            .expect("a current ack must satisfy latest");
    }
}

// ── can_start agrees with the gate ──────────────────────────────────────────────
//
// `can_start` exists to answer "may I start this task". Before the gate was
// wired into it, it read only relation blockers, so a task held back by a
// `required` rule came back `ready: true` and the very next `set_status`
// returned `409 rule_blocked`. For an autonomous agent that is the worst kind
// of answer: the one question the tool exists to answer, answered wrongly.

fn impact_check_rule() -> NewRule {
    new_rule(
        "auth-impact-check",
        RuleScope::Tenant,
        RuleTrigger::TaskBeforeStart,
        Requirement::ImpactCheck {
            target: "auth-module".into(),
            required_fields: vec!["risk_level".into()],
        },
        RuleMode::Required,
        true,
    )
}

async fn start(
    stack: &Stack,
    task: TaskId,
) -> Result<Vec<daruma_events::EventEnvelope>, CoreError> {
    stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::InProgress,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
}

#[tokio::test]
async fn can_start_reports_the_rule_that_blocks_the_transition() {
    let stack = stack().await;
    install(&stack, impact_check_rule()).await;
    let task = create_task(&stack, "Touch auth").await;

    let readiness = stack.can_start(task).await;

    assert!(
        !readiness.ready,
        "unsatisfied required rule must not be ready"
    );
    assert!(
        readiness.blockers.is_empty(),
        "a rule is not a task blocker: {:?}",
        readiness.blockers
    );
    assert_eq!(
        readiness
            .rule_blockers
            .iter()
            .map(|r| r.rule_key.as_str())
            .collect::<Vec<_>>(),
        vec!["auth-impact-check"],
        "the blocking rule must be named, not just counted: {readiness:?}"
    );
    assert_eq!(readiness.reason, "blocked_by_1_rule(s)");
}

/// The invariant the whole change exists for: whatever `can_start` says is
/// ready must actually survive the gate. Checked in both directions on the same
/// task, so a `can_start` that consults a *different* input than the real
/// transition fails here rather than in production.
#[tokio::test]
async fn can_start_ready_implies_the_transition_passes_the_gate() {
    let stack = stack().await;
    install(&stack, impact_check_rule()).await;
    let task = create_task(&stack, "Touch auth").await;

    // Not ready → the transition must indeed be refused.
    assert!(!stack.can_start(task).await.ready);
    let err = start(&stack, task)
        .await
        .expect_err("rule must block start");
    assert!(is_blocked(&err, "auth-impact-check message"), "got: {err}");

    // Satisfy the requirement the same way a real caller would.
    let mut evidence = new_evidence(
        EvidenceKind::ImpactAssessment,
        RuleScope::Task { id: task },
        Some("auth-module"),
    );
    evidence.payload = serde_json::json!({"risk_level": "low"});
    record_evidence(&stack, evidence).await;

    // Ready → the transition must now succeed. If `can_start` built its gate
    // input differently from the real path, one of these two would disagree.
    let readiness = stack.can_start(task).await;
    assert!(readiness.ready, "evidence must unblock: {readiness:?}");
    assert!(readiness.rule_blockers.is_empty());
    assert_eq!(readiness.reason, "ready");

    start(&stack, task)
        .await
        .expect("ready must mean startable");
    assert_eq!(
        stack.handler.tasks.get(task).await.unwrap().unwrap().status,
        Status::InProgress
    );
}

/// A `recommendation` warns but does not block, so it must never move `ready` —
/// otherwise `can_start` acquires the mirror-image defect: refusing a
/// transition that in fact succeeds.
#[tokio::test]
async fn recommendation_rules_warn_without_making_can_start_unready() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "auth-impact-check",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeStart,
            Requirement::ImpactCheck {
                target: "auth-module".into(),
                required_fields: vec!["risk_level".into()],
            },
            RuleMode::Recommendation,
            true,
        ),
    )
    .await;
    let task = create_task(&stack, "Touch auth").await;

    let readiness = stack.can_start(task).await;
    assert!(
        readiness.ready,
        "a recommendation must not block: {readiness:?}"
    );
    assert!(readiness.rule_blockers.is_empty());
    assert_eq!(
        readiness
            .rule_warnings
            .iter()
            .map(|r| r.rule_key.as_str())
            .collect::<Vec<_>>(),
        vec!["auth-impact-check"],
        "the advisory rule must still be visible: {readiness:?}"
    );

    start(&stack, task)
        .await
        .expect("recommendation must not block");
}

/// The dry run must see the task's REAL current status: a rule conditioned on
/// `status_from` has to match (or not match) identically on both paths. This is
/// the first thing a hand-built `GateCheck` would get wrong.
#[tokio::test]
async fn can_start_honours_a_rule_conditioned_on_the_status_being_left() {
    let stack = stack().await;
    let mut rule = impact_check_rule();
    // The task below sits in `inbox`, so a rule scoped to leaving `todo` must
    // not fire — for `can_start` exactly as for the transition itself.
    rule.condition = Some(Condition {
        status_from: Some(vec![Status::Todo]),
        status_to: None,
        title_prefix: None,
    });
    install(&stack, rule).await;
    let task = create_task(&stack, "Touch auth").await;
    assert_eq!(
        stack.handler.tasks.get(task).await.unwrap().unwrap().status,
        Status::Inbox,
        "precondition: the rule's status_from must not match"
    );

    let readiness = stack.can_start(task).await;
    assert!(
        readiness.ready,
        "condition does not match, so nothing blocks: {readiness:?}"
    );
    start(&stack, task)
        .await
        .expect("and the transition agrees");
}

/// A task already `in_progress`: the real `set_status` is a no-op that emits no
/// events and therefore passes no gate, so `can_start` must not invent blockers.
#[tokio::test]
async fn already_in_progress_is_ready_because_the_transition_is_a_no_op() {
    let stack = stack().await;
    let task = create_task(&stack, "Touch auth").await;
    start(&stack, task).await.expect("first start");

    // Install the blocking rule only now, so it would fire on a real start.
    install(&stack, impact_check_rule()).await;

    let readiness = stack.can_start(task).await;
    assert!(
        readiness.ready,
        "no-op transition is not blocked: {readiness:?}"
    );
    assert!(readiness.rule_blockers.is_empty());
    start(&stack, task)
        .await
        .expect("no-op start must still succeed");
}

// ── Evidence reach (a wide record must not be a global off-switch) ─────────────

/// The defect this cap exists for, end to end: one `evidence_submit` at tenant
/// scope used to clear "task needs acceptance criteria" for every task in the
/// tenant, forever — a global off-switch with a single audit record, wearing the
/// costume of proof.
#[tokio::test]
async fn tenant_wide_acceptance_criteria_cannot_unlock_every_task() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "acceptance-criteria",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeStart,
            Requirement::AcceptanceCriteriaRequired,
            RuleMode::Required,
            true,
        ),
    )
    .await;
    let task = create_task(&stack, "Ship it").await;

    // The shortcut is accepted — evidence is an immutable audit fact and the
    // engine does not police what a caller chooses to assert — but it is inert:
    // a tenant-wide claim reaches nothing, so the rule stays in force.
    //
    // Enforcing on submission instead was tried and reverted: the matcher falls
    // back to the innermost scope when the chain lacks the kind's level, so any
    // width check on submission makes some legitimate rule unsatisfiable (a
    // `run.before_complete` check carries only `[Tenant]`).
    record_evidence(
        &stack,
        new_evidence(
            EvidenceKind::AcceptanceCriteriaDefined,
            RuleScope::Tenant,
            None,
        ),
    )
    .await;

    // The rule is still in force.
    assert!(!stack.can_start(task).await.ready);

    // Recorded where it belongs, it unlocks that task and only that task.
    record_evidence(
        &stack,
        new_evidence(
            EvidenceKind::AcceptanceCriteriaDefined,
            RuleScope::Task { id: task },
            None,
        ),
    )
    .await;
    assert!(stack.can_start(task).await.ready);

    let other = create_task(&stack, "Something else").await;
    assert!(
        !stack.can_start(other).await.ready,
        "unlocking one task must not unlock the next"
    );
}

/// Knowledge-shaped evidence keeps its inheritance: capping reach per kind must
/// not degenerate into "no inheritance at all", which was the deliberate design.
#[tokio::test]
async fn a_document_read_ack_still_reaches_tenant_wide() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "read-architecture-md",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeStart,
            Requirement::ReadArtifact {
                doc_ref: "architecture.md".into(),
                min_version: "latest".into(),
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;
    record_evidence(
        &stack,
        new_evidence(
            EvidenceKind::DocumentReadAck,
            RuleScope::Tenant,
            Some("architecture.md"),
        ),
    )
    .await;

    // Two different tasks, one acknowledgement: reading the document once
    // legitimately covers both.
    for title in ["First", "Second"] {
        let task = create_task(&stack, title).await;
        assert!(
            stack.can_start(task).await.ready,
            "{title}: a tenant-wide read ack must still inherit downwards"
        );
    }
}

// ── Blocked errors carry a machine-readable unblock hint ─────────────────────
//
// A blocked transition used to return only the human rule message
// (`rule_blocked: Запусти /grill-with-docs`), so an agent could not tell which
// evidence kind, target and scope would lift the block — and a custom rule
// message hides even the requirement type. The error now ends with
// ` | unblock: <compact JSON array>`, one hint per blocking rule.

/// Parse the `unblock` suffix off a `rule_blocked` error. Panics when the
/// suffix is missing or is not valid JSON — that is the regression guard:
/// a bare human phrase again must fail these tests. Split on the LAST
/// occurrence: the rule `message` is free operator text and may itself
/// contain the ` | unblock: ` separator.
fn unblock_hints(err: &CoreError) -> Vec<serde_json::Value> {
    let msg = err.to_string();
    let (_, suffix) = msg.rsplit_once(" | unblock: ").unwrap_or_else(|| {
        panic!("blocked error must carry a machine-readable unblock hint, got: {msg}")
    });
    serde_json::from_str(suffix)
        .unwrap_or_else(|e| panic!("unblock suffix must be valid JSON ({e}): {suffix}"))
}

#[tokio::test]
async fn creation_hint_excludes_the_entity_that_does_not_exist_yet() {
    let stack = stack().await;
    let project = ProjectId::new();
    install(
        &stack,
        new_rule(
            "plan-decision",
            RuleScope::Tenant,
            RuleTrigger::PlanCreated,
            Requirement::DecisionRecord {
                required_fields: vec![],
            },
            RuleMode::Required,
            false,
        ),
    )
    .await;

    let err = stack
        .handler
        .handle(
            Command::CreatePlan {
                plan: NewPlan::new("Blocked plan", project, Actor::user()),
                external_ref: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("required plan.created rule must block creation");
    let hints = unblock_hints(&err);

    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0]["evidence"]["kind"], "decision_record");
    assert_eq!(
        hints[0]["evidence"]["scope"],
        serde_json::to_value(RuleScope::Project { id: project }).unwrap(),
        "the not-yet-persisted plan id must not be suggested as evidence scope"
    );
}

#[tokio::test]
async fn self_only_creation_requirement_reports_that_it_cannot_be_satisfied() {
    for (override_allowed, expected_note) in [
        (
            true,
            "unsatisfiable before creation; requires override",
        ),
        (
            false,
            "unsatisfiable before creation and this rule forbids override; the rule must be relaxed or disabled",
        ),
    ] {
        let stack = stack().await;
        let project = ProjectId::new();
        install(
            &stack,
            new_rule(
                "plan-owner",
                RuleScope::Tenant,
                RuleTrigger::PlanCreated,
                Requirement::OwnerRequired,
                RuleMode::Required,
                override_allowed,
            ),
        )
        .await;

        let err = stack
            .handler
            .handle(
                Command::CreatePlan {
                    plan: NewPlan::new("Blocked plan", project, Actor::user()),
                    external_ref: None,
                },
                Actor::user(),
            )
            .await
            .expect_err("self-only plan.created rule must block creation");
        let hints = unblock_hints(&err);
        let hint = &hints[0];

        assert_eq!(hint["reach"], "self_only");
        assert_eq!(hint["note"], expected_note);
        assert!(
            hint["evidence"].get("scope").is_none(),
            "no existing scope can satisfy self-only evidence before creation: {hint}"
        );
    }
}

/// `MaterializePlan` stages the plan AND its tasks: on the new tasks'
/// `task.created` check the plan is as phantom as the task itself. A hint
/// naming the staged plan would be rejected by `daruma_evidence_submit`
/// ("plan not found") and, even if recorded, a retry mints a fresh plan id —
/// so the existing ancestor inside the kind's reach is hinted instead, and
/// evidence recorded there really lets the retry through.
#[tokio::test]
async fn new_plan_task_created_hint_skips_the_staged_plan() {
    let stack = stack().await;
    // A persisted project: the hint must name something evidence can bind to.
    let envs = stack
        .handler
        .handle(
            Command::CreateProject {
                title: "Rules".into(),
                description: None,
            },
            Actor::user(),
        )
        .await
        .unwrap();
    let Event::ProjectCreated { project } = &envs[0].payload else {
        panic!("expected ProjectCreated, got {:?}", envs[0].payload);
    };
    let project = project.id;
    install(
        &stack,
        new_rule(
            "task-decision",
            RuleScope::Tenant,
            RuleTrigger::TaskCreated,
            Requirement::DecisionRecord {
                required_fields: vec![],
            },
            RuleMode::Required,
            false,
        ),
    )
    .await;
    let command = || Command::MaterializePlan {
        plan: NewPlan::new("Fresh plan", project, Actor::user()),
        tasks: vec![daruma_domain::NewTask::new("First step")],
        plan_id: None,
    };

    let err = stack
        .handler
        .handle(command(), Actor::user())
        .await
        .expect_err("required task.created rule must block the new plan's tasks");
    let hints = unblock_hints(&err);
    assert_eq!(hints.len(), 1);
    let project_scope = serde_json::to_value(RuleScope::Project { id: project }).unwrap();
    assert_eq!(
        hints[0]["evidence"]["scope"], project_scope,
        "the staged plan must not be suggested as evidence scope: {}",
        hints[0]
    );
    assert!(hints[0].get("note").is_none(), "{}", hints[0]);

    // The hint is ready to use: evidence at the hinted scope unblocks the retry.
    let scope: RuleScope = serde_json::from_value(project_scope).unwrap();
    record_evidence(
        &stack,
        new_evidence(EvidenceKind::DecisionRecord, scope, None),
    )
    .await;
    stack
        .handler
        .handle(command(), Actor::user())
        .await
        .expect("evidence at the hinted scope must satisfy the rule");
}

/// A staged child plan under a persisted parent: the nearest EXISTING plan in
/// reach is the parent, and plan-reach evidence there satisfies the retry.
#[tokio::test]
async fn staged_child_plan_hint_falls_back_to_the_persisted_parent() {
    let stack = stack().await;
    let project = ProjectId::new();
    let parent = create_plan(&stack, project).await;
    install(
        &stack,
        new_rule(
            "task-impact",
            RuleScope::Tenant,
            RuleTrigger::TaskCreated,
            Requirement::ImpactCheck {
                target: "api".into(),
                required_fields: vec![],
            },
            RuleMode::Required,
            false,
        ),
    )
    .await;
    let command = || Command::MaterializePlan {
        plan: NewPlan {
            parent_plan_id: Some(parent),
            ..NewPlan::new("Child", project, Actor::user())
        },
        tasks: vec![daruma_domain::NewTask::new("Child step")],
        plan_id: None,
    };

    let err = stack
        .handler
        .handle(command(), Actor::user())
        .await
        .expect_err("required task.created rule must block the child plan's tasks");
    let hints = unblock_hints(&err);
    assert_eq!(hints.len(), 1);
    assert_eq!(
        hints[0]["evidence"]["scope"],
        serde_json::to_value(RuleScope::Plan { id: parent }).unwrap(),
        "the persisted parent, not the staged child, is the hinted scope: {}",
        hints[0]
    );

    record_evidence(
        &stack,
        new_evidence(
            EvidenceKind::ImpactAssessment,
            RuleScope::Plan { id: parent },
            Some("api"),
        ),
    )
    .await;
    stack
        .handler
        .handle(command(), Actor::user())
        .await
        .expect("evidence at the persisted parent must satisfy the rule");
}

/// Plan-reach evidence for a brand-new top-level plan: the only scopes in
/// reach are the staged plan and task, so no scope can work before creation.
/// The hint says so instead of naming the phantom plan.
#[tokio::test]
async fn new_plan_plan_reach_hint_reports_it_cannot_be_satisfied() {
    let stack = stack().await;
    let project = ProjectId::new();
    install(
        &stack,
        new_rule(
            "task-impact",
            RuleScope::Tenant,
            RuleTrigger::TaskCreated,
            Requirement::ImpactCheck {
                target: "api".into(),
                required_fields: vec![],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;

    let err = stack
        .handler
        .handle(
            Command::MaterializePlan {
                plan: NewPlan::new("Fresh plan", project, Actor::user()),
                tasks: vec![daruma_domain::NewTask::new("First step")],
                plan_id: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("required task.created rule must block the new plan's tasks");
    let hints = unblock_hints(&err);
    assert_eq!(hints.len(), 1);
    assert!(
        hints[0]["evidence"].get("scope").is_none(),
        "no persisted scope is in plan reach: {}",
        hints[0]
    );
    assert_eq!(
        hints[0]["note"],
        "unsatisfiable before creation; requires override"
    );
}

/// Appending to an already persisted plan is unaffected: that plan exists, so
/// it stays the hinted scope.
#[tokio::test]
async fn existing_plan_task_created_hint_keeps_the_plan() {
    let stack = stack().await;
    let project = ProjectId::new();
    let plan = create_plan(&stack, project).await;
    install(
        &stack,
        new_rule(
            "task-impact",
            RuleScope::Tenant,
            RuleTrigger::TaskCreated,
            Requirement::ImpactCheck {
                target: "api".into(),
                required_fields: vec![],
            },
            RuleMode::Required,
            false,
        ),
    )
    .await;

    let err = stack
        .handler
        .handle(
            Command::MaterializePlan {
                plan: NewPlan::new("Plan", project, Actor::user()),
                tasks: vec![daruma_domain::NewTask::new("Appended")],
                plan_id: Some(plan),
            },
            Actor::user(),
        )
        .await
        .expect_err("required task.created rule must block the appended task");
    let hints = unblock_hints(&err);
    assert_eq!(hints.len(), 1);
    assert_eq!(
        hints[0]["evidence"]["scope"],
        serde_json::to_value(RuleScope::Plan { id: plan }).unwrap(),
        "{}",
        hints[0]
    );
}

#[tokio::test]
async fn document_read_hint_keeps_innermost_scope_and_exposes_tenant_reach() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "read-architecture-md",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeStart,
            Requirement::ReadArtifact {
                doc_ref: "architecture.md".into(),
                min_version: "latest".into(),
            },
            RuleMode::Required,
            false,
        ),
    )
    .await;
    let task = create_task(&stack, "Implement architecture").await;

    let err = stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::InProgress,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("missing document read acknowledgement must block");
    let hints = unblock_hints(&err);
    let hint = &hints[0];

    assert_eq!(hint["reach"], "tenant");
    assert_eq!(
        hint["evidence"]["scope"],
        serde_json::to_value(RuleScope::Task { id: task }).unwrap(),
        "the actionable default stays innermost even when wider reuse is valid"
    );
}

#[tokio::test]
async fn unblock_suffix_is_never_added_to_allowed_or_warning_results() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Recommendation,
            true,
        ),
    )
    .await;

    let task = create_task(&stack, "Warned task").await;
    let warning = stack
        .handler
        .handle_with_warnings(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect("recommendation must proceed");
    assert_eq!(warning.warnings.len(), 1);
    assert!(!warning.warnings[0].message.contains(" | unblock: "));

    let satisfied = create_task(&stack, "Allowed task").await;
    record_evidence(
        &stack,
        new_evidence(
            EvidenceKind::CompletionNote,
            RuleScope::Task { id: satisfied },
            None,
        ),
    )
    .await;
    let allowed = stack
        .handler
        .handle_with_warnings(
            Command::SetStatus {
                id: satisfied,
                status: Status::Done,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect("satisfied requirement must be allowed");
    assert!(allowed.warnings.is_empty());
}

#[tokio::test]
async fn blocked_details_keep_outcomes_beside_unblock_hints() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Required,
            false,
        ),
    )
    .await;
    install(
        &stack,
        new_rule(
            "risk-advisory",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::RiskCheck {
                target: "release".into(),
                required_fields: vec![],
            },
            RuleMode::Recommendation,
            false,
        ),
    )
    .await;
    let task = create_task(&stack, "Blocked task").await;
    let check = GateCheck {
        trigger: TriggerEvent::TaskBeforeComplete,
        project_id: None,
        task_id: Some(task),
        plan_id: None,
        run_id: None,
        document_id: None,
        handoff_id: None,
        status_from: Some(Status::Inbox),
        status_to: Some(Status::Done),
        plan_status_from: None,
        plan_status_to: None,
        task_title: None,
        pending_plan_ids: vec![],
        pending_plans: vec![],
        pending_evidence: None,
        pending_statuses: vec![],
    };

    let GateDecision::Blocked { details, .. } = stack
        .gate
        .check(&Actor::user(), &check, &GateOverride::default())
        .await
        .expect("gate check")
    else {
        panic!("required rule must block");
    };
    let outcomes = details["outcomes"].as_array().expect("outcomes array");
    let unblock = details["unblock"].as_array().expect("unblock array");

    assert_eq!(outcomes.len(), 2, "blocked outcome plus recommendation");
    assert_eq!(unblock.len(), 1, "only blocked outcomes get hints");
    for (outcome, hint) in outcomes.iter().zip(unblock) {
        assert_eq!(outcome["decision"], "blocked");
        assert_eq!(outcome["rule_key"], hint["rule_key"]);
    }
    assert_eq!(outcomes[1]["decision"], "warning");
}

/// The live case: a custom-message `impact_check` rule blocks
/// plan draft→active; the error must name the rule, the requirement type, the
/// satisfying evidence kind and target, and the plan scope — not project or
/// tenant, which `impact_assessment` does not reach.
#[tokio::test]
async fn blocked_error_tells_the_agent_which_evidence_unblocks_it() {
    let stack = stack().await;
    let project = ProjectId::new();
    install(
        &stack,
        new_rule(
            "grill-with-docs",
            RuleScope::Tenant,
            RuleTrigger::PlanBeforeApprove,
            Requirement::ImpactCheck {
                target: "release".into(),
                required_fields: vec![],
            },
            RuleMode::Required,
            false,
        ),
    )
    .await;

    let plan = create_plan(&stack, project).await;
    let approve = || {
        stack.handler.handle(
            Command::SetPlanStatus {
                plan_id: plan,
                status: PlanStatus::Active,
                force: false,
                override_reason: None,
            },
            Actor::user(),
        )
    };
    let err = approve().await.expect_err("unsatisfied rule must block");

    let msg = err.to_string();
    assert!(
        msg.starts_with("conflict: rule_blocked: "),
        "code and prefix must not change: {msg}"
    );
    assert!(
        msg.contains("grill-with-docs message"),
        "the human rule message stays visible: {msg}"
    );

    let hints = unblock_hints(&err);
    assert_eq!(hints.len(), 1, "one blocking rule → one hint: {hints:?}");
    let hint = &hints[0];
    assert_eq!(hint["rule_key"], "grill-with-docs");
    assert_eq!(hint["requirement_type"], "impact_check");
    // The `evidence` object mirrors the `daruma_evidence_submit` argument
    // shape (`{kind, scope, target?}`), so the hint pastes into the call
    // without renaming a single field.
    assert_eq!(hint["evidence"]["kind"], "impact_assessment");
    assert_eq!(hint["evidence"]["target"], "release");
    assert_eq!(
        hint["evidence"]["scope"],
        serde_json::to_value(RuleScope::Plan { id: plan }).unwrap(),
        "impact_assessment reaches the plan, not project/tenant"
    );
    assert_eq!(hint["reach"], "plan", "the hint exposes the kind's ceiling");

    // The hint is actionable, not just well-formed: evidence recorded exactly
    // as told lifts the block.
    record_evidence(
        &stack,
        new_evidence(
            EvidenceKind::ImpactAssessment,
            RuleScope::Plan { id: plan },
            Some("release"),
        ),
    )
    .await;
    approve()
        .await
        .expect("evidence recorded per the hint must unblock the approve");
}

/// Several rules blocking the same transition must ALL appear in the hint
/// list, not just the first. Also pins the self-only/fallback scope: a
/// task-triggered check has no project/plan in its chain, so both hints point
/// at the task itself.
#[tokio::test]
async fn blocked_error_lists_every_blocking_rule_not_just_the_first() {
    let stack = stack().await;
    install(
        &stack,
        new_rule(
            "completion-note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Required,
            false,
        ),
    )
    .await;
    install(
        &stack,
        new_rule(
            "risk-check",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::RiskCheck {
                target: "deploy".into(),
                required_fields: vec![],
            },
            RuleMode::Required,
            false,
        ),
    )
    .await;

    let task = create_task(&stack, "Ship it").await;
    let err = stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::Done,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("both required rules must block");

    let hints = unblock_hints(&err);
    assert_eq!(
        hints.len(),
        2,
        "every blocking rule gets a hint, not just the first: {hints:?}"
    );
    let by_key: std::collections::HashMap<&str, &serde_json::Value> = hints
        .iter()
        .map(|h| (h["rule_key"].as_str().unwrap(), h))
        .collect();
    let note = by_key["completion-note"];
    assert_eq!(note["requirement_type"], "completion_note");
    assert_eq!(note["evidence"]["kind"], "completion_note");
    assert!(
        note["evidence"].get("target").is_none(),
        "a targetless requirement must not invent a target: {note}"
    );
    let risk = by_key["risk-check"];
    assert_eq!(risk["requirement_type"], "risk_check");
    assert_eq!(risk["evidence"]["kind"], "risk_check_completed");
    assert_eq!(risk["evidence"]["target"], "deploy");
    let task_scope = serde_json::to_value(RuleScope::Task { id: task }).unwrap();
    for hint in &hints {
        assert_eq!(
            hint["evidence"]["scope"], task_scope,
            "no plan/project in the chain → scope falls back inwards to the task"
        );
    }
}

#[tokio::test]
async fn advisory_metrics_cover_opportunities_without_counting_readiness_probes() {
    for scenario in ["warning", "satisfied", "condition_miss", "off", "blocked"] {
        let stack = stack().await;
        let requirement = Requirement::ImpactCheck {
            target: "auth".into(),
            required_fields: vec![],
        };
        let mut rule = new_rule(
            "advisory-metric",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeStart,
            requirement.clone(),
            RuleMode::Recommendation,
            true,
        );
        if scenario == "off" {
            rule.mode = RuleMode::Off;
        }
        if scenario == "condition_miss" {
            rule.condition = Some(Condition {
                status_from: Some(vec![Status::Todo]),
                status_to: None,
                title_prefix: None,
            });
        }
        let installed = install(&stack, rule).await;
        let task = create_task(&stack, scenario).await;
        if scenario == "satisfied" {
            record_evidence(
                &stack,
                new_evidence(
                    EvidenceKind::ImpactAssessment,
                    RuleScope::Task { id: task },
                    Some("auth"),
                ),
            )
            .await;
        }
        if scenario == "blocked" {
            install(
                &stack,
                new_rule(
                    "block",
                    RuleScope::Tenant,
                    RuleTrigger::TaskBeforeStart,
                    requirement,
                    RuleMode::Required,
                    false,
                ),
            )
            .await;
        }
        let before = stack.handler.store.latest_seq().await.unwrap();
        stack.can_start(task).await;
        assert_eq!(
            stack.handler.store.latest_seq().await.unwrap(),
            before,
            "readiness must not write metrics"
        );
        let result = stack
            .handler
            .handle(
                Command::SetStatus {
                    id: task,
                    status: Status::InProgress,
                    force: false,
                    override_reason: None,
                    comment: None,
                },
                Actor::user(),
            )
            .await;
        assert_eq!(result.is_err(), scenario == "blocked", "{scenario}");
        let events = stack.handler.store.load_since(before, 100).await.unwrap();
        let metrics: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.payload {
                Event::OperationalMetricRecorded { metric }
                    if metric.name == "rule.advisory_evaluated" =>
                {
                    Some(metric)
                }
                _ => None,
            })
            .collect();
        assert_eq!(metrics.len(), usize::from(scenario != "off"), "{scenario}");
        if let Some(metric) = metrics.first() {
            assert_eq!(metric.attrs["rule_id"], serde_json::json!(installed.id));
            assert_eq!(
                metric.attrs["rule_revision"],
                serde_json::json!(installed.updated_at)
            );
            assert_eq!(metric.attrs["task_id"], serde_json::json!(task));
            assert_eq!(
                metric.attrs["triggered"],
                scenario == "warning" || scenario == "blocked"
            );
        }
    }
}

#[tokio::test]
async fn independent_test_attestation_binds_task_revision_and_authenticated_verifier() {
    let stack = stack().await;
    let task = create_task(&stack, "Pinned test verification").await;
    let other_task = create_task(&stack, "Other task").await;
    let executor = daruma_shared::AgentId::new();
    let verifier = daruma_shared::AgentId::new();
    let revision = "a".repeat(40);
    let target = format!("test-verification:{revision}");
    install(
        &stack,
        new_rule(
            "independent-tests",
            RuleScope::Task { id: task },
            RuleTrigger::TaskBeforeComplete,
            Requirement::IndependentTestVerification {
                executor_id: executor,
                source_revision: revision.clone(),
            },
            RuleMode::Required,
            false,
        ),
    )
    .await;
    let complete = || Command::SetStatus {
        id: task,
        status: Status::Done,
        force: false,
        override_reason: None,
        comment: None,
    };
    for (scope_task, proof_target, passed, authenticated) in [
        (task, target.clone(), serde_json::json!(true), executor),
        (
            other_task,
            target.clone(),
            serde_json::json!(true),
            verifier,
        ),
        (
            task,
            "test-verification:stale".into(),
            serde_json::json!(true),
            verifier,
        ),
        (task, target.clone(), serde_json::json!(false), verifier),
        (task, target.clone(), serde_json::json!("true"), verifier),
    ] {
        let mut evidence = new_evidence(
            EvidenceKind::ArtifactCreated,
            RuleScope::Task { id: scope_task },
            Some(&proof_target),
        );
        evidence.payload = serde_json::json!({ "passed": passed, "actor_id": verifier, "attested_by_verifier": verifier });
        let outcome = stack
            .handler
            .handle_authenticated_with_warnings(
                Command::RecordEvidence { evidence },
                Actor::Agent {
                    id: verifier,
                    name: "forged envelope".into(),
                    client: None,
                },
                authenticated,
                false,
            )
            .await
            .unwrap();
        let Event::EvidenceRecorded { evidence } = &outcome.events[0].payload else {
            panic!("missing evidence")
        };
        assert_eq!(evidence.actor.id, Some(authenticated));
        let error = stack
            .handler
            .handle(complete(), Actor::user())
            .await
            .unwrap_err();
        assert!(is_blocked(&error, "independent-tests"), "{error}");
    }
    let mut proof = new_evidence(
        EvidenceKind::ArtifactCreated,
        RuleScope::Task { id: task },
        Some(&target),
    );
    proof.payload = serde_json::json!({ "passed": true });
    // A legacy/offline actor claim cannot masquerade as authenticated provenance.
    stack
        .handler
        .handle(
            Command::RecordEvidence {
                evidence: proof.clone(),
            },
            Actor::Agent {
                id: verifier,
                name: "unverified".into(),
                client: None,
            },
        )
        .await
        .unwrap();
    assert!(stack
        .handler
        .handle(complete(), Actor::user())
        .await
        .is_err());
    let recorded = stack
        .handler
        .handle_authenticated_with_warnings(
            Command::RecordEvidence {
                evidence: proof.clone(),
            },
            Actor::user(),
            verifier,
            false,
        )
        .await
        .unwrap();
    let Event::EvidenceRecorded { evidence } = &recorded.events[0].payload else {
        panic!("missing evidence")
    };
    assert_eq!(evidence.trust_level, "self_reported");
    let err = stack
        .handler
        .handle(complete(), Actor::user())
        .await
        .unwrap_err();
    assert!(is_blocked(&err, "independent-tests"), "{err}");

    let mut attested = evidence.clone();
    attested.id = daruma_shared::EvidenceId::new();
    attested.trust_level = "locally_attested".into();
    assert_eq!(attested.actor.id, Some(verifier));
    assert_eq!(attested.authenticated_actor_id, Some(verifier));
    let record = |evidence| {
        daruma_events::EventEnvelope::new(Actor::user(), Event::EvidenceRecorded { evidence })
    };
    stack
        .evidence
        .apply_event(&record(attested.clone()))
        .await
        .unwrap();
    assert!(stack
        .evidence
        .has_independent_test_verification(task, executor, &revision)
        .await
        .unwrap());
    let mut retracted = proof;
    retracted.supersedes = Some(attested.id);
    retracted.payload = serde_json::json!({ "passed": false });
    let outcome = stack
        .handler
        .handle_authenticated_with_warnings(
            Command::RecordEvidence {
                evidence: retracted,
            },
            Actor::user(),
            verifier,
            false,
        )
        .await
        .unwrap();
    assert!(outcome.events.iter().any(|e| matches!(e.payload, Event::EvidenceSuperseded { evidence_id, .. } if evidence_id == attested.id)));
    let err = stack
        .handler
        .handle(complete(), Actor::user())
        .await
        .unwrap_err();
    assert!(is_blocked(&err, "independent-tests"), "{err}");

    attested.id = daruma_shared::EvidenceId::new();
    attested.trust_level = "server_verified".into();
    stack.evidence.apply_event(&record(attested)).await.unwrap();
    stack
        .handler
        .handle(complete(), Actor::user())
        .await
        .unwrap();
}

/// Evidence keeps the token's actor *kind* and pins only the principal id: a
/// human token stays `User { id }` (so the cabinet can name the person) and a
/// forged agent envelope id is replaced, never trusted.
#[tokio::test]
async fn evidence_actor_keeps_token_kind_and_pins_authenticated_principal() {
    let stack = stack().await;
    let task = create_task(&stack, "Actor kind").await;
    let principal = daruma_shared::AgentId::new();
    let forged = daruma_shared::AgentId::new();

    let evidence = new_evidence(
        EvidenceKind::CompletionNote,
        RuleScope::Task { id: task },
        None,
    );
    let outcome = stack
        .handler
        .handle_authenticated_with_warnings(
            Command::RecordEvidence { evidence },
            Actor::User {
                id: Some(forged),
                name: Some("owner@example.com".into()),
                client: None,
            },
            principal,
            false,
        )
        .await
        .unwrap();
    let recorded = outcome
        .events
        .iter()
        .find_map(|e| match &e.payload {
            Event::EvidenceRecorded { evidence } => Some(evidence.clone()),
            _ => None,
        })
        .expect("evidence recorded");
    assert_eq!(recorded.actor.kind, "user");
    assert_eq!(recorded.actor.id, Some(principal));
    assert_eq!(recorded.actor.name.as_deref(), Some("owner@example.com"));
    assert_eq!(recorded.authenticated_actor_id, Some(principal));

    let evidence = new_evidence(
        EvidenceKind::CompletionNote,
        RuleScope::Task { id: task },
        None,
    );
    let outcome = stack
        .handler
        .handle_authenticated_with_warnings(
            Command::RecordEvidence { evidence },
            Actor::Agent {
                id: forged,
                name: "bot".into(),
                client: None,
            },
            principal,
            false,
        )
        .await
        .unwrap();
    let recorded = outcome
        .events
        .iter()
        .find_map(|e| match &e.payload {
            Event::EvidenceRecorded { evidence } => Some(evidence.clone()),
            _ => None,
        })
        .expect("evidence recorded");
    assert_eq!(recorded.actor.kind, "agent");
    assert_eq!(recorded.actor.id, Some(principal));
}

/// `document_linked`: satisfied only by a bound, non-archived document — no
/// evidence row involved, and the unblock hint says there is nothing to submit.
/// The rule is project-scoped and targeted by `title_prefix`: task transitions
/// carry only the task id, so this also pins that the gate resolves the task's
/// project into the scope chain and leaves sibling tasks alone.
#[tokio::test]
async fn document_linked_requires_a_live_bound_document() {
    let stack = stack().await;
    let envs = stack
        .handler
        .handle(
            Command::CreateProject {
                title: "P".into(),
                description: None,
            },
            Actor::user(),
        )
        .await
        .unwrap();
    let project_id = match &envs[0].payload {
        Event::ProjectCreated { project } => project.id,
        other => panic!("expected ProjectCreated, got {other:?}"),
    };
    let mut rule = new_rule(
        "audit-report",
        RuleScope::Project { id: project_id },
        RuleTrigger::TaskBeforeComplete,
        Requirement::DocumentLinked,
        RuleMode::Required,
        true,
    );
    rule.condition = Some(Condition {
        title_prefix: Some(vec!["[Audit]".into()]),
        ..Default::default()
    });
    install(&stack, rule).await;
    let mut task_ids = Vec::new();
    for title in ["[Audit] usage", "Regular work"] {
        let mut new_task = daruma_domain::NewTask::new(title);
        new_task.project_id = Some(project_id);
        let envs = stack
            .handler
            .handle(Command::CreateTask { task: new_task }, Actor::user())
            .await
            .unwrap();
        task_ids.push(match &envs[0].payload {
            Event::TaskCreated { task } => task.id.unwrap(),
            other => panic!("expected TaskCreated, got {other:?}"),
        });
    }
    let (task, regular) = (task_ids[0], task_ids[1]);
    stack
        .handler
        .handle(
            Command::SetStatus {
                id: regular,
                status: Status::Done,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect("title_prefix leaves non-audit tasks of the project alone");
    let done = || Command::SetStatus {
        id: task,
        status: Status::Done,
        force: false,
        override_reason: None,
        comment: None,
    };
    let create_doc = || Command::CreateDocument {
        new_doc: daruma_domain::NewDocument {
            id: None,
            project_id,
            kind: daruma_domain::DocumentKind::Interview,
            title: "report".into(),
            content: None,
            status: None,
            task_id: Some(task),
            trigger_kind: None,
            consumer: None,
        },
    };

    let err = stack
        .handler
        .handle(done(), Actor::user())
        .await
        .expect_err("no document → blocked");
    assert!(is_blocked(&err, "audit-report"), "got: {err}");
    let hints = unblock_hints(&err);
    assert_eq!(hints[0]["requirement_type"], "document_linked");
    assert!(hints[0].get("evidence").is_none(), "{hints:?}");

    // An archived document does not count.
    let envs = stack
        .handler
        .handle(create_doc(), Actor::user())
        .await
        .unwrap();
    let archived = match &envs[0].payload {
        Event::DocumentCreated { document } => document.id,
        other => panic!("expected DocumentCreated, got {other:?}"),
    };
    stack
        .handler
        .handle(
            Command::ArchiveDocument {
                document_id: archived,
            },
            Actor::user(),
        )
        .await
        .unwrap();
    let err = stack
        .handler
        .handle(done(), Actor::user())
        .await
        .expect_err("archived document → still blocked");
    assert!(is_blocked(&err, "audit-report"), "got: {err}");

    stack
        .handler
        .handle(create_doc(), Actor::user())
        .await
        .unwrap();
    stack
        .handler
        .handle(done(), Actor::user())
        .await
        .expect("live bound document satisfies the rule");
}

// ── Plan membership must gate direct task transitions ───────────────────────
//
// AUD/ATT regression: a plan-scoped rule must fire for a *member* task even
// when the transition is a direct `SetStatus` whose event carries no
// `plan_id`. The engine resolves every plan the task belongs to from
// `plan_tasks` (spec §1.2 «Носитель task-переходов», §2); before that the
// rule was silently skipped while the same requirement blocked at
// `RuleScope::Project`.
#[tokio::test]
async fn plan_scoped_rule_blocks_task_start_via_direct_set_status() {
    let stack = stack().await;
    let project = ProjectId::new();
    let plan = create_plan(&stack, project).await;
    install(
        &stack,
        new_rule(
            "plan-auth-impact-check",
            RuleScope::Plan { id: plan },
            RuleTrigger::TaskBeforeStart,
            Requirement::ImpactCheck {
                target: "auth-module".into(),
                required_fields: vec!["risk_level".into()],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;

    let task = create_task(&stack, "Touch auth").await;
    stack
        .handler
        .handle(
            Command::BulkAttachToPlan {
                plan_id: plan,
                task_ids: vec![task],
            },
            Actor::user(),
        )
        .await
        .expect("attach task to plan");

    // Direct transition — does NOT go through plan-materialize machinery.
    let err = stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::InProgress,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("plan-scoped rule must still block a direct task transition");
    assert!(
        is_blocked(&err, "plan-auth-impact-check message"),
        "got: {err}"
    );
    assert_eq!(
        stack.handler.tasks.get(task).await.unwrap().unwrap().status,
        Status::Inbox,
        "blocked before persist — task unchanged"
    );
}

// ── Plan-scope carrier: ancestry, pending memberships, runs ─────────────────────

fn design_read_rule(rule_key: &str, scope: RuleScope, trigger: RuleTrigger) -> NewRule {
    new_rule(
        rule_key,
        scope,
        trigger,
        Requirement::ReadArtifact {
            doc_ref: "design.md".into(),
            min_version: "1".into(),
        },
        RuleMode::Required,
        false,
    )
}

fn design_read_ack(scope: RuleScope) -> NewEvidence {
    let mut ack = new_evidence(EvidenceKind::DocumentReadAck, scope, Some("design.md"));
    ack.doc_version = Some("1".into());
    ack
}

async fn create_child_plan(stack: &Stack, project: ProjectId, parent: PlanId) -> PlanId {
    let plan = NewPlan {
        parent_plan_id: Some(parent),
        ..NewPlan::new("Child", project, Actor::user())
    };
    let envs = stack
        .handler
        .handle(
            Command::CreatePlan {
                plan,
                external_ref: None,
            },
            Actor::user(),
        )
        .await
        .expect("create child plan");
    match &envs[0].payload {
        Event::PlanCreated { plan } => plan.id,
        other => panic!("expected PlanCreated, got {other:?}"),
    }
}

async fn attach(stack: &Stack, plan: PlanId, task: TaskId) {
    stack
        .handler
        .handle(
            Command::BulkAttachToPlan {
                plan_id: plan,
                task_ids: vec![task],
            },
            Actor::user(),
        )
        .await
        .expect("attach task to plan");
}

async fn set_in_progress(stack: &Stack, task: TaskId, force: bool) -> daruma_shared::Result<()> {
    stack
        .handler
        .handle(
            Command::SetStatus {
                id: task,
                status: Status::InProgress,
                force,
                override_reason: force.then(|| "try to force past the rule".into()),
                comment: None,
            },
            Actor::user(),
        )
        .await
        .map(|_| ())
}

/// Review Q6: `MaterializePlan` stages PlanCreated + TaskCreated +
/// PlanTaskAdded in one batch. Nothing is persisted when the gate runs, so the
/// new task's membership and the new plan's parent must come from the batch
/// itself — otherwise an ancestor `task.created` rule is silently skipped.
#[tokio::test]
async fn pending_materialization_inherits_ancestor_task_created_rule_atomically() {
    let stack = stack().await;
    let project = ProjectId::new();
    let parent = create_plan(&stack, project).await;
    install(
        &stack,
        design_read_rule(
            "ancestor-task-create",
            RuleScope::Plan { id: parent },
            RuleTrigger::TaskCreated,
        ),
    )
    .await;
    let task = TaskId::new();
    let command = || Command::MaterializePlan {
        plan: NewPlan {
            parent_plan_id: Some(parent),
            ..NewPlan::new("Child", project, Actor::user())
        },
        tasks: vec![daruma_domain::NewTask {
            id: Some(task),
            ..daruma_domain::NewTask::new("New member")
        }],
        plan_id: None,
    };
    let before_seq = stack.handler.store.latest_seq().await.unwrap();
    let err = stack
        .handler
        .handle(command(), Actor::user())
        .await
        .expect_err("pending membership must carry the ancestor task.created rule");
    assert!(is_blocked(&err, "ancestor-task-create"), "got: {err}");
    // Only the RuleFired audit trail may land; the mutation itself must not.
    assert!(stack.handler.tasks.get(task).await.unwrap().is_none());
    let plans = stack.handler.plans.as_ref().unwrap();
    assert!(plans.list_plans_for_task(task).await.unwrap().is_empty());
    let after: Vec<_> = stack
        .handler
        .store
        .load_since(before_seq, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|env| env.payload.kind())
        .collect();
    assert!(
        after.iter().all(|kind| *kind == "rule_fired"),
        "blocked materialization persisted: {after:?}"
    );

    // Evidence at the ancestor plan satisfies the inherited requirement.
    record_evidence(&stack, design_read_ack(RuleScope::Plan { id: parent })).await;
    let events = stack
        .handler
        .handle(command(), Actor::user())
        .await
        .unwrap();
    let child = events
        .iter()
        .find_map(|e| match &e.payload {
            Event::PlanCreated { plan } => Some(plan.id),
            _ => None,
        })
        .unwrap();
    assert_eq!(plans.list_plans_for_task(task).await.unwrap(), vec![child]);
}

/// Appending to an already persisted plan is also a pending membership.
#[tokio::test]
async fn materialize_into_existing_plan_respects_its_task_created_rule() {
    let stack = stack().await;
    let project = ProjectId::new();
    let plan = create_plan(&stack, project).await;
    install(
        &stack,
        design_read_rule(
            "plan-task-create",
            RuleScope::Plan { id: plan },
            RuleTrigger::TaskCreated,
        ),
    )
    .await;
    let task = TaskId::new();
    let err = stack
        .handler
        .handle(
            Command::MaterializePlan {
                plan: NewPlan::new("Plan", project, Actor::user()),
                tasks: vec![daruma_domain::NewTask {
                    id: Some(task),
                    ..daruma_domain::NewTask::new("Appended")
                }],
                plan_id: Some(plan),
            },
            Actor::user(),
        )
        .await
        .expect_err("plan task.created rule must gate tasks appended to it");
    assert!(is_blocked(&err, "plan-task-create"), "got: {err}");
    assert!(stack.handler.tasks.get(task).await.unwrap().is_none());
}

/// A new child plan inherits its parent's `plan.created` rule (pending plan
/// ancestry, not only persisted ancestry).
#[tokio::test]
async fn child_plan_creation_inherits_parent_plan_created_rule() {
    let stack = stack().await;
    let project = ProjectId::new();
    let parent = create_plan(&stack, project).await;
    install(
        &stack,
        design_read_rule(
            "parent-plan-create",
            RuleScope::Plan { id: parent },
            RuleTrigger::PlanCreated,
        ),
    )
    .await;
    let err = stack
        .handler
        .handle(
            Command::CreatePlan {
                plan: NewPlan {
                    parent_plan_id: Some(parent),
                    ..NewPlan::new("Child", project, Actor::user())
                },
                external_ref: None,
            },
            Actor::user(),
        )
        .await
        .expect_err("child plan creation must see the parent's rule");
    assert!(is_blocked(&err, "parent-plan-create"), "got: {err}");
}

/// Direct start of a task in a child plan sees the rule on the parent plan;
/// non-overridable means force + reason does not pass, and nothing persists.
#[tokio::test]
async fn direct_start_inherits_parent_plan_rule() {
    let stack = stack().await;
    let project = ProjectId::new();
    let parent = create_plan(&stack, project).await;
    let child = create_child_plan(&stack, project, parent).await;
    install(
        &stack,
        design_read_rule(
            "parent-start-read",
            RuleScope::Plan { id: parent },
            RuleTrigger::TaskBeforeStart,
        ),
    )
    .await;
    let task = create_task(&stack, "Child member").await;
    attach(&stack, child, task).await;

    let err = set_in_progress(&stack, task, true)
        .await
        .expect_err("non-overridable parent plan rule must reach the child's member");
    assert!(is_blocked(&err, "parent-start-read"), "got: {err}");
    assert_eq!(
        stack.handler.tasks.get(task).await.unwrap().unwrap().status,
        Status::Inbox
    );
    assert!(stack
        .handler
        .comments
        .list_for_task(task)
        .await
        .unwrap()
        .is_empty());

    record_evidence(&stack, design_read_ack(RuleScope::Task { id: task })).await;
    set_in_progress(&stack, task, false)
        .await
        .expect("current read ack satisfies the inherited rule");
}

/// Spec §2: a plan-level `off` may weaken an inherited rule whose parent
/// allows override. The member task must not be blocked through a second,
/// plan-less chain that resurrects the weakened rule.
#[tokio::test]
async fn plan_level_off_weakens_an_overridable_tenant_rule_for_members() {
    let stack = stack().await;
    let project = ProjectId::new();
    let plan = create_plan(&stack, project).await;
    let mut tenant = design_read_rule(
        "shared-read",
        RuleScope::Tenant,
        RuleTrigger::TaskBeforeStart,
    );
    tenant.override_allowed = true;
    install(&stack, tenant).await;
    let mut off = design_read_rule(
        "shared-read",
        RuleScope::Plan { id: plan },
        RuleTrigger::TaskBeforeStart,
    );
    off.mode = RuleMode::Off;
    install(&stack, off).await;

    let member = create_task(&stack, "Member").await;
    attach(&stack, plan, member).await;
    let outsider = create_task(&stack, "Outsider").await;

    set_in_progress(&stack, member, false)
        .await
        .expect("plan off weakens the overridable tenant rule");
    let err = set_in_progress(&stack, outsider, false)
        .await
        .expect_err("a task outside the plan still sees the tenant rule");
    assert!(is_blocked(&err, "shared-read"), "got: {err}");
}

async fn create_project(stack: &Stack) -> ProjectId {
    let envs = stack
        .handler
        .handle(
            Command::CreateProject {
                title: "P".into(),
                description: None,
            },
            Actor::user(),
        )
        .await
        .expect("create project");
    match &envs[0].payload {
        Event::ProjectCreated { project } => project.id,
        other => panic!("expected ProjectCreated, got {other:?}"),
    }
}

async fn create_project_task(stack: &Stack, project: ProjectId, title: &str) -> TaskId {
    let mut new_task = daruma_domain::NewTask::new(title);
    new_task.project_id = Some(project);
    let envs = stack
        .handler
        .handle(Command::CreateTask { task: new_task }, Actor::user())
        .await
        .expect("create project task");
    match &envs[0].payload {
        Event::TaskCreated { task } => task.id.unwrap(),
        other => panic!("expected TaskCreated, got {other:?}"),
    }
}

/// Spec §2.3, `required → recommendation`: a plan-level weakening of an
/// overridable *project* requirement replaces it for members — they get the
/// plan's warning, not the parent's block. Regression for the 5d63496 union,
/// where a plan-less chain kept the stale project requirement next to the
/// plan override. Tasks of the same project outside the plan still block.
#[tokio::test]
async fn plan_recommendation_weakens_an_overridable_project_requirement_for_members() {
    let stack = stack().await;
    let project = create_project(&stack).await;
    let plan = create_plan(&stack, project).await;
    let mut parent = design_read_rule(
        "project-read",
        RuleScope::Project { id: project },
        RuleTrigger::TaskBeforeStart,
    );
    parent.override_allowed = true;
    install(&stack, parent).await;
    let mut weakened = design_read_rule(
        "project-read",
        RuleScope::Plan { id: plan },
        RuleTrigger::TaskBeforeStart,
    );
    weakened.mode = RuleMode::Recommendation;
    install(&stack, weakened).await;

    let member = create_project_task(&stack, project, "Member").await;
    attach(&stack, plan, member).await;
    let outsider = create_project_task(&stack, project, "Outsider").await;

    let outcome = stack
        .handler
        .handle_with_warnings(
            Command::SetStatus {
                id: member,
                status: Status::InProgress,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect("plan recommendation replaces the overridable project requirement");
    let codes: Vec<&str> = outcome.warnings.iter().map(|w| w.code.as_str()).collect();
    assert_eq!(
        codes,
        ["rule_warning:project-read"],
        "one plan-level warning"
    );
    assert_eq!(
        stack
            .handler
            .tasks
            .get(member)
            .await
            .unwrap()
            .unwrap()
            .status,
        Status::InProgress
    );

    let err = set_in_progress(&stack, outsider, false)
        .await
        .expect_err("a project task outside the plan still sees the requirement");
    assert!(is_blocked(&err, "project-read"), "got: {err}");
}

/// Spec §2.3: weakening is only honoured when the parent allows override. A
/// plan-level `off` under a non-overridable project requirement is ignored, so
/// the member stays blocked by the parent rule.
#[tokio::test]
async fn plan_weakening_is_ignored_when_the_parent_requirement_forbids_override() {
    let stack = stack().await;
    let project = create_project(&stack).await;
    let plan = create_plan(&stack, project).await;
    install(
        &stack,
        design_read_rule(
            "locked-read",
            RuleScope::Project { id: project },
            RuleTrigger::TaskBeforeStart,
        ),
    )
    .await;
    let mut off = design_read_rule(
        "locked-read",
        RuleScope::Plan { id: plan },
        RuleTrigger::TaskBeforeStart,
    );
    off.mode = RuleMode::Off;
    install(&stack, off).await;

    let member = create_project_task(&stack, project, "Member").await;
    attach(&stack, plan, member).await;

    let err = set_in_progress(&stack, member, false)
        .await
        .expect_err("a non-overridable parent requirement survives plan weakening");
    assert!(is_blocked(&err, "locked-read"), "got: {err}");
}

/// The plan level of a chain is the plan ancestry: a weakening on a parent
/// plan drops the overridable parent requirement for members of a child plan.
#[tokio::test]
async fn parent_plan_weakening_drops_the_requirement_for_child_plan_members() {
    let stack = stack().await;
    let project = create_project(&stack).await;
    let parent_plan = create_plan(&stack, project).await;
    let child_plan = create_child_plan(&stack, project, parent_plan).await;
    let mut parent = design_read_rule(
        "inherited-read",
        RuleScope::Project { id: project },
        RuleTrigger::TaskBeforeStart,
    );
    parent.override_allowed = true;
    install(&stack, parent).await;
    let mut off = design_read_rule(
        "inherited-read",
        RuleScope::Plan { id: parent_plan },
        RuleTrigger::TaskBeforeStart,
    );
    off.mode = RuleMode::Off;
    install(&stack, off).await;

    let member = create_project_task(&stack, project, "Child member").await;
    attach(&stack, child_plan, member).await;

    set_in_progress(&stack, member, false)
        .await
        .expect("parent-plan weakening reaches child-plan members");
}

/// Each membership is its own chain: evidence on a sibling plan cannot
/// satisfy another plan's rule; evidence on the rule's own plan can.
#[tokio::test]
async fn sibling_plan_evidence_does_not_satisfy_another_plans_rule() {
    let stack = stack().await;
    let project = ProjectId::new();
    let guarded = create_plan(&stack, project).await;
    let sibling = create_plan(&stack, project).await;
    install(
        &stack,
        design_read_rule(
            "guarded-read",
            RuleScope::Plan { id: guarded },
            RuleTrigger::TaskBeforeStart,
        ),
    )
    .await;
    let task = create_task(&stack, "Shared member").await;
    attach(&stack, guarded, task).await;
    attach(&stack, sibling, task).await;

    record_evidence(&stack, design_read_ack(RuleScope::Plan { id: sibling })).await;
    let err = set_in_progress(&stack, task, false)
        .await
        .expect_err("sibling evidence must not satisfy the guarded plan");
    assert!(is_blocked(&err, "guarded-read"), "got: {err}");

    record_evidence(&stack, design_read_ack(RuleScope::Plan { id: guarded })).await;
    set_in_progress(&stack, task, false)
        .await
        .expect("evidence on the rule's own plan satisfies it");
}

/// Spec §1.3 satisfaction walks run→task→plan: evidence recorded at the plan
/// counts for a member's direct transition even when the rule itself is
/// project-scoped. Regression for 5d63496, where the evidence check got the
/// plan-less chain and a Plan-reach `impact_assessment` cut it down to the
/// task alone. A task of the same project outside the plan still blocks.
#[tokio::test]
async fn plan_scope_evidence_satisfies_a_project_rule_for_direct_member_start() {
    let stack = stack().await;
    let project = create_project(&stack).await;
    let plan = create_plan(&stack, project).await;
    let mut rule = impact_check_rule();
    rule.scope = RuleScope::Project { id: project };
    install(&stack, rule).await;

    let member = create_project_task(&stack, project, "Member").await;
    attach(&stack, plan, member).await;
    let outsider = create_project_task(&stack, project, "Outsider").await;

    let err = set_in_progress(&stack, member, false)
        .await
        .expect_err("no evidence yet");
    assert!(is_blocked(&err, "auth-impact-check"), "got: {err}");

    let mut evidence = new_evidence(
        EvidenceKind::ImpactAssessment,
        RuleScope::Plan { id: plan },
        Some("auth-module"),
    );
    evidence.payload = serde_json::json!({"risk_level": "low"});
    record_evidence(&stack, evidence).await;

    set_in_progress(&stack, member, false)
        .await
        .expect("plan-scope evidence satisfies the member's direct start");
    let err = set_in_progress(&stack, outsider, false)
        .await
        .expect_err("plan evidence must not reach a task outside the plan");
    assert!(is_blocked(&err, "auth-impact-check"), "got: {err}");
}

/// `RunCompleted` carries only the run id; the gate resolves the run's plan
/// (and its ancestors) so a plan-scoped `run.before_complete` rule applies.
#[tokio::test]
async fn run_completion_inherits_the_run_plan_rule() {
    let stack = stack().await;
    let project = ProjectId::new();
    let parent = create_plan(&stack, project).await;
    let child = create_child_plan(&stack, project, parent).await;
    install(
        &stack,
        design_read_rule(
            "run-complete-read",
            RuleScope::Plan { id: parent },
            RuleTrigger::RunBeforeComplete,
        ),
    )
    .await;
    stack
        .handler
        .handle(
            Command::SetPlanStatus {
                plan_id: child,
                status: PlanStatus::Active,
                force: false,
                override_reason: None,
            },
            Actor::user(),
        )
        .await
        .expect("activate child plan");
    let envs = stack
        .handler
        .handle(
            Command::StartRun {
                plan_id: child,
                agent_id: AgentId::new(),
                parent_run_id: None,
            },
            Actor::user(),
        )
        .await
        .expect("start run");
    let run_id = envs
        .iter()
        .find_map(|e| match &e.payload {
            Event::RunStarted { run } => Some(run.id),
            _ => None,
        })
        .unwrap();
    let err = stack
        .handler
        .handle(Command::CompleteRun { run_id }, Actor::user())
        .await
        .expect_err("run completion must see the run plan's ancestry");
    assert!(is_blocked(&err, "run-complete-read"), "got: {err}");
}

/// Legacy compatibility (review Q3): a parent id with no plan row ends the
/// ancestry walk (it is still queried as a scope, though rule creation refuses
/// it as a target), so rules on the known chain keep applying; nothing errors.
#[tokio::test]
async fn ghost_parent_keeps_the_known_chain_without_failing() {
    let stack = stack().await;
    let project = ProjectId::new();
    let ghost = PlanId::new();
    let child = create_child_plan(&stack, project, ghost).await;
    install(
        &stack,
        design_read_rule(
            "ghost-read",
            RuleScope::Plan { id: child },
            RuleTrigger::TaskBeforeStart,
        ),
    )
    .await;
    let task = create_task(&stack, "Orphan member").await;
    attach(&stack, child, task).await;
    let err = set_in_progress(&stack, task, false)
        .await
        .expect_err("the child's rule applies despite the ghost parent");
    assert!(is_blocked(&err, "ghost-read"), "got: {err}");
}

/// A cyclic staged ancestry fails closed instead of looping or truncating.
#[tokio::test]
async fn cyclic_plan_ancestry_fails_closed() {
    let stack = stack().await;
    let a = PlanId::new();
    let b = PlanId::new();
    let mut check = GateCheck {
        trigger: TriggerEvent::PlanCreated,
        project_id: None,
        task_id: None,
        plan_id: Some(a),
        run_id: None,
        document_id: None,
        handoff_id: None,
        status_from: None,
        status_to: None,
        plan_status_from: None,
        plan_status_to: None,
        task_title: None,
        pending_plan_ids: vec![],
        pending_plans: vec![],
        pending_evidence: None,
        pending_statuses: vec![],
    };
    check.pending_plans = vec![(a, Some(b)), (b, Some(a))];
    let err = stack
        .gate
        .check(&Actor::user(), &check, &GateOverride::default())
        .await
        .expect_err("cycle must not resolve");
    assert!(
        err.to_string().contains("cyclic plan scope ancestry"),
        "got: {err}"
    );
}

// ── ADR-0015: wip_limit on task.before_start ──────────────────────────────

fn wip_rule(scope: RuleScope, max_in_progress: u8, mode: RuleMode) -> NewRule {
    new_rule(
        "wip-ceiling",
        scope,
        RuleTrigger::TaskBeforeStart,
        Requirement::WipLimit { max_in_progress },
        mode,
        true,
    )
}

/// The ceiling counts the rule's project, never the starting task itself and
/// never another project; the block names the occupant, carries no evidence
/// to submit, and a freed slot or an explicit override lets the start through.
#[tokio::test]
async fn wip_limit_blocks_a_second_start_in_the_project_and_names_the_occupant() {
    let stack = stack().await;
    let project = create_project(&stack).await;
    let other_project = create_project(&stack).await;
    install(
        &stack,
        wip_rule(RuleScope::Project { id: project }, 1, RuleMode::Required),
    )
    .await;
    let first = create_project_task(&stack, project, "first").await;
    let second = create_project_task(&stack, project, "second").await;
    let elsewhere = create_project_task(&stack, other_project, "elsewhere").await;

    set_in_progress(&stack, first, false)
        .await
        .expect("an empty project has a free slot");
    set_in_progress(&stack, elsewhere, false)
        .await
        .expect("another project's tasks do not count");

    let err = set_in_progress(&stack, second, false)
        .await
        .expect_err("second start in the project exceeds the ceiling");
    assert!(is_blocked(&err, "wip-ceiling"), "got: {err}");
    let hints = unblock_hints(&err);
    assert_eq!(hints[0]["requirement_type"], "wip_limit", "{hints:?}");
    assert_eq!(hints[0]["max_in_progress"], 1);
    assert_eq!(
        hints[0]["in_progress_task_ids"],
        serde_json::json!([first]),
        "the occupant is named, the other project's task is not: {hints:?}"
    );
    assert!(hints[0].get("evidence").is_none(), "{hints:?}");
    assert!(
        hints[0]["reason"].as_str().unwrap().contains("1 of 1"),
        "{hints:?}"
    );
    assert!(
        !stack.can_start(second).await.ready,
        "can_start agrees with the gate"
    );

    // An explicit override passes an overridable ceiling.
    set_in_progress(&stack, second, true)
        .await
        .expect("force + override_reason passes an overridable wip_limit");

    // Freeing the slots lets a fresh task start without override.
    for task in [first, second] {
        stack
            .handler
            .handle(
                Command::SetStatus {
                    id: task,
                    status: Status::Done,
                    force: false,
                    override_reason: None,
                    comment: None,
                },
                Actor::user(),
            )
            .await
            .unwrap();
    }
    let third = create_project_task(&stack, project, "third").await;
    set_in_progress(&stack, third, false)
        .await
        .expect("finished tasks free their slots");
}

/// Phase A of the ADR pilot: `recommendation` warns with the occupants and the
/// start proceeds.
#[tokio::test]
async fn wip_limit_recommendation_warns_with_the_occupants_and_proceeds() {
    let stack = stack().await;
    let project = create_project(&stack).await;
    install(
        &stack,
        wip_rule(
            RuleScope::Project { id: project },
            1,
            RuleMode::Recommendation,
        ),
    )
    .await;
    let first = create_project_task(&stack, project, "first").await;
    let second = create_project_task(&stack, project, "second").await;
    set_in_progress(&stack, first, false).await.unwrap();

    let outcome = stack
        .handler
        .handle_with_warnings(
            Command::SetStatus {
                id: second,
                status: Status::InProgress,
                force: false,
                override_reason: None,
                comment: None,
            },
            Actor::user(),
        )
        .await
        .expect("recommendation must not block");
    assert_eq!(outcome.warnings.len(), 1);
    assert_eq!(outcome.warnings[0].code, "rule_warning:wip-ceiling");
    assert_eq!(
        outcome.warnings[0].details["in_progress_task_ids"],
        serde_json::json!([first])
    );
    assert_eq!(
        stack
            .handler
            .tasks
            .get(second)
            .await
            .unwrap()
            .unwrap()
            .status,
        Status::InProgress
    );
}

/// The batch counts, not only the projection: one `BulkSetStatus` starting two
/// tasks under a ceiling of one is blocked even though nothing is persisted
/// `in_progress` yet; a ceiling of two lets the same batch through.
#[tokio::test]
async fn wip_limit_counts_tasks_started_by_the_same_batch() {
    let stack = stack().await;
    let project = create_project(&stack).await;
    let rule = install(
        &stack,
        wip_rule(RuleScope::Project { id: project }, 1, RuleMode::Required),
    )
    .await;
    let a = create_project_task(&stack, project, "a").await;
    let b = create_project_task(&stack, project, "b").await;
    let bulk = || Command::BulkSetStatus {
        ids: vec![a, b],
        status: Status::InProgress,
    };
    let err = stack
        .handler
        .handle(bulk(), Actor::user())
        .await
        .expect_err("two starts in one batch exceed a ceiling of one");
    assert!(is_blocked(&err, "wip-ceiling"), "got: {err}");
    for task in [a, b] {
        assert_ne!(
            stack.handler.tasks.get(task).await.unwrap().unwrap().status,
            Status::InProgress,
            "a blocked batch persists nothing"
        );
    }

    stack
        .handler
        .handle(
            Command::UpdateRule {
                id: rule.id,
                patch: daruma_domain::RulePatch {
                    requirement: Some(Requirement::WipLimit { max_in_progress: 2 }),
                    ..Default::default()
                },
            },
            Actor::user(),
        )
        .await
        .unwrap();
    stack
        .handler
        .handle(bulk(), Actor::user())
        .await
        .expect("two starts fit a ceiling of two");
}

/// Plan scope counts plan members only (a direct start resolves the task's
/// plan memberships); project tasks outside the plan neither count nor are
/// limited.
#[tokio::test]
async fn wip_limit_on_a_plan_counts_its_members_only() {
    let stack = stack().await;
    let project = create_project(&stack).await;
    let plan = create_plan(&stack, project).await;
    install(
        &stack,
        wip_rule(RuleScope::Plan { id: plan }, 1, RuleMode::Required),
    )
    .await;
    let member_a = create_project_task(&stack, project, "member a").await;
    let member_b = create_project_task(&stack, project, "member b").await;
    let outsider = create_project_task(&stack, project, "outsider").await;
    attach(&stack, plan, member_a).await;
    attach(&stack, plan, member_b).await;

    set_in_progress(&stack, outsider, false)
        .await
        .expect("a non-member is outside the plan rule");
    set_in_progress(&stack, member_a, false)
        .await
        .expect("the outsider does not take a plan slot");
    let err = set_in_progress(&stack, member_b, false)
        .await
        .expect_err("second member start exceeds the plan ceiling");
    assert_eq!(
        unblock_hints(&err)[0]["in_progress_task_ids"],
        serde_json::json!([member_a])
    );
}

/// A ceiling only means something on a start and on a multi-task scope; the
/// core rejects every other placement on create and on update.
#[tokio::test]
async fn wip_limit_placement_is_validated_on_create_and_update() {
    let stack = stack().await;
    let task = create_task(&stack, "t").await;
    let cases = [
        wip_rule(RuleScope::Task { id: task }, 1, RuleMode::Required),
        wip_rule(RuleScope::Tenant, 0, RuleMode::Required),
        new_rule(
            "wip-ceiling",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::WipLimit { max_in_progress: 1 },
            RuleMode::Required,
            true,
        ),
    ];
    for rule in cases {
        let err = stack
            .handler
            .handle(Command::CreateRule { rule }, Actor::user())
            .await
            .expect_err("invalid wip_limit placement");
        assert!(
            matches!(err, CoreError::Validation(_)) && err.to_string().contains("wip_limit"),
            "got: {err}"
        );
    }

    let complete_rule = install(
        &stack,
        new_rule(
            "note",
            RuleScope::Tenant,
            RuleTrigger::TaskBeforeComplete,
            Requirement::CompletionNote {
                required_fields: vec![],
            },
            RuleMode::Required,
            true,
        ),
    )
    .await;
    let err = stack
        .handler
        .handle(
            Command::UpdateRule {
                id: complete_rule.id,
                patch: daruma_domain::RulePatch {
                    requirement: Some(Requirement::WipLimit { max_in_progress: 1 }),
                    ..Default::default()
                },
            },
            Actor::user(),
        )
        .await
        .expect_err("a before_complete rule cannot become a wip_limit");
    assert!(matches!(err, CoreError::Validation(_)), "got: {err}");
}

// ── ADR-0018: every clause code has a counterexample ────────────────────────

/// The counterexample corpus of the rule-engine policy pack (ADR-0018), one
/// row per `Requirement` type. Base input: a task about to start with nothing
/// recorded for it and one other task already in progress — it starts. The
/// single mutation is one `required` tenant rule of the row's type; the
/// verdict must then be `blocked` on exactly that type. The comment on each
/// row says why the violation is realistic.
fn counterexamples() -> Vec<Requirement> {
    vec![
        // Spec §5 example 1: work begins without reading the architecture doc.
        Requirement::ReadArtifact {
            doc_ref: "docs/ARCHITECTURE.md".into(),
            min_version: "latest".into(),
        },
        // A promised artifact (e.g. a migration) that nobody recorded.
        Requirement::CreateArtifact {
            artifact_kind: "migration".into(),
        },
        // Spec §5 example 2: an auth change started without an impact check.
        Requirement::ImpactCheck {
            target: "auth-module".into(),
            required_fields: vec![],
        },
        // An architectural choice made in chat, never recorded.
        Requirement::DecisionRecord {
            required_fields: vec![],
        },
        // Spec §5 example 3: a transition with no who/when/why note.
        Requirement::CompletionNote {
            required_fields: vec![],
        },
        // An orphan task nobody owns.
        Requirement::OwnerRequired,
        // `task.no_acceptance_criteria` audit finding: no done criterion.
        Requirement::AcceptanceCriteriaRequired,
        // An executor vouching for its own tests (no independent attestation).
        Requirement::IndependentTestVerification {
            executor_id: AgentId::new(),
            source_revision: "a".repeat(40),
        },
        // Work on a task with no spec document bound to it.
        Requirement::DocumentLinked,
        // A risky change started without a risk assessment.
        Requirement::RiskCheck {
            target: "billing".into(),
            required_fields: vec![],
        },
        // ADR-0015: a second start while the only WIP slot is taken.
        Requirement::WipLimit { max_in_progress: 1 },
    ]
}

fn start_check(task: TaskId) -> GateCheck {
    GateCheck {
        trigger: TriggerEvent::TaskBeforeStart,
        project_id: None,
        task_id: Some(task),
        plan_id: None,
        run_id: None,
        document_id: None,
        handoff_id: None,
        status_from: Some(Status::Inbox),
        status_to: Some(Status::InProgress),
        plan_status_from: None,
        plan_status_to: None,
        task_title: None,
        pending_plan_ids: vec![],
        pending_plans: vec![],
        pending_evidence: None,
        pending_statuses: vec![],
    }
}

/// ADR-0018 completeness: the corpus covers `Requirement::ALL_TYPES` exactly
/// once each, and every row blocks on its own type while the base input
/// passes. A clause code without a counterexample is not a clause.
#[tokio::test]
async fn every_requirement_type_has_a_counterexample() {
    let rows = counterexamples();
    let mut covered: Vec<&str> = rows.iter().map(Requirement::type_str).collect();
    covered.sort_unstable();
    let mut declared = Requirement::ALL_TYPES.to_vec();
    declared.sort_unstable();
    assert_eq!(covered, declared, "one counterexample per clause code");

    for requirement in rows {
        let code = requirement.type_str();
        let stack = stack().await;
        let occupant = create_task(&stack, "Occupant").await;
        start(&stack, occupant).await.expect("no rules yet");
        let task = create_task(&stack, "Counterexample").await;
        let (check, actor, no_override) =
            (start_check(task), Actor::user(), GateOverride::default());
        let decide = || stack.gate.check(&actor, &check, &no_override);

        let base = decide().await.expect("gate");
        assert!(
            matches!(base, GateDecision::Allowed),
            "{code}: base input must pass, got {base:?}"
        );
        install(
            &stack,
            new_rule(
                code,
                RuleScope::Tenant,
                RuleTrigger::TaskBeforeStart,
                requirement,
                RuleMode::Required,
                true,
            ),
        )
        .await;
        match decide().await.expect("gate") {
            GateDecision::Blocked { details, .. } => {
                assert_eq!(details["requirement"]["type"], code, "{code}: {details}")
            }
            other => panic!("{code}: counterexample must block, got {other:?}"),
        }
    }
}
