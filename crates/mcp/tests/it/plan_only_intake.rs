//! Plan-only intake на MCP-поверхности (ADR-0007, item 3 разбивки).
//!
//! Verifies:
//!   1. `create_paths_return_bridge_error` — daruma_create / daruma_capture /
//!      daruma_capture_batch убраны: мост называет замену, HTTP не дёргается.
//!   2. `plan_materialize_posts_materialize_plan_command` — daruma_plan_materialize
//!      шлёт POST /v1/commands с {"type":"materialize_plan", plan, tasks}.
//!   3. `plan_materialize_requires_tasks` — пустой/отсутствующий `tasks` — ошибка
//!      до какого-либо запроса.
//!   4. `plan_materialize_appends_by_plan_id` — `plan.id` без title: проект и
//!      title берутся из плана, в команду уходит `plan_id`.

use std::sync::{Arc, Mutex};

use axum::{body::Body, extract::Request, http::StatusCode, routing::any, Router};
use daruma_mcp::tools::call_tool;
use daruma_mcp::ApiClient;
use serde_json::{json, Value};

#[derive(Debug, Clone)]
struct Captured {
    path: String,
    body: Value,
}

/// Record the outbound command and serve its receipt and membership projection.
fn recording_router(capture: Arc<Mutex<Vec<Captured>>>) -> Router {
    Router::new().fallback(any(move |req: Request<Body>| {
        let capture = capture.clone();
        async move {
            let path = req.uri().path().to_string();
            let method = req.method().clone();
            let bytes = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let mut captured = capture.lock().unwrap();
            let reply = match path.strip_prefix("/v1/plans/") {
                Some("pln_1/graph") => {
                    let command = &captured.last().unwrap().body["command"];
                    let project = command["plan"]["project_id"].as_str().unwrap().trim_start_matches("prj_");
                    let nodes: Vec<_> = (0..command["tasks"].as_array().unwrap().len())
                        .map(|id| json!({"task_id":id.to_string(),"project_id":project})).collect();
                    json!({"nodes":nodes,"edges":[]})
                }
                None if body["command"]["type"] == "materialize_plan" => {
                    let events: Vec<_> = (0..body["command"]["tasks"].as_array().unwrap().len())
                        .map(|id| json!({"payload":{"type":"plan_task_added","plan_id":"pln_1","task_id":id.to_string()}})).collect();
                    json!({"success":true,"data":events})
                }
                Some(id) if method == axum::http::Method::GET => json!({
                    "plan": {"id": id, "project_id": "prj_plan", "title": "Stored plan"}
                }),
                _ => json!({}),
            };
            captured.push(Captured { path, body });
            (StatusCode::OK, axum::Json(reply))
        }
    }))
}

async fn with_recording_server(tool: &str, args: Value) -> (anyhow::Result<Value>, Vec<Captured>) {
    use tokio::net::TcpListener;

    let captured: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
    let router = recording_router(captured.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");

    let server_handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let client = ApiClient::new(base, "test-token");
    let result = call_tool(&client, tool, args).await;

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    server_handle.abort();

    let caps = captured.lock().unwrap().clone();
    (result, caps)
}

#[tokio::test]
async fn create_paths_return_bridge_error() {
    for (tool, args) in [
        ("daruma_create", json!({"task": {"title": "x"}})),
        ("daruma_capture", json!({"text": "x"})),
        ("daruma_capture_batch", json!({"texts": ["x"]})),
    ] {
        let (result, captured) = with_recording_server(tool, args).await;
        let err = result.expect_err(&format!("{tool} must be bridged"));
        let msg = err.to_string();
        assert!(msg.contains("plan_only_intake"), "{tool}: {msg}");
        assert!(msg.contains("daruma_plan_materialize"), "{tool}: {msg}");
        assert!(
            captured.is_empty(),
            "{tool} must not reach the server, got {captured:?}"
        );
    }
}

#[tokio::test]
async fn plan_materialize_posts_materialize_plan_command() {
    let (result, captured) = with_recording_server(
        "daruma_plan_materialize",
        json!({
            "plan": {"title": "Wave 1", "project_id": "prj-1", "goal": "ship"},
            "tasks": [
                {"title": "step 1"},
                {"title": "step 2", "priority": "p1"},
            ],
        }),
    )
    .await;
    result.unwrap();

    let cap = captured
        .iter()
        .find(|c| c.path == "/v1/commands")
        .expect("materialize must POST /v1/commands");
    let command = &cap.body["command"];
    assert_eq!(command["type"], "materialize_plan", "{command}");
    assert_eq!(command["plan"]["title"], "Wave 1");
    assert_eq!(command["plan"]["project_id"], "prj-1");
    assert_eq!(command["plan"]["goal"], "ship");
    assert_eq!(command["plan"]["owner"]["kind"], "user");
    let tasks = command["tasks"].as_array().expect("tasks array");
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0]["title"], "step 1");
    assert_eq!(tasks[1]["priority"], "p1");
}

#[tokio::test]
async fn plan_materialize_forwards_source_brief() {
    let (result, captured) = with_recording_server(
        "daruma_plan_materialize",
        json!({
            "plan": {
                "title": "From brief",
                "project_id": "prj-1",
                "source_brief": "raw prompt"
            },
            "tasks": [{"title": "step 1"}],
        }),
    )
    .await;
    result.unwrap();

    let cap = captured
        .iter()
        .find(|c| c.path == "/v1/commands")
        .expect("materialize must POST /v1/commands");
    let body = &cap.body["command"];
    assert_eq!(body["plan"]["source_brief"], "raw prompt");
}

#[tokio::test]
async fn plan_materialize_requires_tasks() {
    for args in [
        json!({"plan": {"title": "no tasks", "project_id": "prj-1"}}),
        json!({"plan": {"title": "empty", "project_id": "prj-1"}, "tasks": []}),
    ] {
        let (result, captured) = with_recording_server("daruma_plan_materialize", args).await;
        let err = result.expect_err("tasks are required");
        assert!(err.to_string().contains("tasks"), "{err}");
        assert!(captured.is_empty(), "no request expected, got {captured:?}");
    }
}

/// `plan.separate: true` reaches the command (the caller chose a new plan
/// next to `plan_choice_required` candidates); omitted or false is not sent.
#[tokio::test]
async fn plan_materialize_passes_separate_only_when_true() {
    for (separate, expected) in [
        (Some(json!(true)), json!(true)),
        (Some(json!(false)), Value::Null),
        (None, Value::Null),
    ] {
        let mut plan = json!({"title": "Resolver", "project_id": "prj_1"});
        if let Some(value) = separate {
            plan["separate"] = value;
        }
        let (result, captured) = with_recording_server(
            "daruma_plan_materialize",
            json!({"plan": plan, "tasks": [{"title": "t"}]}),
        )
        .await;
        result.unwrap();
        assert_eq!(captured[0].body["command"]["plan"]["separate"], expected);
    }
}

/// ADR-0009: `plan.source` (the chain's nearest node) and
/// `plan.git_context` pass through; wrong shapes fail before any request.
#[tokio::test]
async fn plan_materialize_maps_source_and_git_context() {
    let (result, captured) = with_recording_server(
        "daruma_plan_materialize",
        json!({
            "plan": {
                "title": "Fix login",
                "project_id": "prj_1",
                "source": {"ref": "https://gitlab.x/g/p/-/issues/7"},
                "source_brief": "from standup",
                "git_context": {"branch": "7_fix_login"}
            },
            "tasks": [{"title": "t"}]
        }),
    )
    .await;
    result.unwrap();
    let plan = &captured[0].body["command"]["plan"];
    assert_eq!(plan["source"]["ref"], "https://gitlab.x/g/p/-/issues/7");
    assert_eq!(plan["source_brief"], "from standup");
    assert_eq!(plan["git_context"]["branch"], "7_fix_login");

    for (bad, needle) in [
        (json!({"source": "https://x"}), "`source` must be an object"),
        (
            json!({"git_context": "main"}),
            "`git_context` must be an object",
        ),
    ] {
        let mut plan = json!({"title": "x", "project_id": "prj_1"});
        for (k, v) in bad.as_object().unwrap() {
            plan[k] = v.clone();
        }
        let (result, captured) = with_recording_server(
            "daruma_plan_materialize",
            json!({"plan": plan, "tasks": [{"title": "t"}]}),
        )
        .await;
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains(needle), "{msg}");
        assert!(captured.is_empty());
    }
}

/// `intake_source` reaches PATCH /settings as given, and `null` is kept (it
/// removes the policy server-side).
#[tokio::test]
async fn project_settings_update_forwards_intake_source() {
    let policy = json!({"mode": "enforce", "channels": [{"scheme": "https"}]});
    let (result, captured) = with_recording_server(
        "daruma_project_settings_update",
        json!({"project_id": "prj_1", "intake_source": policy}),
    )
    .await;
    result.unwrap();
    assert_eq!(captured[0].path, "/v1/projects/prj_1/settings");
    assert_eq!(captured[0].body["intake_source"], policy);

    let (result, captured) = with_recording_server(
        "daruma_project_settings_update",
        json!({"project_id": "prj_1", "intake_source": null}),
    )
    .await;
    result.unwrap();
    assert!(captured[0].body["intake_source"].is_null());
    assert!(captured[0]
        .body
        .as_object()
        .unwrap()
        .contains_key("intake_source"));
}

/// `audit` reaches PATCH /settings whole, and `null` is kept (it removes the
/// thresholds server-side); an omitted `audit` is not sent at all.
#[tokio::test]
async fn project_settings_update_forwards_audit() {
    let audit = json!({"usage_p95_bytes": 32768, "usage_retention": {"error_rate_pp": 1}});
    let (result, captured) = with_recording_server(
        "daruma_project_settings_update",
        json!({"project_id": "prj_1", "audit": audit}),
    )
    .await;
    result.unwrap();
    assert_eq!(captured[0].path, "/v1/projects/prj_1/settings");
    assert_eq!(captured[0].body["audit"], audit);

    let (result, captured) = with_recording_server(
        "daruma_project_settings_update",
        json!({"project_id": "prj_1", "audit": null}),
    )
    .await;
    result.unwrap();
    let body = captured[0].body.as_object().unwrap();
    assert!(body.contains_key("audit") && body["audit"].is_null());

    let (result, captured) = with_recording_server(
        "daruma_project_settings_update",
        json!({"project_id": "prj_1", "interview": false}),
    )
    .await;
    result.unwrap();
    assert!(!captured[0].body.as_object().unwrap().contains_key("audit"));
}

/// `daruma_plan_create` takes the same `source`/`git_context` arguments as
/// materialize and forwards them to `POST /v1/plans`.
#[tokio::test]
async fn plan_create_maps_source_and_git_context() {
    let (result, captured) = with_recording_server(
        "daruma_plan_create",
        json!({
            "title": "Plan",
            "project_id": "prj_1",
            "source": {"ref": "mailto:c@acme.ru", "note": "n", "upstream": [{"label": "Call"}]},
            "source_brief": "asked by mail",
            "git_context": {"branch": "12_x"}
        }),
    )
    .await;
    result.unwrap();
    assert_eq!(captured[0].path, "/v1/plans");
    let plan = &captured[0].body["plan"];
    assert_eq!(plan["source"]["ref"], "mailto:c@acme.ru");
    assert_eq!(plan["source"]["note"], "n");
    assert_eq!(plan["source"]["upstream"][0]["label"], "Call");
    assert_eq!(plan["source_brief"], "asked by mail");
    assert_eq!(plan["git_context"]["branch"], "12_x");
}

/// `daruma_source_extend` forwards its arguments to `POST /v1/sources/extend`.
#[tokio::test]
async fn source_extend_forwards_arguments() {
    let (result, captured) = with_recording_server(
        "daruma_source_extend",
        json!({"ref": "mailto:c@acme.ru", "upstream": [{"label": "Call", "occurred_at": "2026-01-01"}]}),
    )
    .await;
    result.unwrap();
    assert_eq!(captured[0].path, "/v1/sources/extend");
    assert_eq!(captured[0].body["ref"], "mailto:c@acme.ru");
    assert_eq!(captured[0].body["upstream"][0]["label"], "Call");
    assert!(captured[0].body.get("plan_id").is_none());
}

/// `plan.id` appends to an existing plan: no title needed, the project (and
/// title) come from `GET /v1/plans/{id}`, the command carries `plan_id`, and
/// source/git_context still pass through for the server to compare.
#[tokio::test]
async fn plan_materialize_appends_by_plan_id() {
    let (result, captured) = with_recording_server(
        "daruma_plan_materialize",
        json!({
            "plan": {
                "id": "pln_1",
                "source": {"ref": "https://gitlab.x/g/p/-/issues/7"},
                "git_context": {"branch": "7_fix_login"}
            },
            "tasks": [{"title": "follow-up"}]
        }),
    )
    .await;
    result.expect("append must succeed");

    assert_eq!(captured[0].path, "/v1/plans/pln_1");
    let command = &captured
        .iter()
        .find(|c| c.path == "/v1/commands")
        .expect("materialize must POST /v1/commands")
        .body["command"];
    assert_eq!(command["type"], "materialize_plan");
    assert_eq!(command["plan_id"], "pln_1");
    assert_eq!(command["plan"]["project_id"], "prj_plan");
    assert_eq!(command["plan"]["title"], "Stored plan");
    assert_eq!(
        command["plan"]["source"]["ref"],
        "https://gitlab.x/g/p/-/issues/7"
    );
    assert_eq!(command["plan"]["git_context"]["branch"], "7_fix_login");
    assert_eq!(command["tasks"][0]["title"], "follow-up");

    // Without `plan.id` the title stays mandatory and nothing is sent.
    let (result, captured) = with_recording_server(
        "daruma_plan_materialize",
        json!({"plan": {"project_id": "prj_1"}, "tasks": [{"title": "t"}]}),
    )
    .await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("`plan.title` is required"));
    assert!(captured.is_empty());
}

#[tokio::test]
async fn upsert_classifies_failed_reads_by_submission_phase() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = ApiClient::new(format!("http://{}", listener.local_addr().unwrap()), "test");
    let router = Router::new().fallback(|| async { StatusCode::SERVICE_UNAVAILABLE });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let tool = "daruma_plan_upsert";
    let mut input = json!({"project_id":uuid::Uuid::new_v4(),"plan_id":uuid::Uuid::new_v4(),
        "client_command_id":uuid::Uuid::new_v4(),"tasks":[{"key":"check","title":"Check"}]});
    let error = call_tool(&client, tool, input.clone()).await.unwrap_err();
    assert!(error.to_string().contains("503"), "{error}");

    input["plan_id"] = Value::Null;
    input["title"] = json!("Release");
    let uncertain = call_tool(&client, tool, input.clone()).await.unwrap();
    assert_eq!(uncertain["outcome"], "unconfirmed");
    server.abort();

    // An empty HTTP 200 command receipt cannot confirm the materialized graph.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = ApiClient::new(format!("http://{}", listener.local_addr().unwrap()), "test");
    let router = Router::new().fallback(|| async { axum::Json(json!({})) });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    assert_eq!(
        call_tool(&client, tool, input).await.unwrap()["outcome"],
        "unconfirmed"
    );
    server.abort();
}
