//! Repo scope bindings end-to-end (migration 0046): REST surface
//! (`GET/PUT /v1/repo-scopes`) plus server-mode MCP resolution — a hosted
//! session with no local workspace key resolves `scope_path` and
//! `daruma_project_use` against the server-side table.

mod common;

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use common::{json_get, json_post, spawn_server, test_app, TestAppBuilder};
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

async fn create_project(app: &Router, token: &str, title: &str) -> String {
    let (s, ev) = json_post(
        app.clone(),
        token,
        "/v1/commands",
        &format!(r#"{{"command":{{"type":"create_project","title":"{title}"}}}}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "create_project failed: {ev}");
    ev["data"]
        .as_array()
        .expect("data array")
        .iter()
        .find_map(|e| {
            let p = e.get("payload")?;
            if p.get("type")?.as_str()? == "project_created" {
                p.get("project")?.get("id")?.as_str().map(str::to_owned)
            } else {
                None
            }
        })
        .expect("project id")
}

#[tokio::test]
async fn put_get_and_remove_bindings() {
    let app = test_app().await;
    let token = app.admin_token.clone();
    let project_id = create_project(&app.router, &token, "Repo Scopes").await;

    // Unknown project is rejected.
    let (s, _) = json_method(
        app.router.clone(),
        Method::PUT,
        &token,
        "/v1/repo-scopes",
        Some(r#"{"scope_path":"/tmp/rs-test/app","project_id":"019e0000-0000-7000-8000-000000000000"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Empty scope_path is rejected.
    let (s, _) = json_method(
        app.router.clone(),
        Method::PUT,
        &token,
        "/v1/repo-scopes",
        Some(&format!(
            r#"{{"scope_path":"  ","project_id":"{project_id}"}}"#
        )),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Upsert (trailing slash trimmed) then list.
    let (s, body) = json_method(
        app.router.clone(),
        Method::PUT,
        &token,
        "/v1/repo-scopes",
        Some(&format!(
            r#"{{"scope_path":"/tmp/rs-test/app/","project_id":"{project_id}"}}"#
        )),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["scope_path"], "/tmp/rs-test/app");

    let (s, body) = json_method(
        app.router.clone(),
        Method::GET,
        &token,
        "/v1/repo-scopes",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        body,
        json!([{ "scope_path": "/tmp/rs-test/app", "project_id": project_id }])
    );

    // project_id null removes the binding.
    let (s, _) = json_method(
        app.router.clone(),
        Method::PUT,
        &token,
        "/v1/repo-scopes",
        Some(r#"{"scope_path":"/tmp/rs-test/app","project_id":null}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, body) = json_method(
        app.router.clone(),
        Method::GET,
        &token,
        "/v1/repo-scopes",
        None,
    )
    .await;
    assert_eq!(body, json!([]));
}

async fn provision(addr: &std::net::SocketAddr, token: &str, scope_path: &str) -> Value {
    reqwest::Client::new()
        .post(format!("http://{addr}/v1/repo-scopes/provision"))
        .bearer_auth(token)
        .json(&json!({ "scope_path": scope_path }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn project_count(app: &Router, token: &str) -> usize {
    let (s, body) = json_get(app.clone(), token, "/v1/projects").await;
    assert_eq!(s, StatusCode::OK);
    body.as_array().map(|a| a.len()).unwrap_or(0)
}

#[tokio::test]
async fn provision_off_is_noop() {
    // Default builder → flag OFF: provision resolves nothing and creates nothing.
    let app = test_app().await;
    let token = app.admin_token.clone();
    let addr = spawn_server(&app).await;

    let out = provision(&addr, &token, "/srv/fresh/repo").await;
    assert_eq!(out["provisioned"], false, "{out}");
    assert_eq!(out["project_id"], Value::Null, "{out}");
    assert_eq!(project_count(&app.router, &token).await, 0);

    let (_, scopes) = json_get(app.router.clone(), &token, "/v1/repo-scopes").await;
    assert_eq!(scopes, json!([]), "flag off must not bind: {scopes}");
}

#[tokio::test]
async fn provision_on_creates_and_is_idempotent() {
    let app = TestAppBuilder::default()
        .auto_provision_repo_project(true)
        .build()
        .await;
    let token = app.admin_token.clone();
    let addr = spawn_server(&app).await;

    // First touch of a new repo → creates the project (title = basename) + binds.
    let first = provision(&addr, &token, "/srv/tenant/acme-api/").await;
    assert_eq!(first["provisioned"], true, "{first}");
    assert_eq!(first["scope_path"], "/srv/tenant/acme-api", "{first}");
    let project_id = first["project_id"].as_str().unwrap().to_string();
    assert_eq!(project_count(&app.router, &token).await, 1);

    let (_, projects) = json_get(app.router.clone(), &token, "/v1/projects").await;
    assert_eq!(
        projects[0]["title"], "acme-api",
        "title = basename: {projects}"
    );

    // Second call for the same path is a no-op that returns the same project.
    let again = provision(&addr, &token, "/srv/tenant/acme-api").await;
    assert_eq!(again["provisioned"], false, "{again}");
    assert_eq!(again["project_id"].as_str().unwrap(), project_id);
    assert_eq!(project_count(&app.router, &token).await, 1, "no duplicate");
}

#[tokio::test]
async fn concurrent_first_touch_creates_one_project() {
    let app = TestAppBuilder::default()
        .auto_provision_repo_project(true)
        .build()
        .await;
    let token = app.admin_token.clone();
    let addr = spawn_server(&app).await;

    // 8 concurrent first-touch calls for the same new repo.
    let mut handles = Vec::new();
    for _ in 0..8 {
        let addr = addr;
        let token = token.clone();
        handles.push(tokio::spawn(async move {
            provision(&addr, &token, "/srv/race/repo").await
        }));
    }
    let mut ids = std::collections::HashSet::new();
    for h in handles {
        let out = h.await.unwrap();
        ids.insert(out["project_id"].as_str().unwrap().to_string());
    }
    assert_eq!(ids.len(), 1, "all callers must see one project id: {ids:?}");
    assert_eq!(
        project_count(&app.router, &token).await,
        1,
        "the race must not create duplicate projects"
    );
}

#[tokio::test]
async fn mcp_list_auto_provisions_scoped_path() {
    // End-to-end: an unbound scope_path on a flag-on server provisions instead
    // of asking for project selection (done-criterion a).
    let app = TestAppBuilder::default()
        .auto_provision_repo_project(true)
        .build()
        .await;
    let token = app.admin_token.clone();
    let addr = spawn_server(&app).await;

    let listed = mcp_call(
        &addr,
        &token,
        "daruma_list",
        json!({ "status": "active", "scope_path": "/srv/auto/widget" }),
    )
    .await;
    assert!(
        listed.get("needs_project_selection").is_none(),
        "scope_path must auto-provision + resolve: {listed}"
    );

    // The binding now exists and points at a project titled after the basename.
    let (_, scopes) = json_get(app.router.clone(), &token, "/v1/repo-scopes").await;
    let arr = scopes.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{scopes}");
    assert_eq!(arr[0]["scope_path"], "/srv/auto/widget");
    assert_eq!(project_count(&app.router, &token).await, 1);
}

#[tokio::test]
async fn windows_client_paths_resolve_to_one_project() {
    // Regression: a Windows client against this Linux-hosted server had every
    // scoped call rejected ("relative `scope_path` … needs a local workspace"),
    // so no task could be created. Each spelling must also land on ONE project.
    let app = TestAppBuilder::default()
        .auto_provision_repo_project(true)
        .build()
        .await;
    let token = app.admin_token.clone();
    let addr = spawn_server(&app).await;

    for scope_path in [
        r"c:\OSPanel\domains\investprojects.local",
        "C:/OSPanel/domains/investprojects.local",
        r"C:\OSPanel\domains\investprojects.local\",
        r"c:\OSPanel\domains\investprojects.local\vendor",
    ] {
        let listed = mcp_call(
            &addr,
            &token,
            "daruma_list",
            json!({ "status": "active", "scope_path": scope_path }),
        )
        .await;
        assert!(
            listed.get("needs_project_selection").is_none(),
            "`{scope_path}` must resolve: {listed}"
        );
    }

    let (_, scopes) = json_get(app.router.clone(), &token, "/v1/repo-scopes").await;
    let arr = scopes.as_array().unwrap();
    assert_eq!(arr.len(), 1, "one canonical binding expected: {scopes}");
    assert_eq!(
        arr[0]["scope_path"],
        "C:/OSPanel/domains/investprojects.local"
    );
    assert_eq!(project_count(&app.router, &token).await, 1, "no duplicates");

    let (_, projects) = json_get(app.router.clone(), &token, "/v1/projects").await;
    assert_eq!(
        projects[0]["title"], "investprojects.local",
        "title = basename, not the whole path: {projects}"
    );
}

async fn mcp_call(addr: &std::net::SocketAddr, token: &str, name: &str, args: Value) -> Value {
    let body: Value = reqwest::Client::new()
        .post(format!("http://{addr}/v1/mcp"))
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(body["error"].is_null(), "{name} errored: {body}");
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn server_mode_mcp_resolves_scopes_from_table() {
    let app = test_app().await;
    let token = app.admin_token.clone();
    let addr = spawn_server(&app).await;
    let project_id = create_project(&app.router, &token, "Hosted Scope").await;

    // Bind via the MCP tool itself — server mode has no CWD, so an
    // absolute scope_path is required and sufficient.
    let bound = mcp_call(
        &addr,
        &token,
        "daruma_project_use",
        json!({ "project_id": project_id, "scope_path": "/srv/tenant/repo", "remote_url": null }),
    )
    .await;
    assert_eq!(bound["scope"], "/srv/tenant/repo");

    // workspace_info now reports the binding even without local state.
    let info = mcp_call(&addr, &token, "daruma_workspace_info", json!({})).await;
    let scopes = info["scopes"].as_array().unwrap();
    assert_eq!(scopes.len(), 1, "{info}");
    assert_eq!(scopes[0]["scope"], "/srv/tenant/repo");
    assert_eq!(scopes[0]["name"], "repo");
    assert_eq!(scopes[0]["project_id"], project_id.as_str());

    // daruma_list scoped by path inside the bound repo resolves the project
    // instead of asking for project selection.
    let listed = mcp_call(
        &addr,
        &token,
        "daruma_list",
        json!({ "status": "active", "scope_path": "/srv/tenant/repo/crates/api", "remote_url": null }),
    )
    .await;
    assert!(
        listed.get("needs_project_selection").is_none(),
        "scope_path must resolve the project: {listed}"
    );

    let remote = "https://Forge.example/team/repo.git";
    mcp_call(
        &addr,
        &token,
        "daruma_project_use",
        json!({"project_id":project_id,"scope_path":"/srv/tenant/repo","remote_url":remote}),
    )
    .await;
    let from_clone = mcp_call(&addr, &token, "daruma_list",
        json!({"status":"active","scope_path":"/another/clone","remote_url":"git@forge.example:team/repo.git"})).await;
    assert_eq!(from_clone, listed);
    for unknown in [
        "https://forge.example/other/repo",
        "file:///srv/tenant/repo",
    ] {
        mcp_tool_error(
            &addr,
            &token,
            "daruma_list",
            json!({"scope_path":"/srv/tenant/repo","remote_url":unknown}),
        )
        .await;
    }
    let other = create_project(&app.router, &token, "Second project").await;
    mcp_call(
        &addr,
        &token,
        "daruma_project_use",
        json!({"project_id":other,"scope_path":"/second","remote_url":remote}),
    )
    .await;
    let error = mcp_tool_error(
        &addr,
        &token,
        "daruma_list",
        json!({"scope_path":"/second","remote_url":remote}),
    )
    .await;
    assert!(error.contains("choose an explicit project_id"), "{error}");
    // A path outside any binding still fails loudly.
    let body: Value = reqwest::Client::new()
        .post(format!("http://{addr}/v1/mcp"))
        .bearer_auth(&token)
        .json(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "daruma_list",
                        "arguments": { "status": "active", "scope_path": "/srv/other" } }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // A failed tool call is a `CallToolResult` with `isError: true`, not a
    // JSON-RPC error (docs/mcp: tool-error protocol).
    assert_eq!(body["result"]["isError"], true, "got: {body}");
    let msg = body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(msg.contains("no daruma scope configured"), "got: {body}");
}

/// Text of a tool call that must fail with `isError: true`.
async fn mcp_tool_error(
    addr: &std::net::SocketAddr,
    token: &str,
    name: &str,
    args: Value,
) -> String {
    let body: Value = reqwest::Client::new()
        .post(format!("http://{addr}/v1/mcp"))
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["result"]["isError"], true, "{name} must fail: {body}");
    body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn hosted_project_selection_hint_binds_and_resolves() {
    // The needs_project_selection hint must work as given in a hosted session:
    // with no local workspace key `project_id` alone cannot bind, the
    // suggested absolute `scope_path` does, and later calls resolve through it.
    let app = test_app().await;
    let token = app.admin_token.clone();
    let addr = spawn_server(&app).await;
    let project_id = create_project(&app.router, &token, "Hint Target").await;

    let selection = mcp_call(&addr, &token, "daruma_list", json!({ "status": "active" })).await;
    assert_eq!(selection["needs_project_selection"], true, "{selection}");
    let next_tool = &selection["next_tool"];
    assert_eq!(next_tool["name"], "daruma_project_use");
    assert_eq!(
        next_tool["arguments"]["scope_path"],
        "<absolute_repo_root_path>"
    );

    let without_scope = mcp_tool_error(
        &addr,
        &token,
        "daruma_project_use",
        json!({ "project_id": project_id }),
    )
    .await;
    assert!(
        without_scope.contains("no local workspace"),
        "{without_scope}"
    );

    let mut arguments = next_tool["arguments"].clone();
    arguments["project_id"] = json!(project_id);
    arguments["scope_path"] = json!("/srv/tenant/hinted");
    // `scope` itself may be stripped from the reply as request echo; the
    // stored binding is the outcome that matters.
    let bound = mcp_call(&addr, &token, "daruma_project_use", arguments).await;
    assert_eq!(bound["project_id"], project_id.as_str());
    let (_, scopes) = json_get(app.router.clone(), &token, "/v1/repo-scopes").await;
    let scopes = scopes.as_array().unwrap();
    assert_eq!(scopes.len(), 1, "{scopes:?}");
    assert_eq!(scopes[0]["scope_path"], "/srv/tenant/hinted");
    assert_eq!(scopes[0]["project_id"], project_id.as_str());

    let listed = mcp_call(
        &addr,
        &token,
        "daruma_list",
        json!({ "status": "active", "scope_path": "/srv/tenant/hinted" }),
    )
    .await;
    assert!(
        listed.get("needs_project_selection").is_none(),
        "the bound scope_path must resolve: {listed}"
    );
}
