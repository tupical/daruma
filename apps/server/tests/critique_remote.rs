//! A separate test binary keeps the stub configuration local to this process.
mod common;

use axum::{
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use common::{json_post, test_app, TestApp};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};

const SECRET: &str = "local-test-only";

async fn create(app: &TestApp, command: Value, entity: &str) -> String {
    let (status, body) = json_post(
        app.router.clone(),
        &app.admin_token,
        "/v1/commands",
        &json!({"command":command}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|e| e["payload"][entity]["id"].as_str())
        .unwrap()
        .into()
}

#[tokio::test]
async fn signed_critique_persists_once_and_falls_back_on_failure() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::env::set_var(
        "MEISEI_CRITIQUE_URL",
        format!("http://{}", listener.local_addr().unwrap()),
    );
    std::env::set_var("MEISEI_CRITIQUE_PLATFORM_SECRET", SECRET);
    let app = test_app().await;
    let pool = app.pool.clone();
    let (send, mut calls) = tokio::sync::mpsc::unbounded_channel();
    let handle = move |headers: HeaderMap, Json(req): Json<Value>| async move {
        send.send((headers, req.clone())).unwrap();
        let snap = &req["params"]["arguments"]["snapshot"];
        if snap["code"]["commit"] == "B".repeat(40) {
            // Change policy while HTTP is in flight, without changing the plan revision.
            sqlx::query(
                "INSERT INTO project_settings(project_id,key,value,updated_at)
                         VALUES(?,'audit',?,CURRENT_TIMESTAMP)",
            )
            .bind(snap["project_id"].as_str().unwrap())
            .bind(json!({"critique":{"no_code":true}}).to_string())
            .execute(&pool)
            .await
            .unwrap();
        }
        if snap["code"]["mode"] == "observed" {
            return (StatusCode::BAD_GATEWAY, Json(Value::Null));
        }
        let revision = if snap["code"]["mode"] == "unknown" {
            snap["plan_revision"].clone()
        } else {
            json!("stale")
        };
        let report = json!({
            "contract_version":"critique.v1", "plan_revision":revision,
            "coverage":snap["code"]["mode"], "test_execution":"unknown",
            "findings":[{"lens":"decomposition","key":"empty_plan","title":"Remote review"}]
        });
        let result = json!({"isError":false,"structuredContent":report});
        (
            StatusCode::OK,
            Json(json!({"jsonrpc":"2.0","id":req["id"],"result":result})),
        )
    };
    let stub = Router::new().route("/v1/mcp", post(handle));
    let server = tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
    let project = create(
        &app,
        json!({"type":"create_project","title":"Test"}),
        "project",
    )
    .await;
    let plan = create(
        &app,
        json!({"type":"create_plan", "plan":{
            "project_id":project, "title":"Private title", "owner":{"kind":"user"}
        }}),
        "plan",
    )
    .await;
    let path = format!("/v1/plans/{plan}/critique");
    let run = |body: Value| {
        let app = &app;
        let path = &path;
        async move {
            let (status, body) = json_post(
                app.router.clone(),
                &app.admin_token,
                path,
                &body.to_string(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body
        }
    };
    let preflight = run(json!({"preflight":true})).await;
    assert!(calls.try_recv().is_err());
    let revision = &preflight["plan_revision"];
    let request = json!({"client_command_id":uuid::Uuid::new_v4()});
    let report = run(request.clone()).await;
    assert_eq!(report["findings"][0]["title"], "Remote review", "{report}");
    let (headers, req) = calls.try_recv().unwrap();
    let token = headers["authorization"]
        .to_str()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    let (payload, sig) = token.split_once('.').unwrap();
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(payload.as_bytes());
    mac.verify_slice(&URL_SAFE_NO_PAD.decode(sig).unwrap())
        .unwrap();
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
    let now = chrono::Utc::now().timestamp();
    assert!((now..=now + 60).contains(&claims["exp"].as_i64().unwrap()));
    assert_eq!(claims["workspace"], "self-hosted");
    assert_eq!(claims["tool"], "critique");
    assert_eq!(req["method"], "tools/call");
    assert_eq!(req["params"]["name"], "critique_evaluate");
    let snapshot = &req["params"]["arguments"]["snapshot"];
    assert_eq!(
        snapshot["project_id"],
        project
            .parse::<daruma_shared::ProjectId>()
            .unwrap()
            .to_string()
    );
    assert_eq!(claims["project"], snapshot["project_id"]);
    assert_eq!(snapshot["plan_revision"], *revision);
    assert!(!snapshot.to_string().contains("Private title"));
    assert_eq!(run(request).await, report);
    assert!(calls.try_recv().is_err());
    let stored: String = sqlx::query_scalar(
        "SELECT title FROM audit_findings WHERE check_key='critique.empty_plan' AND plan_revision=?",
    )
        .bind(revision.as_str().unwrap()).fetch_one(&app.pool).await.unwrap();
    assert_eq!(stored, "Remote review");

    let stale = run(json!({"code":{"mode":"not_applicable"}})).await;
    assert_eq!(stale["findings"][0]["lens"], "verification", "{stale}");
    let failure = run(
        json!({"plan_revision":revision,"code":{"mode":"observed","commit":"A".repeat(40),
        "tracked_dotenv":true,"npm_without_lock":false}}),
    )
    .await;
    assert_eq!(failure["findings"][0]["lens"], "security", "{failure}");
    assert_eq!(calls.len(), 2);
    let race = json!({"plan_revision":revision,"code":{"mode":"observed","commit":"B".repeat(40),
        "tracked_dotenv":true,"npm_without_lock":false}});
    let (status, _) = json_post(
        app.router.clone(),
        &app.admin_token,
        &path,
        &race.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(calls.len(), 3);
    server.abort();
}
