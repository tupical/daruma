//! Token `ProjectFilter` isolation on the read paths an agent and its hooks
//! use: a token scoped to project A never sees project B's tasks, plans or
//! the project itself — neither by listing nor by id — while two tokens
//! scoped to the same project still share its task list.

use axum::http::StatusCode;
use daruma_auth::{Capabilities, Capability, ProjectFilter};
use daruma_mcp::{dispatch_request_with_profile, ApiClient, JsonRpcRequest, ToolProfile};
use daruma_shared::ProjectId;
use serde_json::{json, Value};

mod common;
use common::{json_get, json_post, mint_pat, test_app, TestApp};

fn created_id(events: &Value, kind: &str, field: &str) -> String {
    events["data"]
        .as_array()
        .expect("events array")
        .iter()
        .find_map(|event| {
            (event["payload"]["type"] == kind)
                .then(|| event["payload"][field]["id"].as_str().map(str::to_owned))
                .flatten()
        })
        .unwrap_or_else(|| panic!("{kind} event in {events}"))
}

async fn create_project(h: &TestApp, title: &str) -> String {
    let (s, ev) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/commands",
        &json!({"command": {"type": "create_project", "title": title}}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "create_project: {ev}");
    created_id(&ev, "project_created", "project")
}

async fn create_task(h: &TestApp, project_id: &str, title: &str) -> String {
    let (s, ev) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/commands",
        &json!({"command": {"type": "create_task",
            "task": {"title": title, "project_id": project_id}}})
        .to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "create_task: {ev}");
    created_id(&ev, "task_created", "task")
}

async fn create_plan(h: &TestApp, project_id: &str, title: &str) -> String {
    let (s, resp) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/plans",
        &json!({"plan": {"project_id": project_id, "title": title, "owner": {"kind": "user"}}})
            .to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create_plan: {resp}");
    let (s, list) = json_get(
        h.router.clone(),
        &h.admin_token,
        &format!("/v1/plans?project_id={project_id}&status=all"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "list plans: {list}");
    list.as_array().expect("plans array")[0]["id"]
        .as_str()
        .expect("plan id")
        .to_owned()
}

async fn token_for(h: &TestApp, project_id: &str) -> String {
    let caps = Capabilities::from(
        [
            Capability::TaskRead,
            Capability::ProjectRead,
            Capability::PlanRead,
        ]
        .into_iter(),
    );
    let only = ProjectFilter::Only {
        projects: vec![project_id.parse::<ProjectId>().expect("project id")],
    };
    mint_pat(&h.auth_store(), caps, only).await.0
}

fn ids(rows: &Value) -> Vec<String> {
    rows.as_array()
        .expect("array")
        .iter()
        .map(|row| row["id"].as_str().expect("id").to_owned())
        .collect()
}

#[tokio::test]
async fn token_scoped_to_one_project_never_sees_another_projects_work() {
    let h = test_app().await;
    let project_a = create_project(&h, "Alpha").await;
    let project_b = create_project(&h, "Beta").await;
    let task_a = create_task(&h, &project_a, "isolation alpha task").await;
    let task_b = create_task(&h, &project_b, "isolation beta task").await;
    let plan_b = create_plan(&h, &project_b, "Beta plan").await;
    let token_a = token_for(&h, &project_a).await;
    let app = || h.router.clone();

    // List without project_id — what a stop hook asks — keeps only project A.
    let (s, tasks) = json_get(app(), &token_a, "/v1/tasks?status=all").await;
    assert_eq!(s, StatusCode::OK, "{tasks}");
    assert_eq!(ids(&tasks), vec![task_a.clone()]);

    let (s, _) = json_get(
        app(),
        &token_a,
        &format!("/v1/tasks?status=all&project_id={project_b}"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "foreign project listing");

    let (s, _) = json_get(app(), &token_a, &format!("/v1/tasks/{task_b}")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "foreign task by id");
    let (s, task) = json_get(app(), &token_a, &format!("/v1/tasks/{task_a}")).await;
    assert_eq!(s, StatusCode::OK, "own task by id: {task}");

    let (s, hits) = json_get(app(), &token_a, "/v1/search?query=isolation&scope=tasks").await;
    assert_eq!(s, StatusCode::OK, "{hits}");
    let hit_tasks: Vec<String> = hits
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["task_id"].as_str().expect("task_id").to_owned())
        .collect();
    assert_eq!(
        hit_tasks,
        vec![task_a.clone()],
        "search keeps own hits only"
    );

    let (s, projects) = json_get(app(), &token_a, "/v1/projects").await;
    assert_eq!(s, StatusCode::OK, "{projects}");
    assert_eq!(ids(&projects), vec![project_a.clone()]);

    let (s, _) = json_get(
        app(),
        &token_a,
        &format!("/v1/plans?project_id={project_b}&status=all"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "foreign plan listing");
    let (s, _) = json_get(app(), &token_a, &format!("/v1/plans/{plan_b}")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "foreign plan by id");
    let (s, _) = json_get(app(), &token_a, &format!("/v1/plans/{plan_b}/progress")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "foreign plan progress");
    let (s, _) = json_get(
        app(),
        &token_a,
        &format!("/v1/ready?project_id={project_b}"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "foreign project ready queue");
}

#[tokio::test]
async fn tokens_scoped_to_the_same_project_share_its_task_list() {
    let h = test_app().await;
    let shared = create_project(&h, "Shared").await;
    let other = create_project(&h, "Other").await;
    let first = create_task(&h, &shared, "shared one").await;
    let second = create_task(&h, &shared, "shared two").await;
    create_task(&h, &other, "not shared").await;
    let alice = token_for(&h, &shared).await;
    let bob = token_for(&h, &shared).await;

    for token in [&alice, &bob] {
        let (s, tasks) = json_get(h.router.clone(), token, "/v1/tasks?status=all").await;
        assert_eq!(s, StatusCode::OK, "{tasks}");
        assert_eq!(ids(&tasks), vec![first.clone(), second.clone()]);
    }
    // A workspace-wide token is unaffected.
    let (s, tasks) = json_get(h.router.clone(), &h.admin_token, "/v1/tasks?status=all").await;
    assert_eq!(s, StatusCode::OK, "{tasks}");
    assert_eq!(ids(&tasks).len(), 3);
}

#[tokio::test]
async fn scoped_writer_cannot_read_or_overwrite_foreign_comments_or_replay_global_data() {
    let h = test_app().await;
    let a = create_project(&h, "A").await;
    let b = create_project(&h, "B").await;
    let ta = create_task(&h, &a, "own").await;
    let tb = create_task(&h, &b, "foreign").await;
    let token = mint_pat(
        &h.auth_store(),
        Capabilities::from([Capability::Admin]),
        ProjectFilter::Only {
            projects: vec![a.parse().unwrap()],
        },
    )
    .await
    .0;
    // Use explicit statements instead of reusing closures borrowing JSON buffers.
    let (status, added) = json_post(h.router.clone(), &h.admin_token, "/v1/commands", &json!({"command": {"type":"add_comment", "comment":{"task_id":tb,"body":"B confidential"}}}).to_string()).await;
    assert_eq!(status, StatusCode::OK, "{added}");
    let comment = created_id(&added, "comment_added", "comment");
    for path in [
        format!("/v1/tasks/{tb}/comments"),
        "/v1/events".into(),
        "/v1/events/origin".into(),
        "/v1/events/snapshot".into(),
        "/v1/history".into(),
        "/v1/audit/findings".into(),
    ] {
        let (status, body) = json_get(h.router.clone(), &token, &path).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        assert!(!body.to_string().contains("B confidential"));
    }
    for command in [
        json!({"type":"add_comment","comment":{"id":comment,"task_id":ta,"body":"overwrite"}}),
        json!({"type":"update_task","id":tb,"patch":{"project_id":a}}),
        json!({"type":"link_tasks","from":ta,"to":tb,"kind":"blocks"}),
    ] {
        let (status, body) = json_post(
            h.router.clone(),
            &token,
            "/v1/commands",
            &json!({"command":command}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    let (status, body) = json_get(
        h.router.clone(),
        &h.admin_token,
        &format!("/v1/tasks/{tb}/comments"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.to_string().contains("B confidential"));
    let (status, body) = json_post(
        h.router.clone(),
        &token,
        &format!("/v1/tasks/{ta}/comments"),
        &json!({"body":"own comment"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn scope_filter_precedes_pagination_and_external_key_normalization() {
    let h = test_app().await;
    let a = create_project(&h, "A").await;
    let b = create_project(&h, "B").await;
    let (s, body) = json_post(h.router.clone(), &h.admin_token, "/v1/commands", &json!({"command":{"type":"create_task","task":{"title":"private","project_id":b,"external_key":"foreign-key"}}}).to_string()).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let ta = create_task(&h, &a, "visible").await;
    let token = mint_pat(
        &h.auth_store(),
        Capabilities::from([Capability::Admin]),
        ProjectFilter::Only {
            projects: vec![a.parse().unwrap()],
        },
    )
    .await
    .0;
    let (s, page) = json_get(
        h.router.clone(),
        &token,
        "/v1/tasks?status=all&page=true&limit=1",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{page}");
    assert_eq!(page["items"][0]["id"], ta);
    assert_eq!(page["has_more"], false);
    let (s, body) = json_post(h.router.clone(), &token, "/v1/commands", &json!({"command":{"type":"create_task","task":{"title":"attack","project_id":a,"external_key":" foreign-key "}}}).to_string()).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn scoped_plan_cannot_reuse_foreign_source_metadata() {
    let h = test_app().await;
    let a = create_project(&h, "A").await;
    let b = create_project(&h, "B").await;
    let (s, body) = json_post(h.router.clone(), &h.admin_token, "/v1/commands", &json!({"command":{"type":"materialize_plan","plan":{"project_id":b,"title":"B source","owner":{"kind":"user"},"source":{"ref":"https://example.com/private","label":"B secret source"}},"tasks":[{"title":"source task"}]}}).to_string()).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let token = mint_pat(
        &h.auth_store(),
        Capabilities::from([Capability::Admin]),
        ProjectFilter::Only {
            projects: vec![a.parse().unwrap()],
        },
    )
    .await
    .0;
    let (s, body) = json_post(h.router.clone(), &token, "/v1/commands", &json!({"command":{"type":"materialize_plan","plan":{"project_id":a,"title":"A source","owner":{"kind":"user"},"source":{"ref":"https://example.com/private","note":"fill missing field"}},"tasks":[{"title":"source task"}]}}).to_string()).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert!(!body.to_string().contains("B secret source"));
}

#[tokio::test]
async fn scoped_normal_plan_lifecycle_remains_available() {
    let h = test_app().await;
    let a = create_project(&h, "A").await;
    let token = mint_pat(
        &h.auth_store(),
        Capabilities::from([Capability::Admin]),
        ProjectFilter::Only {
            projects: vec![a.parse().unwrap()],
        },
    )
    .await
    .0;
    let (s, body) = json_post(h.router.clone(), &token, "/v1/commands", &json!({"command":{"type":"materialize_plan","plan":{"project_id":a,"title":"Scoped work","owner":{"kind":"user"},"source":{"label":"Scoped request"}},"tasks":[{"title":"Implement","status":"todo"}]}}).to_string()).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let plan = created_id(&body, "plan_created", "plan");
    let task = created_id(&body, "task_created", "task");
    let (s, body) = json_post(
        h.router.clone(),
        &token,
        &format!("/v1/plans/{plan}/status"),
        &json!({"status":"active"}).to_string(),
    )
    .await;
    assert!(s.is_success(), "{body}");
    let (s, body) = json_post(
        h.router.clone(),
        &token,
        &format!("/v1/plans/{plan}/drain-next"),
        "{}",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["task_id"], task);
    for command in [
        json!({"type":"set_status","id":task,"status":"in_progress"}),
        json!({"type":"complete_task","id":task,"note":{"reason":"verified"}}),
    ] {
        let (s, body) = json_post(
            h.router.clone(),
            &token,
            "/v1/commands",
            &json!({"command":command}).to_string(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
    }
    let (s, body) = json_get(h.router.clone(), &token, &format!("/v1/tasks/{task}")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "done");
}

#[tokio::test]
async fn plan_collection_does_not_expand_a_foreign_shared_source() {
    let h = test_app().await;
    let a = create_project(&h, "A").await;
    let b = create_project(&h, "B").await;
    for (project, title) in [(&b, "B hidden source"), (&a, "A plan")] {
        let (s, body) = json_post(h.router.clone(), &h.admin_token, "/v1/commands", &json!({"command":{"type":"materialize_plan","plan":{"project_id":project,"title":title,"owner":{"kind":"user"},"source":{"ref":"https://example.com/shared-source","label":title}},"tasks":[{"title":"work"}]}}).to_string()).await;
        assert_eq!(s, StatusCode::OK, "{body}");
    }
    let token = token_for(&h, &a).await;
    let (s, body) = json_get(
        h.router.clone(),
        &token,
        &format!("/v1/plans?project_id={a}&status=all&source_chain=true"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert!(!body.to_string().contains("B hidden source"));
}

#[tokio::test]
async fn run_timeline_cannot_reveal_a_foreign_step_in_an_allowed_plan() {
    let h = test_app().await;
    let a = create_project(&h, "A").await;
    let b = create_project(&h, "B").await;
    let foreign = create_task(&h, &b, "B private task").await;
    let plan = create_plan(&h, &a, "A plan").await;
    let (s, body) = json_post(
        h.router.clone(),
        &h.admin_token,
        &format!("/v1/plans/{plan}/status"),
        &json!({"status":"active"}).to_string(),
    )
    .await;
    assert!(s.is_success(), "{body}");
    let agent = daruma_shared::AgentId::new();
    let (s, body) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/runs",
        &json!({"plan_id":plan,"agent_id":agent}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let run = body["data"]["run_id"].as_str().unwrap().to_owned();
    let (s, body) = json_post(
        h.router.clone(),
        &h.admin_token,
        &format!("/v1/runs/{run}/step/start"),
        &json!({"task_id":foreign}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let token = mint_pat(
        &h.auth_store(),
        Capabilities::from([Capability::Admin]),
        ProjectFilter::Only {
            projects: vec![a.parse().unwrap()],
        },
    )
    .await
    .0;
    for path in [
        format!("/v1/runs/{run}/timeline"),
        format!("/v1/plans/{plan}/runs"),
    ] {
        let (s, body) = json_get(h.router.clone(), &token, &path).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{path}: {body}");
        assert!(!body.to_string().contains(&foreign));
    }
}

#[tokio::test]
async fn historical_foreign_blocker_does_not_hide_own_work_but_history_stays_private() {
    let h = test_app().await;
    let a = create_project(&h, "A").await;
    let b = create_project(&h, "B").await;
    let foreign = create_task(&h, &b, "private old blocker").await;
    let (s, body) = json_post(h.router.clone(), &h.admin_token, "/v1/commands", &json!({"command":{"type":"materialize_plan","plan":{"project_id":a,"title":"own plan","owner":{"kind":"user"}},"tasks":[{"title":"own work","status":"todo"}]}}).to_string()).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let task = created_id(&body, "task_created", "task");
    let plan = created_id(&body, "plan_created", "plan");
    let (s, body) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/commands",
        &json!({"command":{"type":"link_tasks","from":foreign,"to":task,"kind":"blocks"}})
            .to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let token = mint_pat(
        &h.auth_store(),
        Capabilities::from([Capability::Admin]),
        ProjectFilter::Only {
            projects: vec![a.parse().unwrap()],
        },
    )
    .await
    .0;
    let (s, body) = json_get(h.router.clone(), &token, &format!("/v1/tasks/{task}")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["id"], task);
    assert!(!body.to_string().contains(&foreign));
    let (s, _) = json_get(
        h.router.clone(),
        &token,
        &format!("/v1/tasks/{task}/comments"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let hidden = json_get(h.router.clone(), &token, &format!("/v1/tasks/{foreign}")).await;
    let missing = daruma_shared::TaskId::new();
    let absent = json_get(h.router.clone(), &token, &format!("/v1/tasks/{missing}")).await;
    assert_eq!(hidden.0, StatusCode::FORBIDDEN);
    assert_eq!(hidden, absent);

    let (s, body) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/commands",
        &json!({"command":{"type":"complete_task","id":foreign}}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    for path in [
        format!("/v1/tasks/{task}"),
        format!("/v1/tasks/{task}/comments"),
        format!("/v1/plans/{plan}"),
    ] {
        let (s, body) = json_get(h.router.clone(), &token, &path).await;
        assert_eq!(s, StatusCode::OK, "{path}: {body}");
        assert!(!body.to_string().contains(&foreign));
    }
    let (s, body) = json_post(
        h.router.clone(),
        &token,
        "/v1/claims",
        &json!({"task_id":task,"ttl_secs":300}).to_string(),
    )
    .await;
    assert!(s.is_success(), "{body}");
    let (s, body) = json_post(
        h.router.clone(),
        &token,
        &format!("/v1/tasks/{task}/comments"),
        &json!({"body":"own progress"}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    for command in [
        json!({"type":"set_status","id":task,"status":"in_progress"}),
        json!({"type":"complete_task","id":task}),
    ] {
        let (s, body) = json_post(
            h.router.clone(),
            &token,
            "/v1/commands",
            &json!({"command":command}).to_string(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert!(!body.to_string().contains(&foreign));
    }
    for path in [
        format!("/v1/tasks/{foreign}"),
        format!("/v1/tasks/{foreign}/comments"),
        format!("/v1/tasks/{task}/activity"),
    ] {
        let (s, body) = json_get(h.router.clone(), &token, &path).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{path}: {body}");
        assert!(!body.to_string().contains(&foreign));
    }
    let (s, body) = json_post(
        h.router.clone(),
        &token,
        "/v1/commands",
        &json!({"command":{"type":"delete_task","id":task}}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert!(!body.to_string().contains(&foreign));
}

#[tokio::test]
async fn query_contract_latest_and_pagination_over_rest_and_mcp() {
    let h = test_app().await;
    let alpha = create_project(&h, "Alpha").await;
    let beta = create_project(&h, "Empty").await;
    let gamma = create_project(&h, "Gamma").await;
    let cancelled = create_task(&h, &gamma, "cancelled final").await;
    let first = create_task(&h, &alpha, "later edit").await;
    let last = create_task(&h, &alpha, "closed").await;
    let tied = create_task(&h, &alpha, "same creation instant").await;
    for (id, created, updated, status) in [
        (&cancelled, "2025-03-02", "2025-03-02", "cancelled"),
        (&tied, "2025-04-01", "2025-06-02", "todo"),
        (&first, "2025-01-01", "2025-06-01", "todo"),
        (&last, "2025-04-01", "2025-04-01", "done"),
    ] {
        sqlx::query("UPDATE tasks SET created_at=?,updated_at=?,status=? WHERE id=?")
            .bind(format!("{created}T00:00:00Z"))
            .bind(format!("{updated}T00:00:00Z"))
            .bind(status)
            .bind(id.parse::<daruma_shared::TaskId>().unwrap().to_string())
            .execute(&h.pool)
            .await
            .unwrap();
    }
    let mut q = json!({"query_version":1,"resource":"projects","scope":{"project_ids":[alpha,beta,gamma]},
        "select":["id","title"],"sort":[{"field":"id","direction":"asc"}],
        "include":{"tasks":{"select":["created_at"],"sort":[{"field":"created_at","direction":"desc"},{"field":"id","direction":"asc"}],"limit":1}}});
    let (status, rest) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/query",
        &q.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rest}");
    let items = rest["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(
        items[2],
        json!({"id":gamma,"title":"Gamma","tasks":[{"created_at":"2025-03-02T00:00:00Z"}]})
    );
    assert_eq!(
        items[0],
        json!({"id":alpha,"title":"Alpha","tasks":[{"created_at":"2025-04-01T00:00:00Z"}]})
    );
    assert_eq!(items[1], json!({"id":beta,"title":"Empty","tasks":null}));
    let addr = common::spawn_server(&h).await;
    let client = reqwest::Client::new();
    let reply:Value=client.post(format!("http://{addr}/v1/mcp?profile=full")).bearer_auth(&h.admin_token)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"daruma_query","arguments":q}}))
        .send().await.unwrap().json().await.unwrap();
    let mcp: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mcp["items"], rest["items"]);
    assert_eq!(mcp["query_hash"], rest["query_hash"]);
    let mut tie_query = q.clone();
    tie_query["include"]["tasks"]["select"] = json!(["id"]);
    let (_, tie) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/query",
        &tie_query.to_string(),
    )
    .await;
    assert_eq!(tie["items"][0]["tasks"], json!([{"id":last.min(tied)}]));
    let raw = q.to_string().replace(
        r#""query_version":1"#,
        r#""query_version":2,"query_version":1"#,
    );
    let rpc = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"daruma_query","arguments":{raw}}}}}"#
    );
    for (path, body) in [("/v1/query", raw), ("/v1/mcp?profile=full", rpc)] {
        let response = client
            .post(format!("http://{addr}{path}"))
            .bearer_auth(&h.admin_token)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_client_error(),
            "duplicate version accepted by {path}"
        );
    }
    q["limit"] = 1.into();
    let (_, page) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/query",
        &q.to_string(),
    )
    .await;
    assert_eq!(page["has_more"], true);
    q["cursor"] = page["next_cursor"].clone();
    q["limit"] = 2.into();
    let (_, next) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/query",
        &q.to_string(),
    )
    .await;
    assert_eq!(next["items"], json!([items[1], items[2]]));
    assert_eq!(next["has_more"], false);
    assert_eq!(next["next_cursor"], Value::Null);
    let scoped = token_for(&h, &alpha).await;
    let (denied, _) = json_post(h.router.clone(), &scoped, "/v1/query", &q.to_string()).await;
    assert_eq!(denied, StatusCode::FORBIDDEN);
    q["scope"] = json!({"all_visible":true});
    let (stale, _) = json_post(h.router.clone(), &scoped, "/v1/query", &q.to_string()).await;
    assert_eq!(stale, StatusCode::BAD_REQUEST);
    q.as_object_mut().unwrap().remove("cursor");
    let (_, visible) = json_post(h.router.clone(), &scoped, "/v1/query", &q.to_string()).await;
    assert_eq!(visible["items"], json!([items[0]]));
}

#[tokio::test]
async fn query_contract_dependencies_and_assignment_are_distinct() {
    let h = test_app().await;
    let project = create_project(&h, "Tournament").await;
    let source = create_task(&h, &project, "Published rules").await;
    let target = create_task(&h, &project, "Run tournament").await;
    let plan = create_plan(&h, &project, "Season").await;
    sqlx::query("UPDATE tasks SET status='done' WHERE id=?")
        .bind(source.parse::<daruma_shared::TaskId>().unwrap().to_string())
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO plan_tasks(plan_id,task_id,position,depends_on_json) VALUES(?,?,0,?)")
        .bind(plan.parse::<daruma_shared::PlanId>().unwrap().to_string())
        .bind(target.parse::<daruma_shared::TaskId>().unwrap().to_string())
        .bind(json!([source]).to_string())
        .execute(&h.pool)
        .await
        .unwrap();
    let mut q = json!({"query_version":1,"resource":"tasks","scope":{"project_ids":[project]},
        "select":["id"],"include":{"plans":{"select":["title"]}},
        "filter":{"and":[{"field":"id","op":"eq","value":target},{"field":"dependencies.none","op":"eq","value":true}]}});
    let (status, none) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/query",
        &q.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{none}");
    assert_eq!(none["items"], json!([]));
    q["filter"]["and"][1]["field"] = "dependencies.satisfied".into();
    let (status, satisfied) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/query",
        &q.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{satisfied}");
    assert_eq!(
        satisfied["items"],
        json!([{"id":target,"plans":[{"title":"Season"}]}])
    );
    q["filter"] = json!({"not":{"field":"assignee","op":"eq","value":{"self":true}}});
    let (status, error) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/query",
        &q.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
    assert!(!error.to_string().contains("Run tournament"));
}

#[tokio::test]
async fn included_plan_marks_its_owner_relative_to_the_authenticated_caller() {
    let h = test_app().await;
    let project = create_project(&h, "Shared").await;
    let (token, owner) = mint_pat(
        &h.auth_store(),
        [Capability::TaskRead, Capability::PlanRead].into(),
        ProjectFilter::Only {
            projects: vec![project.parse().unwrap()],
        },
    )
    .await;
    let colleague = token_for(&h, &project).await;
    let (status, events) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/commands",
        &json!({"command":{"type":"materialize_plan",
            "plan":{"project_id":project,"title":"Release","owner":{"kind":"user","id":owner}},
            "tasks":[{"title":"Smoke test"}]}})
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{events}");
    let task = created_id(&events, "task_created", "task");
    let q = json!({"query_version":1,"resource":"tasks","scope":{"project_ids":[project]},
        "select":["id"],"include":{"plans":{"select":["title","read_context"]}}});
    for (caller, foreign) in [(&token, false), (&colleague, true)] {
        let (status, page) = json_post(h.router.clone(), caller, "/v1/query", &q.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(
            page["items"],
            json!([{"id":task, "plans":[{"title":"Release",
                "read_context":{"root_ref":{"task":task},"access_via":"plan_membership","owner_ref":{"kind":"user","id":owner},"is_foreign":foreign}
            }]}])
        );
    }

    let (bot, _) = common::mint_with_caps(
        &h.auth_store(),
        daruma_auth::TokenKind::Bot,
        [Capability::TaskRead, Capability::PlanRead].into(),
    )
    .await;
    let (status, page) = json_post(h.router.clone(), &bot, "/v1/query", &q.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let context = &page["items"][0]["plans"][0]["read_context"];
    assert_eq!(context["owner_ref"], json!({"kind":"user","id":owner}));
    assert_eq!(context.get("is_foreign"), Some(&Value::Null));

    let plan = created_id(&events, "plan_created", "plan");
    for (stored, kind) in [
        ("user", "unknown"),
        ("workspace", "workspace"),
        ("system", "unknown"),
    ] {
        sqlx::query("UPDATE plans SET owner_json=? WHERE id=?")
            .bind(json!({"kind":stored}).to_string())
            .bind(plan.parse::<daruma_shared::PlanId>().unwrap().to_string())
            .execute(&h.pool)
            .await
            .unwrap();
        let (status, page) = json_post(h.router.clone(), &token, "/v1/query", &q.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let context = &page["items"][0]["plans"][0]["read_context"];
        assert_eq!(context["owner_ref"], json!({"kind":kind}));
        assert_eq!(context.get("is_foreign"), Some(&Value::Null));
    }
    let mut titles = q;
    titles["include"]["plans"]["select"] = json!(["title"]);
    let (status, page) =
        json_post(h.router.clone(), &token, "/v1/query", &titles.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"][0]["plans"], json!([{"title":"Release"}]));
}

#[tokio::test]
async fn anchored_readers_expose_only_content_attached_to_the_readable_task() {
    let h = test_app().await;
    let a = create_project(&h, "A").await;
    let b = create_project(&h, "B").await;
    let root = create_task(&h, &a, "Review").await;
    let hidden = create_task(&h, &b, "Private blocker").await;
    let plan = create_plan(&h, &b, "Match context").await;
    let token = mint_pat(
        &h.auth_store(),
        [
            Capability::TaskRead,
            Capability::PlanRead,
            Capability::DocumentRead,
            Capability::TaskRelationRead,
        ]
        .into(),
        ProjectFilter::Only {
            projects: vec![a.parse().unwrap()],
        },
    )
    .await
    .0;
    let attach = json!({"task_id":root}).to_string();
    let membership = format!("/v1/plans/{plan}/tasks");
    assert_eq!(
        json_post(h.router.clone(), &token, &membership, &attach)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert!(
        json_post(h.router.clone(), &h.admin_token, &membership, &attach)
            .await
            .0
            .is_success()
    );
    let (s, plans) = json_get(h.router.clone(), &token, &format!("/v1/tasks/{root}/plans")).await;
    assert_eq!(s, StatusCode::OK, "{plans}");
    assert!(ids(&plans).contains(&plan));
    for (suffix, found) in [
        (format!("&root_task_id={root}"), true),
        (String::new(), false),
    ] {
        let (s, hits) = json_get(
            h.router.clone(),
            &token,
            &format!("/v1/search?scope=plans&query=Match{suffix}"),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{hits}");
        assert_eq!(!hits.as_array().unwrap().is_empty(), found);
    }
    let (s, detail) = json_get(
        h.router.clone(),
        &token,
        &format!("/v1/plans/{plan}?root_task_id=tsk_{root}"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{detail}");
    assert_eq!(detail["plan"]["id"], plan);
    assert_eq!(
        detail["read_context"]["owner_ref"],
        json!({"kind":"unknown"})
    );
    let text = "Full markdown.\n\nSecond paragraph.";
    let (s,created) = json_post(h.router.clone(),&h.admin_token,"/v1/documents",
        &json!({"new_doc":{"kind":"interview","project_id":b,"task_id":root,"title":"Interview","content":text}}).to_string()).await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    let doc_id = created["data"]["document_id"].as_str().unwrap();
    let path = format!("/v1/documents/{doc_id}");
    let (s, doc) = json_get(
        h.router.clone(),
        &token,
        &format!("{path}?root_task_id={root}"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{doc}");
    assert_eq!(doc["document"]["content"], text);
    assert_eq!(doc["read_context"]["root_ref"]["task"], root);
    let mut link = json!({"owner":"daruma","kind":"document","id":format!("doc_{doc_id}"),
        "version":"1","relation":"attached_to","direction":"outgoing","resolution":"current"});
    assert_eq!(doc["read_context"]["owner_link"], link);
    for other in [path.clone(), format!("{path}?root_task_id={hidden}")] {
        assert_eq!(
            json_get(h.router.clone(), &token, &other).await.0,
            StatusCode::FORBIDDEN
        );
    }
    let (s, linked) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/commands",
        &json!({"command":{"type":"link_tasks","from":hidden,"to":root,"kind":"blocks"}})
            .to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{linked}");
    let (s, start) = json_get(
        h.router.clone(),
        &token,
        &format!("/v1/tasks/{root}/can_start"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{start}");
    assert_eq!(start["blockers"][0]["task_id"], hidden);
    let (s, linked) = json_get(
        h.router.clone(),
        &token,
        &format!("/v1/tasks/{hidden}?root_task_id={root}"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{linked}");
    assert_eq!(linked["id"], hidden);
    let graph = format!("/v1/workspacegraph/context?node_id=task:{root}&view=linked");
    let (s, page) = json_get(h.router.clone(), &token, &graph).await;
    assert_eq!(s, StatusCode::OK, "{page}");
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 4, "{page}");
    let document = items.iter().find(|row| row["body"] == text).unwrap();
    assert_eq!(document["read_context"]["owner_link"], link);
    let (s, result) = json_post(
        h.router.clone(),
        &h.admin_token,
        &format!("{path}/append"),
        r#"{"content":"Revision"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{result}");
    link["version"] = json!("2");
    let detail = format!("{path}?root_task_id={root}");
    for (suffix, resolution) in [
        ("", "current"),
        ("&expected_version=2", "current"),
        ("&expected_version=1", "stale"),
    ] {
        link["resolution"] = json!(resolution);
        assert_document_link(&h, &token, &graph, &detail, suffix, &link).await;
    }

    let no_docs = token_for(&h, &a).await;
    let (s, page) = json_get(h.router.clone(), &no_docs, &graph).await;
    assert_eq!(s, StatusCode::OK, "{page}");
    assert!(!page.to_string().contains(doc_id));
    assert!(!page.to_string().contains("Interview"));
    for row in page["items"].as_array().unwrap() {
        assert_ne!(row["kind"], "document");
        if row["kind"] == "task" {
            assert_eq!(row["read_context"]["owner_link"]["kind"], "task");
            assert_eq!(row["read_context"]["owner_link"]["id"], row["id"]);
        } else {
            assert!(row["read_context"].get("owner_link").is_none());
        }
    }
    let (s, body) = json_get(h.router.clone(), &no_docs, &detail).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(!body.to_string().contains(doc_id));
    let (s, _) = json_get(
        h.router.clone(),
        &token,
        &format!("/v1/workspacegraph/context?node_id=task:{hidden}&view=linked"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Simulate a legacy document with no recorded revisions.
    let deleted =
        sqlx::query("DELETE FROM entity_versions WHERE entity_type='document' AND entity_id=?")
            .bind(format!("doc_{doc_id}"))
            .execute(&h.pool)
            .await
            .unwrap();
    assert_eq!(deleted.rows_affected(), 2);
    link["version"] = Value::Null;
    link["resolution"] = json!("unverified");
    for suffix in ["", "&expected_version=2"] {
        assert_document_link(&h, &token, &graph, &detail, suffix, &link).await;
    }
}

async fn assert_document_link(
    h: &TestApp,
    token: &str,
    graph: &str,
    detail: &str,
    suffix: &str,
    link: &Value,
) {
    let (s, page) = json_get(h.router.clone(), token, &format!("{graph}{suffix}")).await;
    assert_eq!(s, StatusCode::OK, "{page}");
    assert_eq!(
        &linked_item(&page, "document")["read_context"]["owner_link"],
        link
    );
    let (s, doc) = json_get(h.router.clone(), token, &format!("{detail}{suffix}")).await;
    assert_eq!(s, StatusCode::OK, "{doc}");
    assert_eq!(&doc["read_context"]["owner_link"], link);
}

fn linked_item<'a>(page: &'a Value, kind: &str) -> &'a Value {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == kind)
        .unwrap_or_else(|| panic!("no {kind} in {page}"))
}

#[tokio::test]
async fn linked_first_edges_are_stable_across_cycles_and_budget_pages() {
    let h = test_app().await;
    let project = create_project(&h, "Graph").await;
    let root = create_task(&h, &project, "Root").await;
    let before = create_task(&h, &project, "Before").await;
    let after = create_task(&h, &project, "After").await;
    let leaf = create_task(&h, &project, "Leaf").await;
    let tie = create_task(&h, &project, "Tie").await;
    let token = &h.admin_token;
    for (from, to, kind) in [
        (&before, &root, "blocks"),
        (&root, &after, "blocks"),
        (&after, &leaf, "duplicates"),
        (&root, &leaf, "relates_to"),
        (&root, &tie, "blocks"),
        (&before, &tie, "duplicates"),
    ] {
        let (s, result) = json_post(
            h.router.clone(),
            token,
            "/v1/commands",
            &json!({"command":{"type":"link_tasks","from":from,"to":to,"kind":kind}}).to_string(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{result}");
    }
    let (s, result) = json_post(
        h.router.clone(),
        token,
        "/v1/commands",
        &json!({"command":{"type":"add_comment","comment":{"task_id":leaf,"body":"Note"}}})
            .to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{result}");
    let comment = created_id(&result, "comment_added", "comment");

    let base =
        format!("/v1/workspacegraph/context?node_id=task:{root}&view=linked&expected_version=1");
    let (s, error) = json_get(h.router.clone(), token, &format!("{base}&budget=1023")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        error
            .to_string()
            .contains("budget must be 1024..65536 bytes"),
        "{error}"
    );

    let (s, full) = json_get(h.router.clone(), token, &base).await;
    assert_eq!(s, StatusCode::OK, "{full}");
    let rows = full["items"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    for (id, kind, relation, direction) in [
        (format!("tsk_{root}"), "task", "self", "outgoing"),
        (format!("tsk_{before}"), "task", "blocks", "incoming"),
        (format!("tsk_{after}"), "task", "blocks", "outgoing"),
        (format!("tsk_{leaf}"), "task", "blocks", "outgoing"),
        (format!("tsk_{tie}"), "task", "blocks", "incoming"),
        (
            format!("cmt_{comment}"),
            "comment",
            "comment_on",
            "outgoing",
        ),
    ] {
        let row = rows.iter().find(|row| row["id"] == id).unwrap();
        assert_eq!(
            row["read_context"]["owner_link"],
            json!({
                "owner":"daruma","kind":kind,"id":id,"version":null,
                "relation":relation,"direction":direction,"resolution":"unverified"
            })
        );
    }
    let first = format!("{base}&budget=1024");
    let mut url = first.clone();
    let mut seen = Vec::new();
    loop {
        let (s, page) = json_get(h.router.clone(), token, &url).await;
        assert_eq!(s, StatusCode::OK, "{page}");
        assert!(page.to_string().len() <= 1024);
        let items = page["items"].as_array().unwrap();
        assert!(!items.is_empty());
        seen.extend_from_slice(items);
        assert!(seen.len() <= rows.len());
        if page["has_more"] == false {
            assert!(page["next_cursor"].is_null());
            break;
        }
        let mut cursor = reqwest::Url::parse("http://localhost/").unwrap();
        cursor
            .query_pairs_mut()
            .append_pair("cursor", page["next_cursor"].as_str().unwrap());
        url = format!("{first}&{}", cursor.query().unwrap());
    }
    assert_eq!(&seen, rows);
}

#[tokio::test]
async fn plan_root_hides_foreign_source_across_shared_task() {
    let h = test_app().await;
    let a = create_project(&h, "A").await;
    let b = create_project(&h, "B").await;
    let c = create_project(&h, "C").await;
    let p = create_plan(&h, &a, "P").await;
    let t = create_task(&h, &b, "T").await;
    let q = create_plan(&h, &c, "Q").await;
    for plan in [&p, &q] {
        let (s, body) = json_post(
            h.router.clone(),
            &h.admin_token,
            &format!("/v1/plans/{plan}/tasks"),
            &json!({"task_id":t}).to_string(),
        )
        .await;
        assert!(s.is_success(), "{body}");
    }
    let graph = format!("/v1/workspacegraph/context?node_id=plan:{p}&view=linked");
    let task_graph = format!("/v1/workspacegraph/context?node_id=task:{t}&view=linked");
    let reader = token_for(&h, &a).await;
    let task_reader = token_for(&h, &b).await;
    for source in ["note:private", "self://private"] {
        sqlx::query("UPDATE plans SET source_ref=? WHERE id=?")
            .bind(source)
            .bind(format!("pln_{q}"))
            .execute(&h.pool)
            .await
            .unwrap();
        let (s, page) = json_get(h.router.clone(), &reader, &graph).await;
        assert_eq!(s, StatusCode::OK, "{page}");
        assert!(!page.to_string().contains(source));
        let rows = page["items"].as_array().unwrap();
        let foreign = rows.iter().find(|r| r["id"] == format!("pln_{q}")).unwrap();
        assert!(foreign["read_context"].get("owner_link").is_none());
        let root = rows.iter().find(|r| r["id"] == format!("pln_{p}")).unwrap();
        assert_eq!(root["read_context"]["owner_link"]["relation"], "self");
        let task = &linked_item(&page, "task")["read_context"]["owner_link"];
        assert_eq!(task["relation"], "plan_task");
        assert_eq!(task["direction"], "outgoing");

        for (token, path) in [(&h.admin_token, &graph), (&task_reader, &task_graph)] {
            let (s, page) = json_get(h.router.clone(), token, path).await;
            assert_eq!(s, StatusCode::OK, "{page}");
            let foreign = page["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == format!("pln_{q}"))
                .unwrap();
            assert_eq!(
                foreign["read_context"]["owner_link"],
                json!({
                    "owner":"daruma","kind":"source","id":source,"version":null,
                    "relation":"derived_from","direction":"outgoing","resolution":"unverified"
                })
            );
        }
    }
}

#[tokio::test]
async fn linked_plan_source_requires_a_readable_plan() {
    let h = test_app().await;
    let project = create_project(&h, "Source").await;
    let source = "https://example.com/issues/42";
    let (s, events) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/commands",
        &json!({"command":{"type":"materialize_plan",
            "plan":{"project_id":project,"title":"Import","owner":{"kind":"user"},
                    "source":{"ref":source,"note":"private source metadata"}},
            "tasks":[{"title":"Review"}]}})
        .to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{events}");
    let task = created_id(&events, "task_created", "task");
    let plan = created_id(&events, "plan_created", "plan");
    let graph = format!("/v1/workspacegraph/context?node_id=task:{task}&view=linked");
    let reader = token_for(&h, &project).await;
    let (s, page) = json_get(h.router.clone(), &reader, &graph).await;
    assert_eq!(s, StatusCode::OK, "{page}");
    assert_eq!(
        linked_item(&page, "plan")["read_context"]["owner_link"],
        json!({"owner":"external","kind":"source","id":source,"version":null,
            "relation":"derived_from","direction":"outgoing","resolution":"unverified"})
    );
    assert!(!page.to_string().contains("private source metadata"));
    let (s, detail) = json_get(
        h.router.clone(),
        &reader,
        &format!("/v1/plans/{plan}?root_task_id={task}"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["read_context"]["owner_link"],
        linked_item(&page, "plan")["read_context"]["owner_link"]
    );

    let (tasks_only, _) = mint_pat(
        &h.auth_store(),
        [Capability::TaskRead].into(),
        ProjectFilter::All,
    )
    .await;
    let (s, page) = json_get(h.router.clone(), &tasks_only, &graph).await;
    assert_eq!(s, StatusCode::OK, "{page}");
    assert!(!page.to_string().contains(source));
    assert!(!page.to_string().contains(&plan));

    let other = create_project(&h, "Other").await;
    let outsider = token_for(&h, &other).await;
    let plan_graph = format!("/v1/workspacegraph/context?node_id=plan:{plan}&view=linked");
    for path in [graph, plan_graph] {
        let (s, body) = json_get(h.router.clone(), &outsider, &path).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
        assert!(!body.to_string().contains(source));
        assert!(!body.to_string().contains(&plan));
    }
}

#[tokio::test]
async fn linked_artifact_tags_are_unverified_and_deprecated_items_are_omitted() {
    let h = test_app().await;
    let project = create_project(&h, "Release").await;
    let task = create_task(&h, &project, "Build").await;
    let uri = "artifact://build/output";
    let (s, result) = json_post(
        h.router.clone(),
        &h.admin_token,
        "/v1/artifacts",
        &json!({"title":"Output","uri":uri,"task_id":task,"project_id":project}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{result}");
    let id = result["data"]["artifact"]["id"].as_str().unwrap();
    let graph = format!("/v1/workspacegraph/context?node_id=task:{task}&view=linked");
    let reader = token_for(&h, &project).await;
    let (s, page) = json_get(h.router.clone(), &reader, &graph).await;
    assert_eq!(s, StatusCode::OK, "{page}");
    let mut link = json!({"owner":"daruma","kind":"artifact","id":format!("art_{id}"),
        "version":null,"relation":"attached_to","direction":"outgoing","resolution":"unverified"});
    assert_eq!(
        linked_item(&page, "artifact")["read_context"]["owner_link"],
        link
    );

    let daruma_storage::ReserveOutcome::Reserved { leases } = h
        .state
        .work_leases
        .try_reserve_targets(
            h.admin_agent_id,
            task.parse().unwrap(),
            None,
            vec![uri.into()],
            daruma_domain::LeaseMode::Exclusive,
            chrono::Duration::minutes(5),
        )
        .await
        .unwrap()
    else {
        panic!("artifact lease was not reserved")
    };
    for (tag, suffix) in [
        (Some("v1.2"), ""),
        (Some("v1.2"), "&expected_version=v1.2"),
        (Some("v1.2"), "&expected_version=v1.1"),
        (None, "&expected_version=v1.2"),
    ] {
        let (s, result) = json_post(
            h.router.clone(),
            &h.admin_token,
            &format!("/v1/artifacts/{id}/commit-write"),
            &json!({"fencing_token":leases[0].fencing_token,"version":tag}).to_string(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{result}");
        let (s, page) = json_get(h.router.clone(), &reader, &format!("{graph}{suffix}")).await;
        assert_eq!(s, StatusCode::OK, "{page}");
        link["version"] = json!(tag);
        assert_eq!(
            linked_item(&page, "artifact")["read_context"]["owner_link"],
            link
        );
    }
    let (s, result) = json_post(
        h.router.clone(),
        &h.admin_token,
        &format!("/v1/artifacts/{id}/deprecate"),
        r#"{"reason":"retired"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{result}");
    let (s, page) = json_get(h.router.clone(), &reader, &graph).await;
    assert_eq!(s, StatusCode::OK, "{page}");
    assert!(!page.to_string().contains(id), "{page}");
}

async fn dispatch(client: &ApiClient, name: &str, arguments: Value) -> Value {
    let req = JsonRpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(1)),
        method: "tools/call".into(),
        params: Some(json!({ "name": name, "arguments": arguments })),
    };
    let resp = dispatch_request_with_profile(client, ToolProfile::Full, req)
        .await
        .unwrap();
    assert!(resp.error.is_none(), "tool {name}: {:?}", resp.error);
    resp.result.unwrap()
}

async fn call_tool(client: &ApiClient, name: &str, arguments: Value) -> Value {
    let result = dispatch(client, name, arguments).await;
    assert_ne!(result["isError"], true, "tool {name} failed: {result}");
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn scoped_append_controls() {
    let h = test_app().await;
    let base = format!("http://{}", common::spawn_server(&h).await);
    let admin = ApiClient::new(base.clone(), h.admin_token.clone());
    let project_a = create_project(&h, "A").await;
    let project_b = create_project(&h, "B").await;
    let materialize = "daruma_plan_materialize";
    let plan_a = call_tool(
        &admin,
        materialize,
        json!({
            "plan":{"title":"A","project_id":project_a}, "tasks":[{"title":"Seed A"}]
        }),
    )
    .await;
    let plan_b = call_tool(&admin, materialize, json!({
        "plan":{"title":"B","project_id":project_b},
        "tasks":[{"key":"start","title":"Start B","blocks":["end"]},{"key":"end","title":"End B"}]
    })).await;
    let (token, _) = mint_pat(
        &h.auth_store(),
        [
            Capability::TaskRead,
            Capability::TaskWrite,
            Capability::PlanRead,
            Capability::PlanWrite,
            Capability::ProjectRead,
            Capability::TaskRelationWrite,
        ]
        .into(),
        ProjectFilter::Only {
            projects: vec![project_a.parse().unwrap()],
        },
    )
    .await;
    let scoped = ApiClient::new(base, token);
    let append = |id: &Value| {
        json!({
            "plan":{"id":id},
            "tasks":[{"key":"prepare","title":"Prepare A"},
                     {"key":"finish","title":"Finish A","depends_on":["prepare"]}]
        })
    };
    let count = || sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM events").fetch_one(&h.pool);
    let before = count().await.unwrap();
    for id in [
        &plan_b["plan_id"],
        &json!("bad-id"),
        &json!(uuid::Uuid::new_v4()),
    ] {
        let result = dispatch(&scoped, materialize, append(id)).await;
        assert_eq!(result["isError"], true, "append to {id}: {result}");
        assert_eq!(
            count().await.unwrap(),
            before,
            "append to {id} wrote events"
        );
    }
    let added = call_tool(&scoped, materialize, append(&plan_a["plan_id"])).await;
    assert_eq!(added["plan_id"], plan_a["plan_id"]);
    let a = &added["task_ids_by_key"];
    let b = &plan_b["task_ids_by_key"];
    for (plan, project, mut expected, edges) in [
        (
            &plan_a,
            &project_a,
            vec![&plan_a["task_ids"][0], &a["prepare"], &a["finish"]],
            json!([{"from":a["prepare"],"to":a["finish"],"kind":"depends_on"}]),
        ),
        (
            &plan_b,
            &project_b,
            vec![&b["start"], &b["end"]],
            json!([{"from":b["start"],"to":b["end"],"kind":"blocks"}]),
        ),
    ] {
        let graph = call_tool(
            &admin,
            "daruma_plan_graph",
            json!({"plan_id":plan["plan_id"]}),
        )
        .await;
        let tasks = call_tool(
            &admin,
            "daruma_plan_get",
            json!({"id":plan["plan_id"],"view":"tasks"}),
        )
        .await;
        assert_eq!(graph["edges"], edges);
        expected.sort_by_key(|id| id.as_str().unwrap());
        assert!(expected.windows(2).all(|pair| pair[0] != pair[1]));
        for rows in [&graph["nodes"], &tasks["tasks"]] {
            let mut actual: Vec<_> = rows
                .as_array()
                .unwrap()
                .iter()
                .map(|row| &row["task_id"])
                .collect();
            actual.sort_by_key(|id| id.as_str().unwrap());
            assert_eq!(actual, expected);
        }
        for id in expected {
            let task = call_tool(&admin, "daruma_get", json!({"id":id})).await;
            assert_eq!(&task["id"], id);
            assert_eq!(task["project_id"], *project);
        }
    }
}
