use super::{dispatch_tool, json, ApiClient, Value};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(super) fn resume_schema() -> Value {
    json!({"type":"object","additionalProperties":false,
        "properties":{"project_id":{"type":"string","format":"uuid"}},"required":["project_id"]})
}

pub(super) fn upsert_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{
        "client_command_id":{"type":"string","format":"uuid"},
        "project_id":{"type":"string","format":"uuid"},
        "plan_id":{"type":"string","format":"uuid","description":"Append to this plan."},
        "title":{"type":"string","minLength":1,"description":"Required for a new plan."},
        "source":{"type":"string","format":"uri","description":"Nearest source URI for a new plan."},
        "separate":{"type":"boolean","description":"Explicit decision to create a separate plan."},
        "tasks":{"type":"array","minItems":1,"items":{"type":"object","additionalProperties":false,
            "properties":{"key":{"type":"string","minLength":1},"title":{"type":"string","minLength":1},
                "description":{"type":"string"},"acceptance_criteria":{"type":"array","items":{"type":"string"}},
                "depends_on":{"type":"array","items":{"type":"string"}},"blocks":{"type":"array","items":{"type":"string"}}},
            "required":["key","title"]}}
    },"required":["project_id","client_command_id","tasks"]})
}

fn missing(args: &Value, fields: &[&str], tool: &str) -> Result<Option<Value>> {
    ensure!(args.is_object(), "arguments must be an object");
    let fields: Vec<_> = fields
        .iter()
        .filter(|field| args.get(**field).is_none_or(Value::is_null))
        .collect();
    Ok((!fields.is_empty()).then(
        || json!({"outcome":"needs_input","missing_fields":fields,"allowed_next_actions":[tool]}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resume {
    project_id: Uuid,
}

pub(super) async fn resume(client: &ApiClient, args: Value) -> Result<Value> {
    if let Some(prompt) = missing(&args, &["project_id"], "daruma_workspace_resume")? {
        return Ok(prompt);
    }
    let Resume { project_id } = serde_json::from_value(args)?;
    let args = json!({"project_id":project_id,"status":"active","sort":"updated"});
    let plans = dispatch_tool(client, "daruma_plan_list", args.clone()).await?;
    let tasks = dispatch_tool(client, "daruma_list", args).await?;
    Ok(
        json!({"outcome":"read","project_id":project_id,"plans":plans,"tasks":tasks,
        "missing_fields":[],"allowed_next_actions":["daruma_plan_list","daruma_list"]}),
    )
}

fn null_default<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: Deserialize<'de> + Default,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GraphTask {
    key: String,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(default, deserialize_with = "null_default")]
    acceptance_criteria: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    depends_on: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    blocks: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Upsert {
    client_command_id: Uuid,
    project_id: Uuid,
    plan_id: Option<Uuid>,
    title: Option<String>,
    source: Option<String>,
    #[serde(default, deserialize_with = "null_default")]
    separate: bool,
    tasks: Vec<GraphTask>,
}

pub(super) async fn upsert(client: &ApiClient, args: Value) -> Result<Value> {
    let mut required = vec!["client_command_id", "project_id", "tasks"];
    if args.get("plan_id").is_none_or(Value::is_null) {
        required.push("title");
    }
    if let Some(prompt) = missing(&args, &required, "daruma_plan_upsert")? {
        return Ok(prompt);
    }
    let mut missing_fields = Vec::new();
    if let Some(tasks) = args["tasks"].as_array() {
        for (index, task) in tasks.iter().enumerate() {
            ensure!(task.is_object(), "tasks[{index}] must be an object");
            for field in ["key", "title"] {
                if task.get(field).is_none_or(Value::is_null) {
                    missing_fields.push(format!("tasks[{index}].{field}"));
                }
            }
        }
    }
    if !missing_fields.is_empty() {
        return Ok(
            json!({"outcome":"needs_input","missing_fields":missing_fields,
            "allowed_next_actions":["daruma_plan_upsert"]}),
        );
    }
    let input: Upsert = serde_json::from_value(args)?;
    let mut plan = json!({"project_id":input.project_id});
    if let Some(id) = input.plan_id {
        ensure!(
            input.title.is_none() && input.source.is_none() && !input.separate,
            "append accepts plan_id and inherits its title and source"
        );
        plan["id"] = json!(id);
    } else {
        ensure!(
            input.title.as_deref().is_some_and(|s| !s.trim().is_empty()),
            "title must contain text"
        );
        plan["title"] = json!(input.title);
        plan["separate"] = json!(input.separate);
        if let Some(source) = input.source {
            plan["source"] = json!({"ref":source});
        }
    }
    ensure!(
        !input.tasks.is_empty(),
        "tasks must contain at least one task"
    );
    ensure!(
        input
            .tasks
            .iter()
            .all(|task| !task.title.trim().is_empty() && !task.key.trim().is_empty()),
        "each task needs a non-empty key and title"
    );
    let command =
        json!({"client_command_id":input.client_command_id,"plan":plan,"tasks":input.tasks});
    match dispatch_tool(client, "daruma_plan_materialize", command).await {
        Ok(result) => {
            let mut receipt = json!({"outcome":"verified","plan_id":result["plan_id"],
            "task_ids_by_key":result["task_ids_by_key"],"warnings":result["warnings"],
            "missing_fields":[],"allowed_next_actions":["daruma_plan_get"]});
            if let Some(report) = result.get("critique") {
                receipt["critique"] = report.clone();
            }
            Ok(receipt)
        }
        Err(error) => {
            let Some(write) = error.downcast_ref::<super::MaterializeWriteError>() else {
                return Err(error);
            };
            if let Some(http) = write.0.downcast_ref::<crate::client::HttpFailure>() {
                let body = serde_json::from_str::<Value>(&http.body).unwrap_or(Value::Null);
                if http.definitive_client_error() {
                    if body["error"]["code"] == "plan_choice_required" {
                        return Ok(json!({"outcome":"needs_choice","missing_fields":[],
                            "allowed_next_actions":["ask","reuse","separate"],"conflict":body["error"]}));
                    }
                    return Err(error);
                }
            }
            Ok(
                json!({"outcome":"unconfirmed","client_command_id":input.client_command_id,
                "detail":error.to_string(),"missing_fields":[],
                "allowed_next_actions":["inspect_plan","replay_identical_request"]}),
            )
        }
    }
}

pub(super) fn finish_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{
        "project_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid"},
        "claim_id":{"type":"string","format":"uuid"},"summary":{"type":"string","minLength":1}},
        "required":["project_id","task_id","claim_id","summary"]})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Finish {
    project_id: Uuid,
    task_id: Uuid,
    claim_id: Uuid,
    summary: String,
}

pub(super) async fn finish(client: &ApiClient, args: Value) -> Result<Value> {
    if let Some(prompt) = missing(
        &args,
        &["project_id", "task_id", "claim_id", "summary"],
        "daruma_task_finish",
    )? {
        return Ok(prompt);
    }
    let input: Finish = serde_json::from_value(args)?;
    let path = format!("/v1/tasks/{}", input.task_id);
    let body =
        json!({"project_id":input.project_id,"claim_id":input.claim_id,"summary":input.summary});
    let response = match client
        .post_json(&format!("{path}/submit-review"), body)
        .await
    {
        Ok(response) => response,
        Err(error)
            if error
                .downcast_ref::<crate::client::HttpFailure>()
                .is_some_and(|e| e.definitive_client_error()) =>
        {
            return Err(error)
        }
        Err(error) => {
            return Ok(json!({"outcome":"unconfirmed","task_id":input.task_id,
            "detail":error.to_string(),"missing_fields":[],"allowed_next_actions":["daruma_get"]}))
        }
    };
    let read = client.get_json(&path).await;
    let confirmed = read
        .as_ref()
        .is_ok_and(|v| v["status"] == "in_review" && v["project_id"] == json!(input.project_id));
    Ok(
        json!({"outcome":if confirmed {"in_review"} else {"unconfirmed"},
        "task_id":input.task_id,"missing_fields":[],"allowed_next_actions":["daruma_get"],
        "warnings":response["warnings"]}),
    )
}
