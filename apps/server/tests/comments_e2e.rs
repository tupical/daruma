//! End-to-end integration test for the Comments HTTP API.
//!
//! AC-1: create task → post comment → get comments → patch comment →
//!       delete comment → verify event log contains all expected events.
//!
//! After Wave 2 / W2.2, every `/v1/*` endpoint sits behind the bearer
//! auth middleware — so the test harness has to mint an admin token and
//! attach `Authorization: Bearer ...` to every request.

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
};
use serde_json::Value;
use tower::ServiceExt;

mod common;
use common::test_app;

// ── request helpers (every request carries the bearer token) ──────────────────

async fn post_json(app: axum::Router, token: &str, uri: &str, body: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(body.to_owned()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn get_json(app: axum::Router, token: &str, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn patch_json(app: axum::Router, token: &str, uri: &str, body: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::PATCH)
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(body.to_owned()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn delete_req(app: axum::Router, token: &str, uri: &str) -> StatusCode {
    let req = Request::builder()
        .method(Method::DELETE)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    app.oneshot(req).await.unwrap().status()
}

// ── AC-1: full comment lifecycle ───────────────────────────────────────────────

#[tokio::test]
async fn ac1_comment_lifecycle() {
    let h = test_app().await;
    let app = h.router.clone();
    let token = h.admin_token.clone();
    let store = h.event_store();

    // 1. Create a task via /v1/commands to obtain a real task_id.
    let (status, events_json) = post_json(
        app.clone(),
        &token,
        "/v1/commands",
        r#"{"command":{"type":"create_task","task":{"title":"AC-1 task"}}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "CreateTask should return 200");

    let task_id = events_json["data"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|e| {
            let p = e.get("payload")?;
            if p.get("type")?.as_str()? == "task_created" {
                p.get("task")?.get("id")?.as_str().map(str::to_owned)
            } else {
                None
            }
        })
        .expect("task_created event must contain task.id");

    // 2. POST /v1/tasks/{task_id}/comments → 201 + comment body.
    let (status, comment_json) = post_json(
        app.clone(),
        &token,
        &format!("/v1/tasks/{task_id}/comments"),
        r#"{"body":"First comment"}"#,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "POST comment should return 201"
    );
    assert_eq!(comment_json["body"], "First comment");
    let comment_id = comment_json["id"]
        .as_str()
        .expect("comment must have an id")
        .to_owned();

    // 3. GET /v1/tasks/{task_id}/comments → list with the one comment.
    let (status, list_json) = get_json(
        app.clone(),
        &token,
        &format!("/v1/tasks/{task_id}/comments"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET comments should return 200");
    let arr = list_json.as_array().unwrap();
    assert_eq!(arr.len(), 1, "should have exactly one comment");
    assert_eq!(arr[0]["id"].as_str().unwrap(), comment_id);
    assert_eq!(arr[0]["body"], "First comment");

    // 4. PATCH /v1/comments/{comment_id} → 200 + updated body.
    let (status, updated_json) = patch_json(
        app.clone(),
        &token,
        &format!("/v1/comments/{comment_id}"),
        r#"{"body":"Edited comment"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH comment should return 200");
    assert_eq!(updated_json["body"], "Edited comment");

    // 5. DELETE /v1/comments/{comment_id} → 204.
    let status = delete_req(app.clone(), &token, &format!("/v1/comments/{comment_id}")).await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "DELETE comment should return 204"
    );

    // 6. GET after delete → empty list (soft-delete excluded from projection).
    let (status, list_after) = get_json(
        app.clone(),
        &token,
        &format!("/v1/tasks/{task_id}/comments"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        list_after.as_array().unwrap().len(),
        0,
        "deleted comment must not appear in list"
    );

    // 7. Verify event log contains all four expected event kinds.
    let all_events = store.load_since(0, 100).await.unwrap();
    let kinds: Vec<&str> = all_events.iter().map(|e| e.kind()).collect();
    assert!(
        kinds.contains(&"task_created"),
        "event log must contain task_created"
    );
    assert!(
        kinds.contains(&"comment_added"),
        "event log must contain comment_added"
    );
    assert!(
        kinds.contains(&"comment_edited"),
        "event log must contain comment_edited"
    );
    assert!(
        kinds.contains(&"comment_deleted"),
        "event log must contain comment_deleted"
    );
}

// ── §3.8.8: optional Comment.kind ─────────────────────────────────────────────

#[tokio::test]
async fn comment_kind_default_is_none_and_research_round_trips() {
    let h = test_app().await;
    let app = h.router.clone();
    let token = h.admin_token.clone();

    // Create a task.
    let (_, events_json) = post_json(
        app.clone(),
        &token,
        "/v1/commands",
        r#"{"command":{"type":"create_task","task":{"title":"kind task"}}}"#,
    )
    .await;
    let task_id = events_json["data"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|e| {
            let p = e.get("payload")?;
            if p.get("type")?.as_str()? == "task_created" {
                p.get("task")?.get("id")?.as_str().map(str::to_owned)
            } else {
                None
            }
        })
        .expect("task_created event must contain task.id");

    // (a) POST without kind → 201, response omits kind (None).
    let (status, c1) = post_json(
        app.clone(),
        &token,
        &format!("/v1/tasks/{task_id}/comments"),
        r#"{"body":"no kind"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(
        c1.get("kind").is_none(),
        "kind should be omitted when None, got: {c1}"
    );

    // (b) POST with kind="Research" (PascalCase, matching task spec) →
    //     201, response carries `kind: "research"`.
    let (status, c2) = post_json(
        app.clone(),
        &token,
        &format!("/v1/tasks/{task_id}/comments"),
        r#"{"body":"saw paper X","kind":"Research"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        c2.get("kind").and_then(|v| v.as_str()),
        Some("research"),
        "kind must round-trip canonical snake_case, got: {c2}"
    );

    // (c) POST with kind="bogus" → 400 validation error.
    let (status, _err) = post_json(
        app.clone(),
        &token,
        &format!("/v1/tasks/{task_id}/comments"),
        r#"{"body":"bad","kind":"bogus"}"#,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "unknown kind must yield HTTP 400"
    );

    // (d) Listing the task's comments shows kind on the research entry and
    //     no kind on the unclassified one.
    let (status, list_json) = get_json(
        app.clone(),
        &token,
        &format!("/v1/tasks/{task_id}/comments"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let arr = list_json.as_array().unwrap();
    assert_eq!(
        arr.len(),
        2,
        "two successful comments expected, got: {arr:?}"
    );
    let kinds: Vec<Option<&str>> = arr
        .iter()
        .map(|c| c.get("kind").and_then(|v| v.as_str()))
        .collect();
    assert!(
        kinds.contains(&None),
        "one comment must have kind=None, got: {kinds:?}"
    );
    assert!(
        kinds.contains(&Some("research")),
        "one comment must have kind=research, got: {kinds:?}"
    );
}

#[tokio::test]
async fn keyed_intent_rolls_back_partial_writes_and_replays_the_original_response() {
    use serde_json::json;
    // The child exits inside the SQLite trigger, before Rust can unwind or roll back.
    if let Ok(path) = std::env::var("IDEM_TEST_CRASH_DB") {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .collation("intent_test_crash", |_, _| std::process::exit(86));
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let child = common::TestAppBuilder::default()
            .build_with_pool(pool)
            .await;
        let trigger = format!(
            "CREATE TEMP TRIGGER fail {} BEGIN SELECT 'a' COLLATE intent_test_crash = 'b'; END",
            std::env::var("IDEM_TEST_TRIGGER").unwrap()
        );
        sqlx::query(&trigger).execute(&child.pool).await.unwrap();
        post_json(
            child.router,
            &std::env::var("IDEM_TEST_TOKEN").unwrap(),
            &std::env::var("IDEM_TEST_URI").unwrap(),
            &std::env::var("IDEM_TEST_ARGS").unwrap(),
        )
        .await;
        panic!("crash point was not reached");
    }
    let path = std::env::temp_dir().join(format!("intent-crash-{}.sqlite", uuid::Uuid::new_v4()));
    let db = daruma_storage::Db::open(path.to_str().unwrap())
        .await
        .unwrap();
    let h = common::TestAppBuilder::default().build_with_db(db).await;
    let create = || {
        post_json(
            h.router.clone(),
            &h.admin_token,
            "/v1/commands",
            r#"{"command":{"type":"create_task","task":{"title":"intent","status":"todo"}}}"#,
        )
    };
    let task = create().await.1["data"][0]["payload"]["task"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let other = create().await.1["data"][0]["payload"]["task"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let url = format!("/v1/tasks/{task}/comments");
    let key = uuid::Uuid::new_v4();
    let args = json!({"body":" working ", "kind":"intent","client_command_id":key});
    let post = |body: String| {
        let uri = url.clone();
        let token = h.admin_token.clone();
        let router = h.router.clone();
        async move { post_json(router, &token, &uri, &body).await }
    };
    let journal = || async {
        sqlx::query_scalar::<_, String>("SELECT kind FROM events ORDER BY seq")
            .fetch_all(&h.pool)
            .await
            .unwrap()
    };
    let before = journal().await;
    for trigger in [
        "BEFORE UPDATE OF status ON tasks WHEN NEW.status='in_progress'",
        "BEFORE INSERT ON materialize_receipts",
    ] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "keyed_intent_rolls_back_partial_writes_and_replays_the_original_response",
            ])
            .env("IDEM_TEST_CRASH_DB", &path)
            .env("IDEM_TEST_TRIGGER", trigger)
            .env("IDEM_TEST_TOKEN", &h.admin_token)
            .env("IDEM_TEST_URI", &url)
            .env("IDEM_TEST_ARGS", args.to_string())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(86));
        assert_eq!(journal().await, before);
        assert_eq!(
            get_json(h.router.clone(), &h.admin_token, &url).await.1,
            json!([])
        );
    }
    let first = post(args.to_string()).await;
    assert_eq!(first.0, StatusCode::CREATED, "{first:?}");
    assert_eq!(first.1["body"], "working");
    let after = journal().await;
    let mut normalized = args.clone();
    normalized["body"] = json!("working");
    assert_eq!(post(normalized.to_string()).await, first);
    let ttl: i64 = sqlx::query_scalar(
        "SELECT expires_at-unixepoch() FROM materialize_receipts WHERE client_command_id=?",
    )
    .bind(key.to_string())
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert!((604790..=604800).contains(&ttl));
    for field in ["parent_id", "id"] {
        let mut different = normalized.clone();
        different[field] = json!(uuid::Uuid::new_v4());
        assert_eq!(post(different.to_string()).await.0, StatusCode::CONFLICT);
    }
    let mut progress = normalized.clone();
    progress["kind"] = json!("progress");
    assert!(post(progress.to_string()).await.0.is_client_error());
    normalized["body"] = json!("changed");
    assert_eq!(post(normalized.to_string()).await.0, StatusCode::CONFLICT);
    let other_url = format!("/v1/tasks/{other}/comments");
    assert_eq!(
        post_json(
            h.router.clone(),
            &h.admin_token,
            &other_url,
            &args.to_string()
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    for invalid in [json!(""), json!("not-a-uuid"), json!(123)] {
        let mut request = args.clone();
        request["client_command_id"] = invalid;
        assert!(post(request.to_string()).await.0.is_client_error());
    }
    let legacy = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO processed_command_ids VALUES(?,?,1,datetime('now'))")
        .bind(legacy.to_string())
        .bind(uuid::Uuid::new_v4().to_string())
        .execute(&h.pool)
        .await
        .unwrap();
    normalized["client_command_id"] = json!(legacy);
    assert_eq!(post(normalized.to_string()).await.0, StatusCode::CONFLICT);
    assert_eq!(journal().await, after);
    let unkeyed = r#"{"body":"working","kind":"intent"}"#;
    assert_eq!(
        post_json(h.router.clone(), &h.admin_token, &other_url, unkeyed)
            .await
            .0,
        StatusCode::CREATED
    );
    let control = journal().await;
    assert_eq!(&after[before.len()..], &control[after.len()..]);
    let mut next = args;
    next["client_command_id"] = json!(uuid::Uuid::new_v4());
    let second = post(next.to_string()).await;
    assert_eq!(second.0, StatusCode::CREATED);
    assert_ne!(first.1["id"], second.1["id"]);
    let settled = journal().await;
    assert_eq!(post(next.to_string()).await, second);
    assert_eq!(journal().await, settled);
    assert_eq!(settled.len() - control.len(), 2);
    for kind in ["intent", "outcome"] {
        let request = json!({"body":"working","kind":kind,"client_command_id":null});
        let first = post(request.to_string()).await;
        let second = post(request.to_string()).await;
        assert_eq!(first.0, StatusCode::CREATED);
        assert_eq!(second.0, StatusCode::CREATED);
        assert_ne!(first.1["id"], second.1["id"]);
    }
    h.pool.close().await;
    std::fs::remove_file(path).unwrap();
}
