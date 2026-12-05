//! Task 01a14418-…-e972af88e2c4 — corporate-game reproduction of concurrent
//! retries that share one `client_command_id`, driven over a real inline HTTP
//! server: the game's bot module posts `/v1/commands`, an agent calls MCP
//! `daruma_link`.
//!
//! Before the fix the idempotency key was written only after the mutation ran,
//! so a burst of retries (flaky network, client timeout) executed the command
//! once per retry.
//!
//! Expected (stated before execution):
//! 1. six concurrent `create_task` retries with one ccid → all six succeed
//!    with one `event_id`, and the project holds exactly one such task;
//! 2. a `create_task` blocked by a `task.created` rule does not consume its
//!    ccid: after evidence is submitted the retry with the same ccid runs
//!    and creates the task;
//! 3. six concurrent `daruma_link` calls with one ccid → one relation, one
//!    `task.linked` event; `daruma_relations` lists a single `blocks` edge.

use daruma_mcp::{dispatch_request_with_profile, ApiClient, JsonRpcRequest, ToolProfile};
use serde_json::{json, Value};

mod common;
use common::{spawn_server, TestAppBuilder};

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

/// The `unblock` array a `rule_blocked` error ends with.
fn unblock_hints(err: &str) -> Vec<Value> {
    let body: Value = err
        .find('{')
        .and_then(|at| serde_json::from_str(&err[at..]).ok())
        .unwrap_or_else(|| panic!("error must carry a JSON body: {err}"));
    let message = body["error"]["message"].as_str().unwrap_or_default();
    let (_, suffix) = message
        .rsplit_once(" | unblock: ")
        .unwrap_or_else(|| panic!("blocked error must carry an unblock hint: {err}"));
    serde_json::from_str(suffix).unwrap_or_else(|e| panic!("unblock JSON ({e}): {suffix}"))
}

async fn count(pool: &sqlx::SqlitePool, sql: &str, bind: &str) -> i64 {
    let (n,): (i64,) = sqlx::query_as(sql)
        .bind(bind)
        .fetch_one(pool)
        .await
        .unwrap();
    n
}

fn create_task_command(pid: &str, title: &str, ccid: uuid::Uuid) -> Value {
    json!({
        "command": { "type": "create_task", "task": { "title": title, "project_id": pid } },
        "client_command_id": ccid,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corporate_game_retry_burst_executes_once() {
    let app = TestAppBuilder::default().rule_engine_gate().build().await;
    let addr = spawn_server(&app).await;
    let base = format!("http://{addr}");
    let agent = ApiClient::new(base.clone(), app.admin_token.clone());

    let project = call_tool(
        &agent,
        "daruma_project_create",
        json!({ "title": "Corporate game" }),
    )
    .await;
    let pid = project["project_id"].as_str().unwrap().to_owned();
    eprintln!("TRACE setup project={pid}");

    // 1. The bot module retries one create_task six times at once.
    let rent = "Игра: оплатить аренду офиса";
    let ccid = uuid::Uuid::new_v4();
    let burst: Vec<_> = (0..6)
        .map(|_| {
            let bot = ApiClient::new(base.clone(), app.admin_token.clone());
            let body = create_task_command(&pid, rent, ccid);
            tokio::spawn(async move { bot.post_json("/v1/commands", body).await })
        })
        .collect();
    let mut event_ids = Vec::new();
    for call in burst {
        let res = call.await.unwrap().expect("retry must succeed");
        event_ids.push(res["event_id"].as_str().unwrap().to_owned());
    }
    eprintln!("TRACE step1 ccid={ccid} event_ids={event_ids:?}");
    event_ids.dedup();
    assert_eq!(event_ids.len(), 1, "one event_id for the burst");
    let rent_tasks = count(
        &app.pool,
        "SELECT COUNT(*) FROM tasks WHERE title = ?",
        rent,
    )
    .await;
    let listed = call_tool(
        &agent,
        "daruma_list",
        json!({ "project_id": pid, "status": "active" }),
    )
    .await;
    eprintln!("TRACE step1 tasks_with_title={rent_tasks} daruma_list={listed}");
    assert_eq!(rent_tasks, 1, "the burst must create exactly one task");

    // 2. A rule-blocked create does not consume its ccid.
    call_tool(
        &agent,
        "daruma_rule_create",
        json!({ "rule": {
            "rule_key": "game-task-decision",
            "title": "game-task-decision",
            "scope": { "kind": "project", "id": pid },
            "trigger": "task.created",
            "requirement": { "type": "decision_record" },
            "mode": "required",
            "message": "game-task-decision: зафиксируйте решение по игре",
            "override_allowed": false
        }}),
    )
    .await;
    let prizes = "Игра: закупить призы";
    let ccid = uuid::Uuid::new_v4();
    let bot = ApiClient::new(base.clone(), app.admin_token.clone());
    let err = bot
        .post_json("/v1/commands", create_task_command(&pid, prizes, ccid))
        .await
        .expect_err("rule gate must block the first attempt")
        .to_string();
    eprintln!("TRACE step2 blocked ccid={ccid} error={err}");
    assert!(err.contains("game-task-decision"), "{err}");
    let mut evidence = unblock_hints(&err)[0]["evidence"].clone();
    evidence["reason"] = json!("бюджет на призы утверждён на планёрке");
    let recorded = call_tool(
        &agent,
        "daruma_evidence_submit",
        json!({ "evidence": evidence }),
    )
    .await;
    eprintln!("TRACE step2 evidence_submit={recorded}");
    let retried = bot
        .post_json("/v1/commands", create_task_command(&pid, prizes, ccid))
        .await
        .expect("retry with the same ccid must run after the block");
    eprintln!("TRACE step2 retry event_id={}", retried["event_id"]);
    assert_eq!(retried["data"][0]["payload"]["type"], "task_created");
    assert_eq!(
        count(
            &app.pool,
            "SELECT COUNT(*) FROM tasks WHERE title = ?",
            prizes
        )
        .await,
        1
    );

    // 3. The agent's daruma_link retries collapse into one relation.
    let to = listed["items"][0]["id"].as_str().unwrap().to_owned();
    let from = retried["data"][0]["payload"]["task"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ccid = uuid::Uuid::new_v4();
    let links: Vec<_> = (0..6)
        .map(|_| {
            let agent = ApiClient::new(base.clone(), app.admin_token.clone());
            let args =
                json!({ "from": from, "to": to, "kind": "blocks", "client_command_id": ccid });
            tokio::spawn(async move { call_tool(&agent, "daruma_link", args).await })
        })
        .collect();
    let mut relation_ids = Vec::new();
    for call in links {
        let res = call.await.unwrap();
        relation_ids.push(res["data"]["relation_id"].clone());
    }
    eprintln!("TRACE step3 ccid={ccid} relation_ids={relation_ids:?}");
    relation_ids.dedup();
    assert_eq!(relation_ids.len(), 1, "one relation for the burst");
    let linked = count(
        &app.pool,
        "SELECT COUNT(*) FROM events WHERE kind = ?",
        "task.linked",
    )
    .await;
    let relations = call_tool(&agent, "daruma_relations", json!({ "task_id": from })).await;
    eprintln!("TRACE step3 task_linked_events={linked} daruma_relations={relations}");
    assert_eq!(linked, 1, "exactly one task.linked event");
    assert_eq!(relations["blocks"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn materialize_shape_errors_show_working_create_and_append_arguments() {
    let app = TestAppBuilder::default().build().await;
    let addr = spawn_server(&app).await;
    let agent = ApiClient::new(format!("http://{addr}"), app.admin_token.clone());
    let project = call_tool(&agent, "daruma_project_create", json!({"title":"Recovery"})).await;
    let name = "daruma_plan_materialize";
    let private_scope = "/tmp/private-repo";
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    let mut examples = Vec::new();
    for (args, field) in [
        (json!({"plan":null,"plan_dummy":null}), "`plan`"),
        (json!({"plan":null}), "`plan`"),
        (json!({"plan":null,"scope_path":private_scope}), "`plan`"),
        (json!({"plan":null}), "`plan`"),
        (
            json!({"plan":null,"scope_path":private_scope,"tasks":[null]}),
            "`plan`",
        ),
        (json!({"tasks":[{"title":"T"}]}), "`plan`"),
        (json!({"plan":"private input","tasks":[]}), "`plan`"),
        (
            json!({"plan":{"id":12,"title":"T"},"tasks":[{"title":"T"}]}),
            "`plan.id`",
        ),
        (
            json!({"plan":{},"tasks":[{"title":"T"}]}),
            "`plan.title` is required to create (non-empty string), or provide `plan.id` to append",
        ),
        (
            json!({"plan":{"title":null,"id":null},"tasks":[{"title":"T"}]}),
            "`plan.title` is required to create (non-empty string), or provide `plan.id` to append",
        ),
        (
            json!({"plan":{"project_id":project["project_id"],"title":"P"},"tasks":[{"title":"T"}],"claim":false}),
            "`claim`",
        ),
        (
            json!({"plan":{"project_id":project["project_id"],"title":"P"},"tasks":[{"title":"T"}],"claim":{"session_id":"private input"}}),
            "`claim.session_id`",
        ),
        (
            json!({"plan":{"project_id":project["project_id"],"title":"P"},"tasks":[{"title":"T"}],"claim":{"run_id":false}}),
            "`claim.run_id`",
        ),
        (
            json!({"plan":{"project_id":project["project_id"],"title":"P"},"tasks":[{"title":"T"}],"claim":{"ttl_secs":-1}}),
            "`claim.ttl_secs`",
        ),
        (
            json!({"plan":{"title":false},"tasks":[{"title":"T"}]}),
            "`plan.title`",
        ),
        (json!({"plan":{"title":"P"}}), "`tasks`"),
        (json!({"plan":{"title":"P"},"tasks":null}), "`tasks`"),
        (json!({"plan":{"title":"P"},"tasks":{}}), "`tasks`"),
        (json!({"plan":{"title":"P"},"tasks":[]}), "`tasks`"),
        (json!({"plan":{"title":"P"},"tasks":[null]}), "`tasks[0]`"),
        (
            json!({"plan":{"title":"P"},"tasks":[{"title":12}]}),
            "`tasks[0]`",
        ),
        (json!({"plan":{"title":"P"},"tasks":[{}]}), "`tasks[0]`"),
    ] {
        let result = dispatch(&agent, name, args).await;
        assert_eq!(result["isError"], true);
        let error = result["content"][0]["text"].as_str().unwrap();
        assert!(error.contains(field), "{error}");
        assert!(!error.contains(private_scope) && !error.contains("private input"));
        let pair: Vec<Value> = error
            .lines()
            .filter(|line| line.starts_with('{'))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(pair.len(), 2, "{error}");
        if examples.is_empty() {
            examples = pair;
        } else {
            assert_eq!(examples, pair);
        }
    }
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(before, after);
    let mut create = examples.remove(0);
    assert_eq!(create["plan"]["project_id"], "<project_id>");
    create["plan"]["project_id"] = json!(format!(" {} ", project["project_id"].as_str().unwrap()));
    for field in ["id", "source", "git_context"] {
        create["plan"][field] = Value::Null;
    }
    create["claim"] = Value::Null;
    let first = call_tool(&agent, name, create).await;
    assert!(first.get("claim").is_none());
    let mut append = examples.remove(0);
    assert_eq!(append["plan"]["id"], "<plan_id>");
    append["plan"]["id"] = first["plan_id"].clone();
    append["plan"]["title"] = Value::Null;
    append["plan"]["project_id"] = Value::Null;
    let second = call_tool(&agent, name, append).await;
    assert_eq!(first["task_ids"].as_array().unwrap().len(), 1);
    assert_eq!(second["task_ids"].as_array().unwrap().len(), 1);
    assert_ne!(first["task_ids"], second["task_ids"]);
    let readback = call_tool(
        &agent,
        "daruma_plan_get",
        json!({"id":first["plan_id"], "view":"tasks"}),
    )
    .await;
    let members = readback["tasks"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    for id in [&first["task_ids"][0], &second["task_ids"][0]] {
        assert!(members.iter().any(|task| &task["task_id"] == id));
    }
}

async fn assert_plan_members(client: &ApiClient, plan: &Value, project: &Value, expected: &[&str]) {
    use std::collections::HashSet;
    let ids: HashSet<_> = expected.iter().copied().collect();
    assert_eq!(ids.len(), expected.len(), "duplicate receipt IDs");
    let graph = call_tool(client, "daruma_plan_graph", json!({"plan_id":plan})).await;
    let tasks = call_tool(
        client,
        "daruma_plan_get",
        json!({"plan_id":plan,"view":"tasks"}),
    )
    .await;
    for nodes in [&graph["nodes"], &tasks["tasks"]] {
        let rows = nodes.as_array().unwrap();
        assert_eq!(rows.len(), ids.len());
        assert_eq!(
            rows.iter()
                .map(|r| r["task_id"].as_str().unwrap())
                .collect::<HashSet<_>>(),
            ids
        );
    }
    assert!(graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| &r["project_id"] == project));
}

#[tokio::test]
async fn materialize_retries_replay_the_committed_batch() {
    let app = TestAppBuilder::default().build().await;
    let addr = spawn_server(&app).await;
    let agent = ApiClient::new(format!("http://{addr}"), app.admin_token.clone());
    let project = call_tool(&agent, "daruma_project_create", json!({"title":"retries"})).await;
    let key = uuid::Uuid::new_v4();
    let args = json!({"client_command_id":key,
        "plan":{"project_id":project["project_id"],"title":"batch","source":{"label":"retry"}},
        "tasks":[{"title":"first","acceptance_criteria":["present"],"depends_on":[]},
                 {"title":"second","blocks":[]},{"title":"third","key":null}]});
    let name = "daruma_plan_materialize";
    let total = || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM events").fetch_one(&app.pool);
    let before = total().await.unwrap();
    let mut invalid = args.clone();
    invalid["tasks"][2]["title"] = json!(" ");
    assert_eq!(dispatch(&agent, name, invalid).await["isError"], true);
    for invalid in [json!(""), json!("not-a-uuid"), json!(123)] {
        let mut request = args.clone();
        request["client_command_id"] = invalid;
        assert_eq!(dispatch(&agent, name, request).await["isError"], true);
    }
    let mut claimed = args.clone();
    claimed["claim"] = json!({});
    assert_eq!(dispatch(&agent, name, claimed).await["isError"], true);
    assert_eq!(total().await.unwrap(), before);

    sqlx::query("CREATE TRIGGER fail_third BEFORE INSERT ON plan_tasks WHEN NEW.position=2 BEGIN SELECT RAISE(ABORT,'injected projection failure'); END")
        .execute(&app.pool).await.unwrap();
    let mut unkeyed = args.clone();
    unkeyed.as_object_mut().unwrap().remove("client_command_id");
    for request in [args.clone(), unkeyed] {
        let error = dispatch(&agent, name, request).await;
        assert_eq!(error["isError"], true);
        assert!(
            error.to_string().contains("injected projection failure"),
            "{error}"
        );
    }
    assert_eq!(total().await.unwrap(), before);
    for table in [
        "tasks",
        "plans",
        "plan_tasks",
        "sources",
        "evidence",
        "materialize_receipts",
    ] {
        let n: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&app.pool)
            .await
            .unwrap();
        assert_eq!(n, 0, "partial {table}");
    }
    sqlx::query("DROP TRIGGER fail_third")
        .execute(&app.pool)
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        call_tool(&agent, name, args.clone()),
        call_tool(&agent, name, args.clone())
    );
    assert_eq!(a, b);
    assert!(!a["critique"]["findings"].as_array().unwrap().is_empty());
    assert_eq!(a["task_ids"].as_array().unwrap().len(), 3);
    let after = total().await.unwrap();
    assert_eq!(after - before, a["data"].as_array().unwrap().len() as i64);
    assert_eq!(after - before, 9); // source, plan, three task/member pairs, criteria evidence
    let created: Vec<_> = a["task_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap())
        .collect();
    assert_plan_members(&agent, &a["plan_id"], &project["project_id"], &created).await;
    // A fresh client with only the original request can recover the lost response.
    let retry = ApiClient::new(format!("http://{addr}"), app.admin_token.clone());
    assert_eq!(call_tool(&retry, name, args.clone()).await, a);
    assert_plan_members(&retry, &a["plan_id"], &project["project_id"], &created).await;
    let mut conflict = args.clone();
    conflict["tasks"][2]["title"] = json!("changed");
    assert!(dispatch(&retry, name, conflict)
        .await
        .to_string()
        .contains("client_command_id_payload_mismatch"));
    assert_eq!(total().await.unwrap(), after);
    let append = json!({"client_command_id":uuid::Uuid::new_v4(),"plan":{"id":a["plan_id"]},
        "tasks":[{"title":"ticket","external_key":"ticket"}]});
    for request in [&args, &append] {
        for project_id in [json!(123), json!({}), json!([]), json!(""), json!("  ")] {
            let mut invalid = request.clone();
            invalid.as_object_mut().unwrap().remove("client_command_id");
            invalid["plan"]["project_id"] = project_id;
            let result = dispatch(&retry, name, invalid).await;
            assert_eq!(result["isError"], true);
            assert!(
                result.to_string().contains("plan.project_id must be a non-empty string"),
                "{result}"
            );
        }
    }
    assert_eq!(total().await.unwrap(), after);
    let mut wrong_project = append.clone();
    wrong_project["plan"]["project_id"] = json!(uuid::Uuid::new_v4());
    assert!(dispatch(&retry, name, wrong_project)
        .await
        .to_string()
        .contains("plan.project_id does not match plan.id"));
    assert_eq!(total().await.unwrap(), after);
    let initial = call_tool(&retry, name, append.clone()).await;
    let mut all = created.clone();
    all.push(initial["task_ids"][0].as_str().unwrap());
    assert_eq!(initial["plan_id"], a["plan_id"]);
    assert_plan_members(&retry, &a["plan_id"], &project["project_id"], &all).await;
    let mut redeliver = append;
    redeliver["client_command_id"] = json!(uuid::Uuid::new_v4());
    let member = call_tool(&retry, name, redeliver.clone()).await;
    assert_eq!(member["task_ids"], initial["task_ids"]);
    let n = total().await.unwrap();
    assert_eq!(call_tool(&retry, name, redeliver.clone()).await, member);
    assert_eq!(total().await.unwrap(), n);
    assert_plan_members(&retry, &a["plan_id"], &project["project_id"], &all).await;
    // Lose one membership after commit: replay must neither confirm nor repair it.
    assert_eq!(
        sqlx::query("DELETE FROM plan_tasks WHERE position=3")
            .execute(&app.pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let stale = dispatch(&retry, name, redeliver.clone()).await;
    assert_eq!(stale["isError"], true);
    assert!(stale.to_string().contains("missing membership"), "{stale}");
    assert_eq!(total().await.unwrap(), n);
    sqlx::query("UPDATE materialize_receipts SET expires_at=0 WHERE client_command_id=?")
        .bind(redeliver["client_command_id"].as_str().unwrap())
        .execute(&app.pool)
        .await
        .unwrap();
    redeliver["tasks"] = json!([{"title":"after expiry"}]);
    assert_ne!(
        call_tool(&retry, name, redeliver).await["task_ids"],
        member["task_ids"]
    );
    let mut legacy = args;
    legacy["client_command_id"] = Value::Null;
    legacy["plan"]["separate"] = json!(true);
    let other = call_tool(&retry, name, legacy).await;
    assert_ne!(a["plan_id"], other["plan_id"]);
}

#[tokio::test]
async fn materialize_graph_checks_both_edge_types_and_rechecks_receipts() {
    let app = TestAppBuilder::default().build().await;
    let addr = spawn_server(&app).await;
    let client = ApiClient::new(format!("http://{addr}"), app.admin_token.clone());
    let project = call_tool(&client, "daruma_project_create", json!({"title":"graph"})).await;
    let args = json!({"client_command_id":uuid::Uuid::new_v4(),
        "plan":{"project_id":project["project_id"],"title":"workflow","source":{"label":"graph"}},
        "tasks":[{"key":"deploy","title":"Deploy","depends_on":["test"]},
                 {"key":"build","title":"Build","blocks":["test"]},
                 {"key":"test","title":"Test"}]});
    let name = "daruma_plan_materialize";
    let count_events =
        || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM events").fetch_one(&app.pool);
    let before = count_events().await.unwrap();
    use daruma_auth::{Capability, ProjectFilter};
    let (token, _) = common::mint_pat(
        &app.auth_store(),
        [Capability::PlanWrite, Capability::PlanRead].into(),
        ProjectFilter::All,
    )
    .await;
    let limited = ApiClient::new(format!("http://{addr}"), token);
    let denied = dispatch(&limited, name, args.clone()).await;
    assert!(
        denied.to_string().contains("task_relation:write"),
        "{denied}"
    );
    let (token, _) = common::mint_pat(
        &app.auth_store(),
        [Capability::PlanWrite, Capability::TaskRelationWrite].into(),
        ProjectFilter::Only { projects: vec![] },
    )
    .await;
    let outside = ApiClient::new(format!("http://{addr}"), token);
    assert_eq!(
        dispatch(&outside, name, args.clone()).await["isError"],
        true
    );
    assert_eq!(count_events().await.unwrap(), before);
    for (index, field, value) in [
        (0, "depends_on", json!(["test", "test"])),
        (0, "depends_on", json!([uuid::Uuid::new_v4()])),
        (0, "id", json!(uuid::Uuid::new_v4())),
        (0, "project_id", json!(uuid::Uuid::new_v4())),
        (2, "key", json!("build")),
        (2, "key", Value::Null),
        (2, "depends_on", json!(["deploy"])),
        (2, "blocks", json!(["build"])),
        (0, "blocks", json!(["build"])),
        (0, "blocks", json!(["deploy"])),
        (2, "depends_on", json!(["build"])),
    ] {
        let mut bad = args.clone();
        bad["tasks"][index][field] = value;
        let response = dispatch(&client, name, bad).await;
        assert_eq!(response["isError"], true, "{field}: {response}");
        assert_eq!(count_events().await.unwrap(), before);
    }
    let (a, b) = tokio::join!(
        call_tool(&client, name, args.clone()),
        call_tool(&client, name, args.clone())
    );
    assert_eq!(a, b);
    let ids = &a["task_ids_by_key"];
    assert_eq!(
        a["task_ids"],
        json!([ids["deploy"], ids["build"], ids["test"]])
    );
    let graph = client
        .get_json(&format!(
            "/v1/plans/{}/graph",
            a["plan_id"].as_str().unwrap()
        ))
        .await
        .unwrap();
    assert_eq!(graph["nodes"].as_array().unwrap().len(), 3);
    assert_eq!(graph["edges"].as_array().unwrap().len(), 2);
    for (from, to, kind) in [
        ("build", "test", "blocks"),
        ("test", "deploy", "depends_on"),
    ] {
        assert!(graph["edges"]
            .as_array()
            .unwrap()
            .contains(&json!({"from":ids[from],"to":ids[to],"kind":kind})));
    }
    // A later ordinary link must not close a mixed cycle through this plan.
    let inverse = dispatch(
        &client,
        "daruma_link",
        json!({"from":ids["deploy"],"to":ids["build"],"kind":"blocks"}),
    )
    .await;
    assert!(inverse.to_string().contains("cycle_detected"), "{inverse}");
    let after = count_events().await.unwrap();
    let inverse_member = dispatch(
        &client,
        "daruma_plan_add_task",
        json!({"plan_id":a["plan_id"],"task_id":ids["build"],"depends_on":[ids["deploy"]]}),
    )
    .await;
    assert!(
        inverse_member.to_string().contains("cycle_detected"),
        "{inverse_member}"
    );
    assert_eq!(count_events().await.unwrap(), after);
    sqlx::query("DELETE FROM task_relations WHERE kind='blocks'")
        .execute(&app.pool)
        .await
        .unwrap();
    let unconfirmed = dispatch(&client, name, args).await;
    assert_eq!(unconfirmed["isError"], true);
    assert!(
        unconfirmed.to_string().contains("readback unconfirmed"),
        "{unconfirmed}"
    );
    assert_eq!(count_events().await.unwrap(), after);

    let (token, _) = common::mint_pat(
        &app.auth_store(),
        [Capability::PlanWrite, Capability::TaskRelationWrite].into(),
        ProjectFilter::All,
    )
    .await;
    let write_only = ApiClient::new(format!("http://{addr}"), token);
    for task in [json!({"key":"a","title":"A"}), json!({"title":"A"})] {
        let request = json!({
            "plan":{"project_id":project["project_id"],"title":"write only","separate":true,"source":{"label":"readback"}},
            "tasks":[task], "client_command_id":uuid::Uuid::new_v4()
        });
        let before = count_events().await.unwrap();
        let failed = dispatch(&write_only, name, request.clone()).await;
        assert!(
            failed.to_string().contains("readback unconfirmed"),
            "{failed}"
        );
        let committed = count_events().await.unwrap();
        assert!(committed > before);
        assert_eq!(dispatch(&write_only, name, request).await["isError"], true);
        assert_eq!(count_events().await.unwrap(), committed);
    }
}

#[tokio::test]
async fn typed_workflow_replay_scope_choice_and_readback() {
    use daruma_auth::{Capability, ProjectFilter};
    let app = TestAppBuilder::default().build().await;
    let base = format!("http://{}", spawn_server(&app).await);
    let client = ApiClient::new(base.clone(), app.admin_token.clone());
    let project = call_tool(
        &client,
        "daruma_project_create",
        json!({"title":"workflow"}),
    )
    .await;
    let pid = &project["project_id"];
    let upsert = "daruma_plan_upsert";
    let resume = "daruma_workspace_resume";
    let prompt = call_tool(
        &client,
        upsert,
        json!({"project_id":null,"tasks":null,"plan_id":null,"title":null}),
    )
    .await;
    assert_eq!(
        prompt["missing_fields"],
        json!(["client_command_id", "project_id", "tasks", "title"])
    );
    assert_eq!(prompt["outcome"], "needs_input");
    assert_eq!(prompt["allowed_next_actions"], json!([upsert]));
    let mut args = json!({"client_command_id":uuid::Uuid::new_v4(),"project_id":pid,
        "title":"Release","source":"issue:release","tasks":[
        {"key":"test","title":"Test"},{"key":"ship","title":"Ship","depends_on":["test"]}]});
    let mut incomplete = args.clone();
    incomplete["tasks"][0] = json!({"key":null,"title":null});
    let prompt = call_tool(&client, upsert, incomplete).await;
    assert_eq!(prompt["outcome"], "needs_input");
    assert_eq!(
        prompt["missing_fields"],
        json!(["tasks[0].key", "tasks[0].title"])
    );
    args["separate"] = Value::Null;
    args["plan_id"] = Value::Null;
    args["tasks"][0] = json!({"key":"test","title":"Test","acceptance_criteria":null,"depends_on":null,"blocks":null});
    let (token, _) = common::mint_pat(
        &app.auth_store(),
        [
            Capability::PlanRead,
            Capability::TaskRead,
            Capability::PlanWrite,
        ]
        .into(),
        ProjectFilter::Only { projects: vec![] },
    )
    .await;
    let outside = ApiClient::new(base, token);
    assert_eq!(
        dispatch(&outside, upsert, args.clone()).await["isError"],
        true
    );
    assert_eq!(
        dispatch(&outside, resume, json!({"project_id":pid})).await["isError"],
        true
    );
    let (a, b) = tokio::join!(
        call_tool(&client, upsert, args.clone()),
        call_tool(&client, upsert, args.clone())
    );
    assert_eq!(a["outcome"], "verified", "{a}");
    assert_eq!(a, b);
    let plan = &a["plan_id"];
    let read = call_tool(&client, resume, json!({"project_id":pid})).await;
    assert_eq!(read["plans"]["items"][0]["id"], *plan);
    assert_eq!(read["tasks"]["items"].as_array().unwrap().len(), 2);
    let graph = call_tool(&client, "daruma_plan_graph", json!({"plan_id":plan})).await;
    assert_eq!(graph["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(graph["edges"].as_array().unwrap().len(), 1);
    args["client_command_id"] = json!(uuid::Uuid::new_v4());
    let choice = call_tool(&client, upsert, args.clone()).await;
    assert_eq!(
        choice["allowed_next_actions"],
        json!(["ask", "reuse", "separate"]),
        "{choice}"
    );
    let append = json!({"client_command_id":uuid::Uuid::new_v4(),"plan_id":plan,
        "project_id":pid,"tasks":[{"key":"announce","title":"Announce"}]});
    let mut mismatch = append.clone();
    mismatch["project_id"] = json!(uuid::Uuid::new_v4());
    let response = dispatch(&client, upsert, mismatch).await;
    assert_eq!(response["isError"], true);
    assert!(response
        .to_string()
        .contains("plan.project_id does not match plan.id"));
    assert_eq!(call_tool(&client, upsert, append).await["plan_id"], *plan);
    args["separate"] = json!(true);
    assert_ne!(call_tool(&client, upsert, args).await["plan_id"], *plan);
}

#[tokio::test]
async fn finish_requires_live_generation_and_only_hands_off_once() {
    use daruma_auth::{Capability, ProjectFilter};
    let app = TestAppBuilder::default().rule_engine_gate().build().await;
    let base = format!("http://{}", spawn_server(&app).await);
    let client = ApiClient::new(base.clone(), app.admin_token.clone());
    let pid = call_tool(&client, "daruma_project_create", json!({"title":"finish"})).await
        ["project_id"]
        .clone();
    let plan = call_tool(&client,"daruma_plan_upsert",json!({"client_command_id":uuid::Uuid::new_v4(),
        "project_id":pid,"title":"Work","source":"issue:finish","tasks":[{"key":"work","title":"Work"}]})).await;
    let caps = [
        Capability::TaskRead,
        Capability::TaskWrite,
        Capability::CommentRead,
        Capability::CommentWrite,
        Capability::PlanRead,
        Capability::RunWrite,
    ]
    .into();
    let (token, agent) = common::mint_pat(
        &app.auth_store(),
        caps,
        ProjectFilter::Only {
            projects: vec![serde_json::from_value(pid.clone()).unwrap()],
        },
    )
    .await;
    let first = call_tool(&client, "daruma_session_start", json!({"agent_id":agent})).await;
    let second = call_tool(&client, "daruma_session_start", json!({"agent_id":agent})).await;
    let client = ApiClient::new(base.clone(), token);
    let select = |session: &Value| {
        dispatch(
            &client,
            "daruma_plan_drain_next",
            json!({"plan_id":plan["plan_id"],"expected_task_id":plan["task_ids_by_key"]["work"],"session_id":session["data"]["id"].as_str().unwrap()}),
        )
    };
    let (a, b) = tokio::join!(select(&first), select(&second));
    let (won, busy) = if a["isError"] == true { (b, a) } else { (a, b) };
    assert_ne!(won["isError"], true, "{won}");
    assert!(busy.to_string().contains("selection_changed"), "{busy}");
    let started: Value = serde_json::from_str(won["content"][0]["text"].as_str().unwrap()).unwrap();
    let id = &started["task_id"];
    let repeated = dispatch(
        &client,
        "daruma_plan_drain_next",
        json!({"plan_id":plan["plan_id"],"expected_task_id":id}),
    )
    .await;
    assert!(
        repeated.to_string().contains("selection_changed"),
        "{repeated}"
    );
    let live = app
        .state
        .claims
        .get_active_for_task(serde_json::from_value(id.clone()).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(json!(live.claim_id), started["claim"]["claim_id"]);
    let stale = json!({"task_id":id,"claim_id":started["claim"]["claim_id"],"project_id":pid,"summary":"ready for independent review"});
    call_tool(
        &client,
        "daruma_release",
        json!({"task_id":id,"claim_id":started["claim"]["claim_id"]}),
    )
    .await;
    let renewed = call_tool(
        &client,
        "daruma_plan_drain_next",
        json!({"plan_id":plan["plan_id"],"run_id":started["run_id"],"expected_task_id":id}),
    )
    .await;
    let release = dispatch(
        &client,
        "daruma_release",
        json!({"task_id":id,"claim_id":stale["claim_id"]}),
    )
    .await;
    assert!(release.to_string().contains("claim_changed"), "{release}");
    let mut request = stale.clone();
    request["claim_id"] = renewed["claim"]["claim_id"].clone();
    assert_ne!(request["claim_id"], stale["claim_id"]);
    let name = "daruma_task_finish";
    assert!(dispatch(&client, name, stale)
        .await
        .to_string()
        .contains("claim_changed"));
    let (token, _) = common::mint_pat(
        &app.auth_store(),
        [
            Capability::TaskRead,
            Capability::TaskWrite,
            Capability::CommentWrite,
        ]
        .into(),
        ProjectFilter::All,
    )
    .await;
    let other_project = daruma_shared::ProjectId::new();
    let (outside_token, _) = common::mint_pat(
        &app.auth_store(),
        caps,
        ProjectFilter::Only {
            projects: vec![other_project],
        },
    )
    .await;
    let outside = ApiClient::new(base.clone(), outside_token);
    let mut foreign_body = request.clone();
    foreign_body["project_id"] = json!(other_project);
    for (caller, body) in [
        (&outside, &request),
        (&outside, &foreign_body),
        (&client, &foreign_body),
    ] {
        let denied = dispatch(caller, name, body.clone()).await;
        assert_eq!(denied["isError"], true, "{denied}");
        assert!(denied.to_string().contains("403"), "{denied}");
    }
    let foreign = ApiClient::new(base, token);
    assert!(dispatch(&foreign, name, request.clone())
        .await
        .to_string()
        .contains("claim_changed"));
    let (a, b) = tokio::join!(
        dispatch(&client, name, request.clone()),
        dispatch(&client, name, request)
    );
    let (accepted, refused) = if a["isError"] == true { (b, a) } else { (a, b) };
    let receipt: Value =
        serde_json::from_str(accepted["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(receipt["outcome"], "in_review", "{accepted}");
    assert!(refused.to_string().contains("claim_changed"), "{refused}");
    let state = call_tool(&client, "daruma_get", json!({"id":id,"comments":true})).await;
    assert_eq!(state["status"], "in_review");
    assert_eq!(state["current_claim"]["run_id"], started["run_id"]);
    assert_eq!(
        state["comments"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["body"] == "ready for independent review")
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn intent_retries_across_independent_servers_and_restart() {
    use daruma_storage::Db;
    let path = std::env::temp_dir().join(format!("intent-{}.sqlite", uuid::Uuid::new_v4()));
    let open = || async {
        TestAppBuilder::default()
            .rule_engine_gate()
            .build_with_db(Db::open(path.to_str().unwrap()).await.unwrap())
            .await
    };
    let a = open().await;
    let b = open().await;
    let token = a.admin_token.clone();
    let client = |addr| ApiClient::new(format!("http://{addr}"), token.clone());
    async fn serve(app: &common::TestApp) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = app.router.clone();
        (
            addr,
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
        )
    }
    let (a_addr, a_server) = serve(&a).await;
    let (b_addr, b_server) = serve(&b).await;
    let first = client(a_addr);
    let project = call_tool(&first, "daruma_project_create", json!({"title":"intent"})).await;
    let pid = &project["project_id"];
    let mut create = create_task_command(pid.as_str().unwrap(), "start", uuid::Uuid::new_v4());
    create["command"]["task"]["status"] = json!("todo");
    let result = first.post_json("/v1/commands", create).await.unwrap();
    let task = &result["data"][0]["payload"]["task"]["id"];
    call_tool(&first,"daruma_rule_create",json!({"rule":{"rule_key":"intent-advice","title":"intent-advice",
        "scope":{"kind":"project","id":pid},"trigger":"task.before_start","requirement":{"type":"decision_record"},
        "mode":"recommendation","message":"intent-advice","override_allowed":false}})).await;
    let args = json!({"id":task,"kind":"intent","body":"working","client_command_id":uuid::Uuid::new_v4()});
    let events = || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM events").fetch_one(&a.pool);
    let initial = events().await.unwrap();
    for invalid in [json!(""), json!("not-a-uuid"), json!(123)] {
        let mut request = args.clone();
        request["client_command_id"] = invalid;
        assert_eq!(
            dispatch(&first, "daruma_comment", request).await["isError"],
            true
        );
    }
    assert_eq!(events().await.unwrap(), initial);
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let mut calls = Vec::new();
    for agent in [first, client(b_addr)] {
        let barrier = barrier.clone();
        let args = args.clone();
        calls.push(tokio::spawn(async move {
            barrier.wait().await;
            call_tool(&agent, "daruma_comment", args).await
        }));
    }
    let original = calls.pop().unwrap().await.unwrap();
    assert_eq!(calls.pop().unwrap().await.unwrap(), original);
    assert!(original["id"].is_string());
    assert!(
        original["warnings"]
            .as_array()
            .is_some_and(|w| !w.is_empty()),
        "{original}"
    );
    let before = a.event_store().load_since(0, 500).await.unwrap();
    a_server.abort();
    b_server.abort();
    assert!(a_server.await.unwrap_err().is_cancelled());
    assert!(b_server.await.unwrap_err().is_cancelled());
    let reopened = open().await;
    let addr = spawn_server(&reopened).await;
    assert_eq!(
        call_tool(&client(addr), "daruma_comment", args.clone()).await,
        original
    );
    let after = reopened.event_store().load_since(0, 500).await.unwrap();
    assert_eq!(json!(before), json!(after));
    let other = ApiClient::new(format!("http://{addr}"), b.admin_token.clone());
    assert_ne!(
        call_tool(&other, "daruma_comment", args.clone()).await["id"],
        original["id"]
    );
    for kind in ["intent", "outcome"] {
        let request = json!({"id":task,"kind":kind,"body":"working","client_command_id":null});
        let agent = client(addr);
        let first = call_tool(&agent, "daruma_comment", request.clone()).await;
        let second = call_tool(&agent, "daruma_comment", request).await;
        assert_ne!(first["id"], second["id"]);
    }
    let store = a.auth_store();
    let record = store
        .list_for_agent(a.admin_agent_id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    // Warm the original bearer's auth cache through a cacheable route.
    client(addr)
        .get_json(&format!("/v1/tasks/{}", task.as_str().unwrap()))
        .await
        .unwrap();
    let mut scoped = record.scope.clone();
    scoped.projects = daruma_auth::ProjectFilter::Only { projects: vec![] };
    sqlx::query("UPDATE tokens SET scope_json=? WHERE id=?")
        .bind(serde_json::to_string(&scoped).unwrap())
        .bind(record.id.to_string())
        .execute(&a.pool)
        .await
        .unwrap();
    let denied = dispatch(&client(addr), "daruma_comment", args.clone()).await;
    assert_eq!(denied["isError"], true, "{denied}");
    assert!(denied.to_string().contains("403"), "{denied}");
    store.revoke(record.id).await.unwrap();
    assert_eq!(
        dispatch(&client(addr), "daruma_comment", args).await["isError"],
        true
    );
    std::fs::remove_file(path).unwrap();
}
