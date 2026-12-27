use axum::{
    extract::Path,
    http::HeaderMap,
    routing::{get, post},
    Json, Router,
};
use daruma_mcp::{logical_identity::bind, ApiClient};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const W1: &str = "00000000-0000-4000-8000-000000000010";
const W2: &str = "00000000-0000-4000-8000-000000000020";

fn principal(h: &HeaderMap) -> (&str, &str) {
    assert!(!h.contains_key("x-daruma-logical-agent-id"));
    let account = match h["authorization"].to_str().unwrap() {
        "Bearer synthetic-a" | "Bearer renewed-a" => "a@example.test",
        "Bearer synthetic-b" => "b@example.test",
        _ => panic!("unexpected authorization"),
    };
    (account, h["x-daruma-workspace-id"].to_str().unwrap())
}

#[tokio::test]
async fn bootstrap_separates_account_and_workspace_and_reuses_on_switch_back() {
    let registered = Arc::new(Mutex::new(Vec::new()));
    let posts = registered.clone();
    let gets = registered.clone();
    let app = Router::new()
        .route(
            "/v1/cloud/session",
            get(|h: HeaderMap| async move {
                Json(json!({"workspace_id":principal(&h).1,"workspace_slug":"demo"}))
            }),
        )
        .route(
            "/v1/mcp",
            post(|h: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(body["params"]["name"], "daruma_workspace_info");
                let info = json!({"account":{"email":principal(&h).0},"workspace":{"slug":"demo"}});
                Json(json!({"result":{"content":[{"text":info.to_string()}]}}))
            }),
        )
        .route(
            "/v1/cloud/agents",
            post(move |h: HeaderMap, Json(body): Json<Value>| async move {
                let (a, w) = principal(&h);
                let id = Uuid::new_v4();
                posts.lock().unwrap().push((
                    a.to_owned(),
                    w.to_owned(),
                    body["binding_id"].clone(),
                    id,
                ));
                Json(json!({"id":id}))
            }),
        )
        .route(
            "/v1/cloud/agents/{id}",
            get(move |h: HeaderMap, Path(id): Path<String>| async move {
                let (a, w) = principal(&h);
                assert!(
                    gets.lock()
                        .unwrap()
                        .iter()
                        .any(|(account, ws, _, saved)| account == a
                            && ws == w
                            && saved.to_string() == id),
                    "foreign selector"
                );
                Json(json!({"id":id}))
            }),
        );
    let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let deployment = format!("http://{}", second.local_addr().unwrap());
    let other_app = app.clone();
    let second_server = tokio::spawn(async move { axum::serve(second, other_app).await.unwrap() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = std::env::temp_dir().join(format!("logical-scope-{}", Uuid::new_v4()));
    let run = |token: &str, ws: &str| {
        bind(
            ApiClient::new(&url, token).with_workspace_id(ws),
            &root,
            "builder",
            "Builder",
            None,
        )
    };
    let (first, parallel) = tokio::join!(run("synthetic-a", W1), run("synthetic-a", W1));
    let a = first.unwrap().logical_agent_id();
    assert_eq!(a, parallel.unwrap().logical_agent_id());
    // Simulate an unresolved lock in A. B must not wait on it.
    let path = std::fs::read_dir(&root)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let lock = path.with_extension("lock");
    std::fs::write(&lock, "busy").unwrap();
    let b = tokio::time::timeout(std::time::Duration::from_secs(5), run("synthetic-b", W1))
        .await
        .unwrap()
        .unwrap()
        .logical_agent_id();
    std::fs::remove_file(lock).unwrap();
    let other = run("synthetic-a", W2).await.unwrap().logical_agent_id();
    assert!(a != b && a != other && b != other);
    let other_origin = bind(
        ApiClient::new(deployment, "synthetic-a").with_workspace_id(W1),
        &root,
        "builder",
        "Builder",
        None,
    )
    .await
    .unwrap();
    assert_ne!(a, other_origin.logical_agent_id());
    let back = bind(
        ApiClient::new(format!("{url}/"), "renewed-a").with_workspace_id(W1),
        &root,
        "builder",
        "Builder",
        None,
    )
    .await
    .unwrap();
    assert_eq!(a, back.logical_agent_id());
    std::fs::write(&path, "partial").unwrap();
    assert!(run("synthetic-a", W1).await.is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), "partial");
    let rows = registered.lock().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows.iter()
            .map(|r| r.2.as_str().unwrap())
            .collect::<std::collections::HashSet<_>>()
            .len(),
        4
    );
    for file in std::fs::read_dir(&root).unwrap() {
        let raw = std::fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(!raw.contains("synthetic") && !raw.contains("example.test"));
    }
    std::fs::remove_dir_all(root).unwrap();
    server.abort();
    second_server.abort();
}

#[tokio::test]
async fn unverified_context_or_legacy_state_never_selects_or_registers() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let app = Router::new().fallback(move |req: axum::extract::Request| async move {
        let path = req.uri().path();
        seen.lock().unwrap().push(path.to_owned());
        Json(match path {
            "/v1/cloud/session" => json!({"workspace_id": W1, "workspace_slug":"demo"}),
            _ => json!({"result":{"content":[{"text":"{}"}]}}),
        })
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = std::env::temp_dir().join(format!("logical-denied-{}", Uuid::new_v4()));
    for (token, ws) in [("", W1), ("synthetic-a", W2), ("synthetic-a", W1)] {
        assert!(bind(
            ApiClient::new(&url, token).with_workspace_id(ws),
            &root,
            "builder",
            "Builder",
            Some(Uuid::new_v4())
        )
        .await
        .is_err());
    }
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    let legacy = json!({"version":1,"server":url,"binding_id":Uuid::new_v4(),"logical_agent_id":Uuid::new_v4()}).to_string();
    let old = root.join("builder.json");
    std::fs::write(&old, &legacy).unwrap();
    assert!(bind(
        ApiClient::new(&url, "synthetic-a"),
        &root,
        "builder",
        "Builder",
        None
    )
    .await
    .is_err());
    assert_eq!(std::fs::read_to_string(old).unwrap(), legacy);
    assert_eq!(
        *calls.lock().unwrap(),
        ["/v1/cloud/session", "/v1/cloud/session", "/v1/mcp"]
    );
    std::fs::remove_dir_all(root).unwrap();
    server.abort();
}
