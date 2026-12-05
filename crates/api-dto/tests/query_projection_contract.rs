use daruma_api_dto::query::{ProjectRow, QueryResponse, TaskRow};

#[test]
fn project_without_tasks_remains_in_the_result() {
    let response = r#"{"query_contract":"daruma_query_v1","resource":"projects","semantics_version":"task_start_v1","query_hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","items":[{"id":"00000000-0000-0000-0000-000000000001","title":"Empty","tasks":null}],"next_cursor":null,"has_more":false,"complete":true,"evaluated_at":"2026-01-01T00:00:00Z","consistency":"request_snapshot"}"#;
    let page: QueryResponse<ProjectRow> = serde_json::from_str(response).unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].tasks, Some(None));
}

#[test]
fn selected_null_is_distinct_from_an_unselected_field() {
    let row: TaskRow = serde_json::from_str(r#"{"project_id":null,"assignee":null}"#).unwrap();
    assert_eq!(row.project_id, Some(None));
    assert_eq!(row.assignee, Some(None));
    assert_eq!(row.revision, None);
    assert_eq!(
        serde_json::to_value(row).unwrap(),
        serde_json::json!({"project_id":null,"assignee":null})
    );
}

#[test]
fn non_nullable_selected_fields_reject_null() {
    assert!(serde_json::from_str::<TaskRow>(r#"{"title":null}"#).is_err());
}

#[test]
fn projection_accepts_daruma_formatted_ids() {
    assert!(serde_json::from_str::<ProjectRow>(
        r#"{"id":"prj_00000000-0000-0000-0000-000000000001"}"#
    )
    .is_ok());
    assert!(serde_json::from_str::<TaskRow>(
        r#"{"project_id":"prj_00000000-0000-0000-0000-000000000001"}"#
    )
    .is_ok());
}

#[test]
fn has_more_requires_a_continuation_cursor() {
    let response = r#"{"query_contract":"daruma_query_v1","resource":"projects","semantics_version":"task_start_v1","query_hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","items":[],"next_cursor":null,"has_more":true,"complete":true,"evaluated_at":"2026-01-01T00:00:00Z","consistency":"request_snapshot"}"#;
    assert!(serde_json::from_str::<QueryResponse<ProjectRow>>(response).is_err());
}

#[test]
fn cursor_and_has_more_agree_in_both_directions() {
    let base = serde_json::json!({"query_contract":"daruma_query_v1","resource":"tasks","semantics_version":"task_start_v1","query_hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","items":[],"complete":true,"evaluated_at":"2026-01-01T00:00:00Z","consistency":"request_snapshot"});
    for (cursor, more, valid) in [
        (None, false, true),
        (None, true, false),
        (Some("next"), true, true),
        (Some("next"), false, false),
        (Some(""), true, false),
    ] {
        let mut wire = base.clone();
        wire["next_cursor"] = serde_json::json!(cursor);
        wire["has_more"] = more.into();
        let page = serde_json::from_value::<QueryResponse<TaskRow>>(wire.clone());
        assert_eq!(page.is_ok(), valid);
        if let Ok(mut page) = page {
            assert_eq!(serde_json::to_value(&page).unwrap(), wire);
            page.has_more = !page.has_more;
            assert!(serde_json::to_value(&page).is_err());
        }
    }
}

#[test]
fn canonical_hash_and_strict_projection_contract() {
    use daruma_api_dto::query::QueryRequest;
    let q = serde_json::json!({"query_version":1,"resource":"tasks","scope":{"all_visible":true},"filter":{"field":"created_at","op":"eq","value":"2026-01-01T00:00:00Z"}});
    let hash = serde_json::from_value::<QueryRequest>(q.clone())
        .unwrap()
        .query_hash();
    let mut explicit = q.clone();
    explicit["limit"] = 1.into();
    explicit["filter"]["value"] = "2025-12-31T19:00:00-05:00".into();
    explicit["sort"] = serde_json::json!([{"field":"created_at","direction":"asc"},{"field":"id","direction":"asc"}]);
    assert_eq!(
        hash,
        serde_json::from_value::<QueryRequest>(explicit)
            .unwrap()
            .query_hash()
    );
    for (key, value) in [
        ("query_version", 2.into()),
        ("filter", serde_json::Value::Null),
        ("resource", "plans".into()),
        ("select", serde_json::json!(["id", "id"])),
        (
            "include",
            serde_json::json!({"plans":{"select":["id"]},"tasks":null}),
        ),
    ] {
        let mut invalid = q.clone();
        invalid[key] = value;
        assert!(
            serde_json::from_value::<QueryRequest>(invalid).is_err(),
            "{key}"
        );
    }
}

#[test]
fn selected_assignment_is_a_typed_logical_reference() {
    let id = "00000000-0000-0000-0000-000000000001";
    let expected = serde_json::json!({"assignee":{"logical_agent_id":id}});
    let row: TaskRow = serde_json::from_value(expected.clone()).unwrap();
    assert_eq!(serde_json::to_value(row).unwrap(), expected);
    for invalid in [
        serde_json::json!(id),
        serde_json::json!({"holder":id}),
        serde_json::json!({"role":"builder"}),
    ] {
        assert!(
            serde_json::from_value::<TaskRow>(serde_json::json!({"assignee":invalid})).is_err()
        );
    }
}

#[test]
fn provenance_and_read_grant_are_output_only() {
    let id = "00000000-0000-0000-0000-000000000001";
    let context = serde_json::json!({"owner_ref":{"kind":"user","id":id},"root_ref":{"task":id},"is_foreign":true,"access_via":"plan_membership"});
    let row = serde_json::json!({"read_context":context,"source_event_id":null,"revision":id});
    assert_eq!(
        serde_json::to_value(serde_json::from_value::<TaskRow>(row.clone()).unwrap()).unwrap(),
        row
    );
    let forged = serde_json::json!({"query_version":1,"resource":"tasks","scope":{"all_visible":true},"read_context":context});
    assert!(serde_json::from_value::<daruma_api_dto::query::QueryRequest>(forged).is_err());
}

#[test]
fn owner_comparison_requires_two_user_uuids() {
    use daruma_api_dto::query::OwnerRef;
    use serde_json::json;
    let id = "00000000-0000-0000-0000-000000000001"
        .parse::<uuid::Uuid>()
        .unwrap();
    for (stored, expected) in [
        (json!({"kind":"user","id":id}), OwnerRef::User { id }),
        (json!({"kind":"user"}), OwnerRef::Unknown),
        (json!({"kind":"user","id":"legacy"}), OwnerRef::Unknown),
        (json!({"kind":"agent","id":id}), OwnerRef::Unknown),
        (json!({"kind":"workspace"}), OwnerRef::Workspace),
    ] {
        let owner = OwnerRef::from_stored(&stored);
        assert_eq!(owner, expected);
        assert_eq!(owner.is_foreign(None), None);
        assert_eq!(
            owner.is_foreign(Some(id)),
            matches!(owner, OwnerRef::User { .. }).then_some(false)
        );
    }
    assert!(serde_json::from_value::<OwnerRef>(json!({"kind":"user","id":"legacy"})).is_err());
}
