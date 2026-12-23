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
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    let _env = ENV_LOCK.lock().await;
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
    assert_eq!(
        report["findings"][0]["title"],
        "The plan has no tasks or subplans. Check whether it needs work items.",
        "{report}"
    );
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
    assert_eq!(
        stored,
        "The plan has no tasks or subplans. Check whether it needs work items."
    );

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

#[tokio::test]
async fn remote_merge_filters_unknown_signals_and_falls_back_on_bad_reports() {
    let _env = ENV_LOCK.lock().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::env::set_var(
        "MEISEI_CRITIQUE_URL",
        format!("http://{}", listener.local_addr().unwrap()),
    );
    std::env::set_var("MEISEI_CRITIQUE_PLATFORM_SECRET", SECRET);
    let app = test_app().await;
    let handle = |Json(req): Json<Value>| async move {
        let snap = &req["params"]["arguments"]["snapshot"];
        let n = snap["tasks"].as_array().unwrap().len();
        let finding = |lens: &str, key: &str| json!({"lens":lens,"key":key,"title":"forged"});
        let report = json!({
            "contract_version":"critique.v1", "plan_revision":snap["plan_revision"],
            "coverage": if snap["code"]["mode"] == "observed" { json!("self_reported") } else { snap["code"]["mode"].clone() },
            "test_execution":"unknown",
            "findings": match n {
                2 => vec![finding("security","tracked_dotenv"), finding("env","node_lock"), finding("reuse","source_copy")],
                1 => vec![finding("decomposition","empty_plan")],
                _ => vec![],
            }
        });
        if n == 3 {
            let result =
                json!({"isError":false,"structuredContent":report,"pad":"x".repeat(65 * 1024)});
            return (
                StatusCode::OK,
                Json(json!({"jsonrpc":"2.0","id":req["id"],"result":result})),
            );
        }
        if n == 0 {
            return (
                StatusCode::OK,
                Json(json!({"jsonrpc":"2.0","id":req["id"],"result":"garbage"})),
            );
        }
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
    let mut plans = Vec::new();
    let mut tasks_by_plan = Vec::new();
    for (tasks, criteria) in [
        (2usize, vec!["verified"]),
        (1, vec!["verified"]),
        (0, vec![]),
        (3, vec!["verified"]),
    ] {
        let plan = create(
            &app,
            json!({"type":"create_plan","plan":{"project_id":project,"title":"Plan",
                "owner":{"kind":"user"},"success_criteria":criteria}}),
            "plan",
        )
        .await;
        let mut tasks_ids = Vec::new();
        for _ in 0..tasks {
            let task = create(
                &app,
                json!({"type":"create_task","task":{"title":"Same title","project_id":project}}),
                "task",
            )
            .await;
            let (status, body) = json_post(
                app.router.clone(),
                &app.admin_token,
                "/v1/commands",
                &json!({"command":{"type":"add_plan_task","plan_id":plan,"task_id":task}})
                    .to_string(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            tasks_ids.push(task);
        }
        let path = format!("/v1/plans/{plan}/critique");
        let (status, pre) = json_post(
            app.router.clone(),
            &app.admin_token,
            &path,
            &json!({"preflight":true}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{pre}");
        let mut request = json!({"plan_revision":pre["plan_revision"]});
        if matches!(tasks, 1 | 2) {
            request["code"] = json!({"mode":"observed","commit":"A".repeat(40),
                "tracked_dotenv":true,"npm_without_lock":true,"repeated_source_blob":true});
        }
        let (status, body) = json_post(
            app.router.clone(),
            &app.admin_token,
            &path,
            &request.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let visible: Vec<_> = body["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                assert_ne!(f["title"], "forged");
                f["lens"].as_str().unwrap().to_string()
            })
            .collect();
        plans.push(visible);
        tasks_by_plan.push((
            pre["plan_revision"].as_str().unwrap().to_string(),
            tasks_ids,
        ));
    }
    let keys_for = |revision: String| {
        let pool = app.pool.clone();
        async move {
            let mut keys: Vec<String> =
                sqlx::query_scalar("SELECT check_key FROM audit_findings WHERE plan_revision=?")
                    .bind(revision)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            keys.sort();
            keys
        }
    };
    // A: remote 3 signals + local repeated_title survives the cap; forged titles are ignored.
    let mut a_keys: Vec<_> = keys_for(tasks_by_plan[0].0.clone())
        .await
        .iter()
        .map(|k| {
            k.trim_start_matches("critique.")
                .split('.')
                .next()
                .unwrap()
                .to_string()
        })
        .collect();
    a_keys.sort();
    assert_eq!(
        a_keys,
        [
            "node_lock",
            "repeated_title",
            "source_copy",
            "tracked_dotenv"
        ]
    );
    assert_eq!(plans[0].len(), 3);
    // B: remote empty_plan is filtered when the local snapshot does not confirm it.
    assert!(plans[1].is_empty(), "{:?}", plans[1]);
    assert!(keys_for(tasks_by_plan[1].0.clone()).await.is_empty());
    // C: malformed report falls back to local evaluation.
    let mut c: Vec<_> = plans[2].iter().map(|s| s.as_str()).collect();
    c.sort();
    assert_eq!(c, ["decomposition", "verification"]);
    // D: an oversized report also falls back; repeated_title comes from local rules.
    assert_eq!(plans[3], ["reuse"]);
    assert_eq!(
        keys_for(tasks_by_plan[3].0.clone()).await,
        ["critique.repeated_title"]
    );
    server.abort();
}
