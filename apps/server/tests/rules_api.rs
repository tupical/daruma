//! HTTP API tests for lifecycle rules and evidence (docs/LIFECYCLE_RULES_SPEC.md):
//! write/read round-trips through `/v1/rules` and `/v1/evidence`.

mod common;

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use common::{json_get, json_post, TestAppBuilder};
use daruma_core::Command;
use daruma_domain::{
    Actor, ActorRef, EvidenceKind, NewEvidence, NewPlan, NewRule, NewTask, Requirement, RuleMode,
    RuleScope, RuleTrigger,
};
use daruma_events::{Event, EventEnvelope};
use daruma_shared::{EvidenceId, PlanId, ProjectId, RuleId, TaskId};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn json_method(
    app: Router,
    method: Method,
    token: &str,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_owned()))
            .unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn rule_crud_roundtrip() {
    let app = TestAppBuilder::default().build().await;
    let token = app.admin_token.clone();

    // Create (example 3: completion-note at tenant scope).
    let body = json!({
        "rule": {
            "rule_key": "completion-note",
            "title": "Require who/when/why on completion",
            "scope": { "kind": "tenant" },
            "trigger": "task.before_complete",
            "requirement": {
                "type": "completion_note",
                "required_fields": ["actor", "completed_at", "reason"]
            },
            "mode": "required",
            "message": "Задачу нельзя завершить без отметки кто/когда/зачем.",
            "override_allowed": true
        }
    })
    .to_string();
    let (status, created) = json_post(app.router.clone(), &token, "/v1/rules", &body).await;
    assert_eq!(status, StatusCode::OK, "create: {created}");
    assert_eq!(created["success"], json!(true));
    let rule_id = created["data"]["rule"]["id"]
        .as_str()
        .expect("created rule id")
        .to_string();
    assert_eq!(created["data"]["rule"]["mode"], json!("required"));

    // Get by id.
    let (status, got) = json_get(app.router.clone(), &token, &format!("/v1/rules/{rule_id}")).await;
    assert_eq!(status, StatusCode::OK, "get: {got}");
    assert_eq!(got["rule"]["rule_key"], json!("completion-note"));

    // List at tenant scope.
    let (status, list) = json_get(app.router.clone(), &token, "/v1/rules").await;
    assert_eq!(status, StatusCode::OK, "list: {list}");
    assert_eq!(list["rules"].as_array().unwrap().len(), 1);

    // Duplicate rule_key at the same scope is rejected.
    let (status, _) = json_post(app.router.clone(), &token, "/v1/rules", &body).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "duplicate rule_key at one scope must conflict"
    );

    // Patch: weaken to recommendation.
    let patch = json!({ "mode": "recommendation" }).to_string();
    let (status, patched) = json_method(
        app.router.clone(),
        Method::PATCH,
        &token,
        &format!("/v1/rules/{rule_id}"),
        Some(&patch),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch: {patched}");
    assert_eq!(patched["data"]["rule"]["mode"], json!("recommendation"));

    // Delete permanently. The event remains in history, but the active
    // projection no longer returns the rule.
    let (status, deleted) = json_method(
        app.router.clone(),
        Method::DELETE,
        &token,
        &format!("/v1/rules/{rule_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "delete: {deleted}");

    let (status, _) = json_get(app.router.clone(), &token, &format!("/v1/rules/{rule_id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, list) = json_get(app.router.clone(), &token, "/v1/rules").await;
    assert!(list["rules"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn create_rule_validation_rejects_empty_key() {
    let app = TestAppBuilder::default().build().await;
    let token = app.admin_token.clone();
    let body = json!({
        "rule": {
            "rule_key": "",
            "title": "x",
            "scope": { "kind": "tenant" },
            "trigger": "task.before_complete",
            "requirement": { "type": "owner_required" },
            "mode": "required"
        }
    })
    .to_string();
    let (status, _) = json_post(app.router.clone(), &token, "/v1/rules", &body).await;
    assert!(
        status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY,
        "empty rule_key must be rejected, got {status}"
    );
}

async fn seed_scoped_entities(app: &common::TestApp) -> (ProjectId, PlanId, TaskId) {
    let actor = Actor::user();
    let project = app
        .state
        .commands
        .dispatch(
            Command::CreateProject {
                title: "Rule scopes".into(),
                description: None,
            },
            actor.clone(),
        )
        .await
        .unwrap()
        .into_iter()
        .find_map(|env| match env.payload {
            Event::ProjectCreated { project } => Some(project.id),
            _ => None,
        })
        .unwrap();

    let task_id = TaskId::new();
    let mut task = NewTask::new("Scoped task");
    task.id = Some(task_id);
    task.project_id = Some(project);
    app.state
        .commands
        .dispatch(Command::CreateTask { task }, actor.clone())
        .await
        .unwrap();

    let plan = app
        .state
        .commands
        .dispatch(
            Command::CreatePlan {
                plan: NewPlan::new("Scoped plan", project, actor.clone()),
                external_ref: None,
            },
            actor,
        )
        .await
        .unwrap()
        .into_iter()
        .find_map(|env| match env.payload {
            Event::PlanCreated { plan } => Some(plan.id),
            _ => None,
        })
        .unwrap();

    (project, plan, task_id)
}

fn scoped_rule_body(rule_key: &str, kind: &str, id: impl ToString) -> String {
    json!({
        "rule": {
            "rule_key": rule_key,
            "title": "Scoped rule",
            "scope": { "kind": kind, "id": id.to_string() },
            "trigger": "task.before_complete",
            "requirement": { "type": "owner_required" },
            "mode": "required"
        }
    })
    .to_string()
}

#[tokio::test]
async fn create_rule_rejects_missing_scope_targets_with_their_ids() {
    let app = TestAppBuilder::default().build().await;
    let token = app.admin_token.clone();
    let project = ProjectId::new();
    let plan = PlanId::new();
    let task = TaskId::new();
    let missing = [
        (
            "missing-project",
            "project",
            project.as_uuid().to_string(),
            project.to_string(),
        ),
        (
            "missing-plan",
            "plan",
            plan.as_uuid().to_string(),
            plan.to_string(),
        ),
        (
            "missing-task",
            "task",
            task.as_uuid().to_string(),
            task.to_string(),
        ),
    ];

    for (rule_key, kind, wire_id, display_id) in missing {
        let body = scoped_rule_body(rule_key, kind, &wire_id);
        let (status, response) = json_post(app.router.clone(), &token, "/v1/rules", &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{kind}: {response}");
        assert_eq!(response["error"]["code"], "validation");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains(&display_id),
            "{kind} validation must identify {display_id}: {response}"
        );
    }
}

#[tokio::test]
async fn create_rule_accepts_existing_scope_targets() {
    let app = TestAppBuilder::default().build().await;
    let token = app.admin_token.clone();
    let (project, plan, task) = seed_scoped_entities(&app).await;

    for (rule_key, kind, id) in [
        ("existing-project", "project", project.as_uuid().to_string()),
        ("existing-plan", "plan", plan.as_uuid().to_string()),
        ("existing-task", "task", task.as_uuid().to_string()),
    ] {
        let body = scoped_rule_body(rule_key, kind, &id);
        let (status, response) = json_post(app.router.clone(), &token, "/v1/rules", &body).await;
        assert_eq!(status, StatusCode::OK, "{kind}: {response}");
        assert_eq!(response["data"]["rule"]["scope"]["id"], id);
    }
}

#[tokio::test]
async fn get_rule_still_reads_a_legacy_dangling_scope() {
    let app = TestAppBuilder::default().build().await;
    let missing_project = ProjectId::new();
    let rule_id = RuleId::new();
    let rule = NewRule {
        id: Some(rule_id),
        rule_key: "legacy-dangling".into(),
        title: "Legacy dangling rule".into(),
        scope: RuleScope::Project {
            id: missing_project,
        },
        trigger: RuleTrigger::TaskBeforeComplete,
        condition: None,
        requirement: Requirement::OwnerRequired,
        mode: RuleMode::Required,
        message: String::new(),
        override_allowed: false,
        enabled: true,
    }
    .into_rule(daruma_shared::time::now());
    app.state
        .rules
        .apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::RuleCreated { rule },
        ))
        .await
        .unwrap();

    let (status, response) = json_get(
        app.router,
        &app.admin_token,
        &format!("/v1/rules/{rule_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(
        response["rule"]["scope"]["id"],
        missing_project.as_uuid().to_string()
    );
}

fn scoped_evidence_body(kind: &str, id: impl ToString) -> String {
    json!({
        "evidence": {
            "kind": "completion_note",
            "scope": { "kind": kind, "id": id.to_string() },
            "reason": "done"
        }
    })
    .to_string()
}

#[tokio::test]
async fn record_evidence_rejects_missing_scope_targets_with_their_ids() {
    let app = TestAppBuilder::default().build().await;
    let token = app.admin_token.clone();
    let project = ProjectId::new();
    let plan = PlanId::new();
    let task = TaskId::new();

    for (kind, wire_id, display_id) in [
        (
            "project",
            project.as_uuid().to_string(),
            project.to_string(),
        ),
        ("plan", plan.as_uuid().to_string(), plan.to_string()),
        ("task", task.as_uuid().to_string(), task.to_string()),
    ] {
        let body = scoped_evidence_body(kind, wire_id);
        let (status, response) = json_post(app.router.clone(), &token, "/v1/evidence", &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{kind}: {response}");
        assert_eq!(response["error"]["code"], "validation");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains(&display_id),
            "{kind} validation must identify {display_id}: {response}"
        );
    }
}

#[tokio::test]
async fn record_evidence_accepts_existing_scope_targets() {
    let app = TestAppBuilder::default().build().await;
    let token = app.admin_token.clone();
    let (project, plan, task) = seed_scoped_entities(&app).await;

    for (kind, id) in [
        ("project", project.as_uuid().to_string()),
        ("plan", plan.as_uuid().to_string()),
        ("task", task.as_uuid().to_string()),
    ] {
        let body = scoped_evidence_body(kind, &id);
        let (status, response) = json_post(app.router.clone(), &token, "/v1/evidence", &body).await;
        assert_eq!(status, StatusCode::OK, "{kind}: {response}");
        assert_eq!(response["data"]["evidence"]["scope"]["id"], id);
    }
}

#[tokio::test]
async fn get_evidence_still_reads_a_legacy_dangling_scope() {
    let app = TestAppBuilder::default().build().await;
    let missing_project = ProjectId::new();
    let evidence_id = EvidenceId::new();
    let evidence = NewEvidence {
        id: Some(evidence_id),
        kind: EvidenceKind::CompletionNote,
        scope: RuleScope::Project {
            id: missing_project,
        },
        target: None,
        doc_version: None,
        reason: "legacy evidence".into(),
        payload: Value::Null,
        project_id: None,
        plan_id: None,
        task_id: None,
        run_id: None,
        artifact_id: None,
        rule_id: None,
        supersedes: None,
    }
    .into_evidence(
        ActorRef::from_actor(&Actor::user()),
        daruma_shared::time::now(),
    );
    app.state
        .evidence
        .apply_event(&EventEnvelope::new(
            Actor::user(),
            Event::EvidenceRecorded { evidence },
        ))
        .await
        .unwrap();

    let (status, response) = json_get(
        app.router,
        &app.admin_token,
        &format!("/v1/evidence/{evidence_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(
        response["evidence"]["scope"]["id"],
        missing_project.as_uuid().to_string()
    );
}

#[tokio::test]
async fn evidence_identity_is_authenticated_on_dedicated_and_command_routes() {
    let app = TestAppBuilder::default().build().await;
    let forged = daruma_shared::AgentId::new();
    let evidence = json!({
        "kind": "artifact_created", "scope": {"kind": "tenant"},
        "authenticated_actor_id": forged,
        "payload": {"passed": true, "actor_id": forged}
    });
    let (status, response) = json_post(
        app.router.clone(),
        &app.admin_token,
        "/v1/evidence",
        &json!({"evidence": evidence}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(
        response["data"]["evidence"]["actor"]["id"],
        app.admin_agent_id.as_uuid().to_string()
    );
    assert_eq!(
        response["data"]["evidence"]["authenticated_actor_id"],
        app.admin_agent_id.as_uuid().to_string()
    );
    let (status, response) = json_post(
        app.router.clone(),
        &app.admin_token,
        "/v1/commands",
        &json!({
            "command": {"type": "record_evidence", "evidence": evidence},
            "actor": {"kind": "agent", "id": forged, "name": "forged"}
        })
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let recorded = &response["data"][0]["payload"]["evidence"];
    assert_eq!(recorded["actor"]["kind"], "user");
    assert_eq!(
        recorded["actor"]["id"],
        app.admin_agent_id.as_uuid().to_string()
    );
    assert_eq!(
        recorded["authenticated_actor_id"],
        app.admin_agent_id.as_uuid().to_string()
    );
}

#[tokio::test]
async fn claim_and_finish_use_only_task_scoped_session_evidence() {
    use daruma_auth::{Capability, ProjectFilter};
    let app = TestAppBuilder::default().rule_engine_gate().build().await;
    let (project, _, _) = seed_scoped_entities(&app).await;
    let owner = daruma_shared::AgentId::new();
    let task = TaskId::new();
    let empty = TaskId::new();
    let materialize = |id, criteria: Value| {
        json!({
        "command": {"type":"materialize_plan",
            "plan":{"title":"Acceptance", "project_id":project, "owner":{"kind":"user","id":owner},
                "success_criteria":["Plan-wide goal"]},
            "tasks":[{"id":id,"title":"Check output","acceptance_criteria":criteria}]},
        "actor":{"kind":"user","id":owner}
    }).to_string()
    };
    let (s, _) = json_post(
        app.router.clone(),
        &app.admin_token,
        "/v1/commands",
        &materialize(empty, json!([" \t"])),
    )
    .await;
    assert!(!s.is_success());
    assert!(app.state.tasks.get(empty).await.unwrap().is_none());
    let (s, response) = json_post(
        app.router.clone(),
        &app.admin_token,
        "/v1/commands",
        &materialize(task, json!(["Output contains both records"])),
    )
    .await;
    assert!(s.is_success(), "{response}");
    let scope = RuleScope::Task { id: task };
    let rows = app
        .state
        .evidence
        .list_for_scope(&scope, false)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].actor.id, Some(app.admin_agent_id));
    assert_eq!(
        rows[0].payload["criteria"][0],
        "Output contains both records"
    );
    for (key, trigger, requirement) in [
        (
            "criteria",
            "task.before_start",
            json!({"type":"acceptance_criteria_required"}),
        ),
        (
            "owner",
            "task.before_start",
            json!({"type":"owner_required"}),
        ),
        (
            "result",
            "task.before_complete",
            json!({"type":"completion_note","required_fields":["actor","completed_at","result_summary","related_artifacts"]}),
        ),
    ] {
        let (s, r) = json_post(
            app.router.clone(),
            &app.admin_token,
            "/v1/rules",
            &json!({"rule":{"rule_key":key,"title":key,"message":key,"trigger":trigger,
                "scope":{"kind":"task","id":task},"mode":"required","requirement":requirement}})
            .to_string(),
        )
        .await;
        assert!(s.is_success(), "{r}");
    }
    let (s, r) = json_post(
        app.router.clone(),
        &app.admin_token,
        "/v1/claims",
        &json!({"task_id":task,"agent_id":app.admin_agent_id,"ttl_secs":60}).to_string(),
    )
    .await;
    assert!(s.is_success(), "{r}");
    assert_eq!(
        app.state.tasks.get(task).await.unwrap().unwrap().status,
        daruma_domain::Status::Todo
    );
    let (s, r) = json_post(
        app.router.clone(),
        &app.admin_token,
        "/v1/evidence",
        &json!({
            "evidence":{"kind":"owner_assigned","scope":scope,"payload":{"owner":owner}}
        })
        .to_string(),
    )
    .await;
    assert!(s.is_success(), "{r}");
    assert_eq!(
        app.state.tasks.get(task).await.unwrap().unwrap().status,
        daruma_domain::Status::InProgress
    );
    let (limited, _) = common::mint_pat(
        &app.auth_store(),
        [Capability::TaskWrite].into(),
        ProjectFilter::All,
    )
    .await;
    let finish = |summary, artifact| {
        json!({"actor":{"kind":"user","id":owner},
        "command":{"type":"complete_task","id":task,"note":{"result_summary":summary,
            "actor":{"kind":"user","id":owner},"related_artifacts":[artifact]}}})
        .to_string()
    };
    for (token, summary, artifact) in [
        (&limited, "Both records matched", "results.csv"),
        (&app.admin_token, "  ", "results.csv"),
        (&app.admin_token, "Both records matched", " "),
    ] {
        let (s, r) = json_post(
            app.router.clone(),
            token,
            "/v1/commands",
            &finish(summary, artifact),
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT, "{r}");
        if artifact.trim().is_empty() {
            assert!(
                r.to_string()
                    .contains("evidence payload field `related_artifacts` is missing or empty"),
                "{r}"
            );
        }
        assert_eq!(
            app.state
                .evidence
                .list_for_scope(&scope, false)
                .await
                .unwrap()
                .len(),
            2
        );
    }
    // HTTP binds the actor to the token. Exercise the same handler with a legacy anonymous actor.
    let err = app
        .state
        .commands
        .handler()
        .handle_with_session_evidence(
            Command::CompleteTask {
                id: task,
                note: Some(daruma_domain::CompletionNote {
                    result_summary: Some("Both records matched".into()),
                    related_artifacts: vec!["results.csv".into()],
                    ..Default::default()
                }),
            },
            Actor::user(),
            app.admin_agent_id,
            true,
        )
        .await
        .expect_err("anonymous completion must fail the actor requirement");
    assert!(
        err.to_string()
            .contains("evidence payload field `actor` is missing or empty"),
        "{err}"
    );
    let (s, r) = json_post(
        app.router.clone(),
        &app.admin_token,
        "/v1/commands",
        &finish("Both records matched", "results.csv"),
    )
    .await;
    assert!(s.is_success(), "{r}");
    let rows = app
        .state
        .evidence
        .list_for_scope(&scope, false)
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].authenticated_actor_id, Some(app.admin_agent_id));
    assert_eq!(rows[0].payload["actor"]["id"], json!(app.admin_agent_id));
    assert_eq!(rows[0].payload["result_summary"], "Both records matched");
    let (s, r) = json_post(
        app.router.clone(),
        &app.admin_token,
        "/v1/commands",
        &json!({"command":{"type":"set_status","id":task,"status":"in_progress","force":true}})
            .to_string(),
    )
    .await;
    assert!(s.is_success(), "{r}");
    let (s, r) = json_post(
        app.router.clone(),
        &app.admin_token,
        "/v1/commands",
        &finish("", ""),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{r}");
}

#[tokio::test]
async fn existing_work_unit_criteria_apply_only_to_their_task() {
    let app = TestAppBuilder::default().rule_engine_gate().build().await;
    let (_, _, task) = seed_scoped_entities(&app).await;
    let (_, _, other) = seed_scoped_entities(&app).await;
    let (s,r) = json_post(app.router.clone(), &app.admin_token, "/v1/rules",
        &json!({"rule":{"scope":{"kind":"task","id":task},"rule_key":"criteria","title":"Criteria",
            "trigger":"task.before_start","requirement":{"type":"acceptance_criteria_required"},"mode":"required"}}).to_string()).await;
    assert!(s.is_success(), "{r}");
    for (id, criterion, expected) in [
        (other, "Real criterion", StatusCode::CONFLICT),
        (task, " \t", StatusCode::CONFLICT),
        (task, "Compare both records", StatusCode::OK),
    ] {
        let (s,r) = json_post(app.router.clone(), &app.admin_token, "/v1/commands",
            &json!({"command":{"type":"create_work_unit","work_unit":{"task_id":id,"title":"Compare","acceptance":[criterion]}}}).to_string()).await;
        assert!(s.is_success(), "{r}");
        let (s, r) = json_post(
            app.router.clone(),
            &app.admin_token,
            "/v1/commands",
            &json!({"command":{"type":"set_status","id":task,"status":"in_progress"}}).to_string(),
        )
        .await;
        assert_eq!(s, expected, "{r}");
    }
}

const RUNNER_KEY: &str = "0123456789abcdef0123456789abcdef";

async fn attestation_scope(app: &common::TestApp) -> (ProjectId, TaskId, String, Value) {
    use daruma_auth::{Capabilities, Capability, ProjectFilter};
    let (project, plan, task) = seed_scoped_entities(app).await;
    let (token, agent) = common::mint_pat(
        &app.auth_store(),
        Capabilities::from([
            Capability::ProjectRead,
            Capability::ProjectWrite,
            Capability::TaskWrite,
        ]),
        ProjectFilter::Only {
            projects: vec![project],
        },
    )
    .await;
    let session = daruma_shared::AgentSessionId::new();
    sqlx::query("INSERT INTO agent_sessions(id,agent_id,started_at) VALUES(?,?,CURRENT_TIMESTAMP)")
        .bind(session.to_string())
        .bind(agent.to_string())
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO plan_tasks(plan_id,task_id,position) VALUES(?,?,0)")
        .bind(plan.to_string())
        .bind(task.to_string())
        .execute(&app.pool)
        .await
        .unwrap();
    let rev = daruma_storage::finding_dispute::plan_revision(
        &mut *app.pool.acquire().await.unwrap(),
        plan,
    )
    .await
    .unwrap();
    (
        project,
        task,
        token,
        json!({"project_id":project,"plan_id":plan,"task_id":task,"plan_revision":rev,"session_or_run_id":session,"commit_oid":"a".repeat(40)}),
    )
}
async fn write_policy(app: &common::TestApp, project: ProjectId, p: &Value) {
    let (s, body) = json_method(
        app.router.clone(),
        Method::PATCH,
        &app.admin_token,
        &format!("/v1/projects/{project}/settings"),
        Some(&json!({"attestation":p}).to_string()),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains(RUNNER_KEY));
}
fn signed(c: Value, exit: i32, passed: bool) -> Value {
    use hmac::{Hmac, Mac};
    let now = chrono::Utc::now().timestamp();
    let mut receipt = json!({"observed_commit_oid":c["request"]["scope"]["commit_oid"],"recipe_id":"suite","command":"cargo","args":["test"],"exit_code":exit,"passed":passed,"report_digest":"d".repeat(64),"started_at":now,"finished_at":now,"challenge":c});
    receipt.sort_all_objects();
    let key = if receipt["challenge"]["request"]["producer_id"] == "server" {
        "fedcba9876543210fedcba9876543210"
    } else {
        RUNNER_KEY
    };
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key.as_bytes()).unwrap();
    mac.update(b"daruma:evidence-receipt:v1\0");
    mac.update(receipt.to_string().as_bytes());
    json!({"receipt":receipt,"signature":hex::encode(mac.finalize().into_bytes())})
}
#[tokio::test]
async fn hosted_executor_cannot_supply_independent_test_evidence() {
    let app = TestAppBuilder::default().build().await;
    let (project, task, token, scope) = attestation_scope(&app).await;
    let executor = daruma_shared::AgentId::new();
    let hosted = |principal| {
        app.router
            .clone()
            .layer(axum::Extension(daruma_auth::HostPrincipal(principal)))
    };
    let auth_session: daruma_shared::AgentSessionId =
        serde_json::from_value(scope["session_or_run_id"].clone()).unwrap();
    let policy = json!({"producers":[{"id":"local","kind":"local_runner","hmac_secret":RUNNER_KEY,"allowed_recipes":["suite"]}]});
    write_policy(&app, project, &policy).await;
    let request = json!({"scope":scope,"producer_id":"local","recipe_id":"suite"}).to_string();
    let (status, challenge) =
        json_post(hosted(executor), &token, "/v1/evidence/challenge", &request).await;
    assert_eq!(status, StatusCode::OK, "{challenge}");
    assert_eq!(challenge["principal_id"], json!(executor));
    assert_ne!(challenge["actor_id"], json!(executor));
    let receipt = signed(challenge, 0, true).to_string();
    let status = json_post(
        hosted(daruma_shared::AgentId::new()),
        &token,
        "/v1/evidence/attest",
        &receipt,
    )
    .await
    .0;
    assert_eq!(status, StatusCode::CONFLICT);
    sqlx::query("UPDATE agent_sessions SET agent_id=? WHERE id=?")
        .bind(executor.to_string())
        .bind(auth_session.to_string())
        .execute(&app.pool)
        .await
        .unwrap();
    let (status, result) =
        json_post(hosted(executor), &token, "/v1/evidence/attest", &receipt).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let evidence = app
        .state
        .evidence
        .get(serde_json::from_value(result["evidence_id"].clone()).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(evidence.actor.id, Some(executor));
    assert_eq!(evidence.authenticated_actor_id, Some(executor));
    assert!(!app
        .state
        .evidence
        .has_independent_test_verification(task, executor, scope["commit_oid"].as_str().unwrap())
        .await
        .unwrap());
}
#[tokio::test]
async fn signed_runs_replay_scope_disputes_and_replica_boundary() {
    let app = TestAppBuilder::default().build().await;
    let (project, task, token, mut scope) = attestation_scope(&app).await;
    let settings = format!("/v1/projects/{project}/settings");
    let mut policy = json!({"producers":[{"id":"local","kind":"local_runner","hmac_secret":RUNNER_KEY,"allowed_recipes":["suite"]},{"id":"server","kind":"server_runner","hmac_secret":"fedcba9876543210fedcba9876543210","allowed_recipes":["suite"]}]});
    write_policy(&app, project, &policy).await;
    let (status, redacted) = json_get(app.router.clone(), &token, &settings).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!redacted.to_string().contains(RUNNER_KEY));
    assert_eq!(
        json_method(
            app.router.clone(),
            Method::PATCH,
            &token,
            &settings,
            Some(r#"{"attestation":null}"#)
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // Even a workspace-wide writer with the normal command/replica capabilities cannot set secrets.
    let (writer, _) = common::mint_pat(
        &app.auth_store(),
        daruma_auth::Capabilities::from([
            daruma_auth::Capability::ProjectWrite,
            daruma_auth::Capability::TaskWrite,
        ]),
        daruma_auth::ProjectFilter::All,
    )
    .await;
    for (path, body) in [
        (
            "/v1/commands",
            json!({"command":{"type":"update_project_settings","project_id":project,"attestation":null}}),
        ),
        (
            "/v1/mcp",
            json!({"jsonrpc":"2.0","method":"tools/call","id":1,"params":{"name":"daruma_project_settings_update","arguments":{"attestation":null}}}),
        ),
        (
            "/v1/events/replica",
            json!({"events":[{"payload":{"type":"project_settings_changed","attestation":null}}]}),
        ),
    ] {
        assert_eq!(
            json_post(app.router.clone(), &writer, path, &body.to_string())
                .await
                .0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    let mut proof = json!({"evidence":{"scope":{"kind":"task","id":task},"kind":"artifact_created","trust_level":"server_verified","target":format!("test-verification:{}","a".repeat(40)),"payload":{"passed":true,"exit_code":0}}});
    let post = |path: &'static str, body: String| {
        let router = app.router.clone();
        let token = token.clone();
        async move { json_post(router, &token, path, &body).await }
    };
    let (s, v) = post("/v1/evidence", proof.to_string()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let ev = &v["data"]["evidence"];
    assert_eq!(ev["trust_level"], "self_reported");
    let mut ids = vec![ev["id"].clone()];
    // Ordinary evidence may implicitly start the task and advance its plan revision.
    let plan: PlanId = serde_json::from_value(scope["plan_id"].clone()).unwrap();
    scope["plan_revision"] = json!(daruma_storage::finding_dispute::plan_revision(
        &mut *app.pool.acquire().await.unwrap(),
        plan
    )
    .await
    .unwrap());
    for (level, principal) in [
        ("server_verified", Value::Null),
        ("self_reported", json!(app.admin_agent_id)),
    ] {
        proof["evidence"] = ev.clone();
        proof["evidence"]["trust_level"] = json!(level);
        proof["evidence"]["authenticated_actor_id"] = principal;
        let event = EventEnvelope::new(
            Actor::user(),
            Event::EvidenceRecorded {
                evidence: serde_json::from_value(proof["evidence"].clone()).unwrap(),
            },
        );
        assert_eq!(
            json_post(
                app.router.clone(),
                &app.admin_token,
                "/v1/events/replica",
                &json!({"events":[event]}).to_string()
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
    }
    let executor = daruma_shared::AgentId::new();
    let gate = || {
        app.state.evidence.has_independent_test_verification(
            task,
            executor,
            scope["commit_oid"].as_str().unwrap(),
        )
    };
    assert!(!gate().await.unwrap());
    let challenge = |id: &str| {
        post(
            "/v1/evidence/challenge",
            json!({"scope":scope,"producer_id":id,"recipe_id":"suite"}).to_string(),
        )
    };
    assert_eq!(challenge("unknown").await.0, StatusCode::FORBIDDEN);
    let mut last = Value::Null;
    for (id, exit, claimed, expected) in [
        ("local", 1, true, false),
        ("local", 0, false, false),
        ("local", 0, true, true),
        ("server", 0, true, true),
    ] {
        let (s, c) = challenge(id).await;
        assert_eq!(s, StatusCode::OK, "{c}");
        let signed = signed(c, exit, claimed);
        for (ptr, val) in [
            ("/receipt/exit_code", json!(123)),
            ("/receipt/observed_commit_oid", json!("b".repeat(40))),
            (
                "/receipt/challenge/request/scope/session_or_run_id",
                json!(uuid::Uuid::new_v4()),
            ),
            (
                "/receipt/challenge/request/scope/task_id",
                json!(TaskId::new()),
            ),
            (
                "/receipt/challenge/request/scope/plan_id",
                json!(PlanId::new()),
            ),
        ] {
            let mut altered = signed.clone();
            *altered.pointer_mut(ptr).unwrap() = val;
            assert!(matches!(
                post("/v1/evidence/attest", altered.to_string())
                    .await
                    .0
                    .as_u16(),
                403 | 409
            ));
        }
        assert_eq!(
            json_post(
                app.router.clone(),
                &writer,
                "/v1/evidence/attest",
                &signed.to_string()
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let (a, b) = tokio::join!(
            post("/v1/evidence/attest", signed.to_string()),
            post("/v1/evidence/attest", signed.to_string())
        );
        assert_eq!(a.0, StatusCode::OK, "{}", a.1);
        assert_eq!(a, b);
        assert_eq!(
            post("/v1/evidence/attest", format!("{} ", signed)).await.0,
            StatusCode::CONFLICT
        );
        let eid = &a.1["evidence_id"];
        ids.push(eid.clone());
        let (_, view) = json_get(
            app.router.clone(),
            &token,
            &format!("/v1/evidence/{}", eid.as_str().unwrap()),
        )
        .await;
        assert_eq!(
            view["evidence"]["trust_level"],
            if id == "local" {
                "locally_attested"
            } else {
                "server_verified"
            }
        );
        assert_eq!(view["evidence"]["payload"]["passed"], expected);
        assert_eq!(gate().await.unwrap(), expected);
        last = signed;
    }
    let (_, list) = json_get(
        app.router.clone(),
        &token,
        &format!("/v1/evidence?task_id={task}"),
    )
    .await;
    assert_eq!(list["evidence"].as_array().unwrap().len(), ids.len());
    let event_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE kind='evidence_recorded'")
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(event_count, ids.len() as i64);
    let (s,f)=json_post(app.router.clone(),&app.admin_token,"/v1/audit/findings",&json!({"finding":{"project_id":project,"plan_id":plan,"task_id":task,"plan_revision":scope["plan_revision"],"lens_key":"delivery","check_key":"suite","category":"critique","severity":"warn","title":"Test"}}).to_string()).await;
    assert_eq!(s, StatusCode::OK, "{f}");
    let uri = format!(
        "/v1/audit/findings/{}",
        f["finding"]["id"].as_str().unwrap()
    );
    let mut response = json!({"plan_revision":scope["plan_revision"],"status":"acknowledged","reason":"run receipts","evidence_ids":ids});
    let (s, r) = json_post(
        app.router.clone(),
        &token,
        &format!("{uri}/status"),
        &response.to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let (_, history) = json_get(app.router.clone(), &token, &uri).await;
    for (id, level) in ids.iter().zip([
        "self_reported",
        "locally_attested",
        "locally_attested",
        "locally_attested",
        "server_verified",
    ]) {
        assert!(history["history"][1]["evidence"]
            .as_array()
            .unwrap()
            .contains(&json!({"evidence_id":id,"trust_level":level})));
    }
    response["status"] = json!("resolved");
    assert_eq!(
        json_post(
            app.router.clone(),
            &token,
            &format!("{uri}/status"),
            &response.to_string()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let cid = last
        .pointer("/receipt/challenge/challenge_id")
        .unwrap()
        .as_str()
        .unwrap();
    sqlx::query("UPDATE evidence_attestations SET expires_at=0 WHERE challenge_id=?")
        .bind(cid)
        .execute(&app.pool)
        .await
        .unwrap();
    assert_eq!(
        post("/v1/evidence/attest", last.to_string()).await.0,
        StatusCode::CONFLICT
    );
    let (_, fresh) = challenge("local").await;
    let receipt = signed(fresh, 0, true);
    policy["producers"][0]["revoked"] = json!(true);
    write_policy(&app, project, &policy).await;
    assert_eq!(
        post("/v1/evidence/attest", receipt.to_string()).await.0,
        StatusCode::FORBIDDEN
    );
    let (_, fresh) = challenge("server").await;
    sqlx::query("UPDATE plans SET goal='changed' WHERE id=?")
        .bind(plan.to_string())
        .execute(&app.pool)
        .await
        .unwrap();
    assert_eq!(
        post("/v1/evidence/attest", signed(fresh, 0, true).to_string())
            .await
            .0,
        StatusCode::CONFLICT
    );
    // Old installations can contain a stored JSON null as well as a missing row.
    sqlx::query(
        "UPDATE project_settings SET value='null' WHERE project_id=? AND key='attestation'",
    )
    .bind(project.to_string())
    .execute(&app.pool)
    .await
    .unwrap();
    let (s, settings_with_null) = json_get(app.router.clone(), &token, &settings).await;
    assert_eq!(s, StatusCode::OK);
    assert!(settings_with_null["attestation"].is_null());
    write_policy(&app, project, &Value::Null).await;
    assert!(json_get(app.router.clone(), &token, &settings).await.1["attestation"].is_null());
}

#[tokio::test]
async fn git_verification_requires_access_and_records_only_matching_commit() {
    use axum::{extract::Request as HttpRequest, response::IntoResponse, routing::get, Json};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let oid = "a".repeat(40);
    let mock = Router::new().fallback(get(move |req: HttpRequest| {
        let counter = counter.clone();
        let oid = oid.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            let path = req.uri().path();
            if path.starts_with("/timeout/") {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
            if req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                != Some("Bearer test-git-token")
            {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            if path.starts_with("/403/") {
                return StatusCode::FORBIDDEN.into_response();
            }
            if path.starts_with("/401/") {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            if path.starts_with("/wrong/") {
                return Json(json!({"sha":"wrong"})).into_response();
            }
            if path == format!("/repos/org/repo/commits/{oid}") {
                return Json(json!({"sha":oid})).into_response();
            }
            if path == format!("/projects/org%2Frepo/repository/commits/{oid}") {
                return Json(json!({"id":oid})).into_response();
            }
            StatusCode::NOT_FOUND.into_response()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let app = TestAppBuilder::default().build().await;
    let (project, task, token, scope) = attestation_scope(&app).await;
    let (foreign, _) = common::mint_pat(
        &app.auth_store(),
        daruma_auth::Capabilities::from([daruma_auth::Capability::ProjectWrite]),
        daruma_auth::ProjectFilter::Only {
            projects: vec![ProjectId::new()],
        },
    )
    .await;
    for (provider, base, enabled, success) in [
        ("github", "", false, false),
        ("github", "", true, true),
        ("gitlab", "", true, true),
        ("github", "403", true, false),
        ("gitlab", "404", true, false),
        ("github", "401", true, false),
        ("github", "wrong", true, false),
        ("gitlab", "timeout", true, false),
    ] {
        let policy = json!({"git_verify":{"provider":provider,"api_base":format!("http://{addr}/{base}"),"repo":"org/repo","token":"test-git-token","enabled":enabled}});
        write_policy(&app, project, &policy).await;
        assert!(!json_get(
            app.router.clone(),
            &token,
            &format!("/v1/projects/{project}/settings")
        )
        .await
        .1
        .to_string()
        .contains("test-git-token"));
        let before = hits.load(Ordering::SeqCst);
        if base.is_empty() && provider == "github" {
            let body = scoped_evidence_body("project", project.as_uuid());
            let (s, v) = json_post(app.router.clone(), &token, "/v1/evidence", &body).await;
            assert_eq!(s, StatusCode::OK, "{v}");
            assert_eq!(v["data"]["evidence"]["trust_level"], "self_reported");
            assert_eq!(hits.load(Ordering::SeqCst), before);
        }
        let path = "/v1/evidence/verify-commit";
        assert_eq!(
            json_post(app.router.clone(), &foreign, path, &scope.to_string())
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(hits.load(Ordering::SeqCst), before);
        let (s, v) = json_post(app.router.clone(), &token, path, &scope.to_string()).await;
        assert_eq!(
            s,
            if success {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            },
            "{v}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), before + usize::from(enabled));
        if success {
            let (_, ev) = json_get(
                app.router.clone(),
                &token,
                &format!("/v1/evidence/{}", v["evidence_id"].as_str().unwrap()),
            )
            .await;
            assert_eq!(
                ev["evidence"]["target"],
                format!("commit-reachable:{}", "a".repeat(40))
            );
            assert_eq!(ev["evidence"]["trust_level"], "server_verified");
        }
    }
    assert!(!app
        .state
        .evidence
        .has_independent_test_verification(task, daruma_shared::AgentId::new(), &"a".repeat(40))
        .await
        .unwrap());
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM evidence WHERE trust_level='server_verified'")
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(count, 2);
    server.abort();
}
