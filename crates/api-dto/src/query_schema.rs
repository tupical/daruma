//! Discovery schema for the same typed request accepted by POST /v1/query.
use super::query::{
    Direction::*, FilterField, Operator, PlanField, Resource, SelectField, SortField,
};
use serde_json::{json, Value};

fn object(properties: Value, required: &[&str]) -> Value {
    let mut schema = mcp_object(properties, required);
    schema["additionalProperties"] = json!(false);
    schema
}

fn mcp_object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required})
}

fn array(items: Value, maximum: usize) -> Value {
    json!({"type":"array","items":items,"minItems":1,"maxItems":maximum})
}

fn query_schema(
    object: fn(Value, &[&str]) -> Value,
    scope: Value,
    filter: Value,
    include: fn(Value, Value) -> Value,
) -> Value {
    let task_fields = json!({"type":"string","enum":[SelectField::Id,SelectField::Title,SelectField::Description,SelectField::ProjectId,SelectField::Priority,SelectField::Status,SelectField::Revision,SelectField::SourceEventId,SelectField::ReadContext,SelectField::Assignee,SelectField::CreatedAt,SelectField::UpdatedAt]});
    let sort = object(
        json!({"field":{"type":"string","enum":[SortField::Id,SortField::Priority,SortField::CreatedAt]},"direction":{"type":"string","enum":[Asc,Desc]}}),
        &["field", "direction"],
    );
    let plan = object(
        json!({"select":array(json!({"type":"string","enum":[PlanField::Id,PlanField::ProjectId,PlanField::Title,PlanField::Description,PlanField::ArchivedAt,PlanField::ReadContext,PlanField::Status]}),8)}),
        &["select"],
    );
    let tasks = object(
        json!({"select": array(task_fields.clone(),16), "sort":array(sort.clone(),2),"limit":{"type":"integer","minimum":1,"maximum":200}}),
        &["select", "sort", "limit"],
    );
    object(
        json!({
            "query_version":{"type":"integer","enum":[1]},
            "resource":{"type":"string","enum":[Resource::Tasks,Resource::Projects]},
            "scope":scope,
            "filter":filter,"select":array(task_fields,16),"sort":array(sort,2),
            "include":include(plan, tasks),
            "limit":{"type":"integer","minimum":1,"maximum":200},"cursor":{"type":"string","minLength":1,"maxLength":4096}
        }),
        &["query_version", "resource", "scope"],
    )
}

/// Bounded discovery view. QueryRequest validates operator values and nested expressions.
pub fn mcp_request_schema() -> Value {
    let scope = mcp_object(
        json!({
            "all_visible":{"type":"boolean"}, "inbox":{"type":"boolean"},
            "project_ids":array(json!({"type":"string"}),100)
        }),
        &[],
    );
    let leaf = json!({
        "field":{"type":"string","enum":FilterField::ALL},
        "op":{"type":"string","enum":[Operator::Eq,Operator::In,Operator::IsNull,Operator::Lt,Operator::Lte,Operator::Gt,Operator::Gte]},
        "value":{"anyOf":[
            {"type":"string","description":"Field-specific text value. Omit value for is_null."},
            {"type":"boolean"},
            array(json!({"type":"string"}), 100),
            {"type":"object","properties":{
                "self":{"type":"boolean"},
                "logical_agent_id":{"type":"string","format":"uuid"}
            }}
        ]}
    });
    let mut filter = mcp_object(leaf.clone(), &["field", "op"]);
    for _ in 0..2 {
        let mut properties = leaf.clone();
        properties["and"] = array(filter.clone(), 16);
        properties["or"] = array(filter.clone(), 16);
        properties["not"] = filter;
        filter = mcp_object(properties, &[]);
    }
    query_schema(mcp_object, scope, filter, |plan, tasks| {
        mcp_object(json!({"plans":plan,"tasks":tasks}), &[])
    })
}

pub fn request_schema() -> Value {
    let expr = json!({"$ref":"#/$defs/expression"});
    let mut leaves = Vec::new();
    for field in FilterField::ALL {
        let scalar = match field {
            FilterField::Id | FilterField::ProjectId => json!({"type":"string"}),
            FilterField::Status => {
                json!({"enum":["inbox","todo","in_progress","in_review","done","cancelled"]})
            }
            FilterField::Priority => json!({"enum":["p0","p1","p2","p3"]}),
            FilterField::CreatedAt => json!({"type":"string","format":"date-time"}),
            FilterField::Assignee => {
                json!({"oneOf":[object(json!({"self":{"const":true}}),&["self"]),object(json!({"logical_agent_id":{"type":"string","format":"uuid"}}),&["logical_agent_id"])]})
            }
            FilterField::ClaimActive
            | FilterField::DependenciesNone
            | FilterField::DependenciesSatisfied
            | FilterField::ReadinessUnblocked => json!({"type":"boolean"}),
        };
        for op in field.operators() {
            let mut props = json!({"field":{"const":field},"op":{"const":op}});
            let required = if *op == Operator::IsNull {
                &["field", "op"][..]
            } else {
                props["value"] = if *op == Operator::In {
                    array(scalar.clone(), 100)
                } else {
                    scalar.clone()
                };
                &["field", "op", "value"][..]
            };
            leaves.push(object(props, required));
        }
    }
    let leaf = json!({"oneOf":leaves});
    let mut schema = query_schema(
        object,
        json!({"oneOf":[object(json!({"all_visible":{"const":true}}), &["all_visible"]),object(json!({"inbox":{"const":true}}),&["inbox"]),object(json!({"project_ids":array(json!({"type":"string"}),100)}),&["project_ids"])]}),
        expr.clone(),
        |plan, tasks| json!({"oneOf":[object(json!({"plans":plan}),&["plans"]),object(json!({"tasks":tasks}),&["tasks"])]}),
    );
    use daruma_domain::TaskField;
    schema["x-field-ownership"] = json!({
        "title":TaskField::Title.owner(),"description":TaskField::Description.owner(),"project_id":TaskField::ProjectId.owner(),
        "status":TaskField::Status.owner(),"priority":TaskField::Priority.owner(),"source_event_id":TaskField::SourceEventId.owner(),
        "updated_by":TaskField::UpdatedBy.owner(),"membership":TaskField::Membership.owner()
    });
    schema["if"] = json!({"properties":{"resource":{"const":"projects"}}});
    schema["then"] = json!({"properties":{
        "filter":false,
        "scope":{"not":{"required":["inbox"]}},
        "select":{"items":{"enum":["id","title","description","created_at","updated_at"]}},
        "sort":{"items":{"properties":{"field":{"enum":["id","created_at"]}}}},
        "include":{"required":["tasks"]}
    }});
    schema["else"] = json!({"properties":{"include":{"required":["plans"]}}});
    schema["$defs"] = json!({"expression":{"oneOf":[leaf,object(json!({"and":array(expr.clone(),16)}), &["and"]),object(json!({"or":array(expr.clone(),16)}), &["or"]),object(json!({"not":expr}), &["not"])]}});
    schema
}
