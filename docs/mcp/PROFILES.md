# MCP tool-surface profiles

Daruma's MCP catalogue grew API-first to 125 tools. Most agent sessions
use a dozen of them, and a 125-tool `tools/list` burns context before the
user's request is even read. Profiles split the surface:

| Profile | Tools | Audience |
|---------|-------|----------|
| `default` | 35 — compact, workflow-first | Everyday agent work: materialize (plan+tasks, plan-only intake) → execute → close |
| `full` | complete catalogue | Power users, orchestrators, dashboards, backward compat |

`full` is always a strict superset of `default`.

## Selecting a profile

Resolution order (first match wins):

1. **Explicit override** — `daruma mcp --profile full` (stdio) or
   `POST /v1/mcp?profile=full` (HTTP).
2. **Environment** — `DARUMA_MCP_PROFILE=default|full` (aliases:
   `core` → default, `all`/`compat` → full).
3. **Built-in default** — `default`.

`tools/list` returns only the selected profile's tools. Tools hidden by the
profile are **not callable**: `tools/call` on a hidden tool returns a tool
error that names the tool and explains how to enable the full catalogue. Unknown
tool names keep their normal unknown-tool error.

Like every failed tool call, both come back as a tool result
`{"content": [{"type": "text", "text": "<message>"}], "isError": true}`, not as
a JSON-RPC error, so the model sees the message. JSON-RPC errors are reserved
for protocol failures (unknown method, `tools/call` without `name`).

## Typed workflow calls

Select `full` for the following operations. Each takes an explicit project UUID.
The default profile keeps the direct tools for clients with smaller context budgets.

| Tool | Inputs and verified result |
| --- | --- |
| `daruma_workspace_resume` | `project_id` returns the first summary pages of active plans and tasks. The reads use the caller's token. Continue each page with the corresponding list tool and its cursor. |
| `daruma_plan_upsert` | Supply `client_command_id`, `project_id`, and nonempty `tasks` with unique local keys and titles. Use `title` for creation or `plan_id` to append. A verified result includes the plan ID, key-to-task ID map, and server warnings after reading the graph. |
| `daruma_task_finish` | Supply `task_id`, `project_id`, the live `claim_id`, and an outcome `summary`. The authorized claim holder moves the task from in_progress to in_review. The status and comment commit together. A fresh task read confirms the status. The reviewer and run owner handle subsequent decisions. |

For example, submit this to `daruma_plan_upsert` with fresh UUIDs for the command
and the actual project. Each dependency names a key in the submitted batch.

```json
{
  "client_command_id": "00000000-0000-4000-8000-000000000001",
  "project_id": "00000000-0000-4000-8000-000000000002",
  "title": "Publish the release",
  "source": "issue:release-12",
  "tasks": [
    {"key": "check", "title": "Verify the package"},
    {"key": "publish", "title": "Publish the package", "depends_on": ["check"]}
  ]
}
```

The server evaluates the source URI under the project's intake policy. A
`needs_choice` result carries its authorized candidates. Ask for a decision,
reuse a plan with `plan_id`, or explicitly create a new one with `separate: true`.
For richer source chains, git context, or additional task fields use
`daruma_plan_materialize`. For missing inputs, read `missing_fields` and
`allowed_next_actions`. After a lost upsert response, replay identical inputs
and command UUID within the seven-day receipt window. Upsert returns a tool
error if validation or reading the target plan fails before submission.
It returns `unconfirmed` when submission or graph readback leaves the result
uncertain. Explicit JSON `null` counts as missing for required inputs and
uses the default for optional upsert fields. After an uncertain finish,
inspect the task and its comments before acting.

Two proposed operations require additional server contracts. A guarded
`task_start` requires a durable assignment revision and a compare-and-set
that rejects every live holder, including the same principal. The direct
`daruma_plan_drain_next` checks readiness and supports an expected task,
but permits same-agent refreshes. It remains available under its own semantics.
A `critique_respond` write requires a scoped finding revision, authenticated
author and immutable dispute history. The current audit acknowledgement
records a disposition and cannot represent that response.

## Migration

Before 0.3 the entire catalogue was always advertised. If your client
depends on advanced tools (history, documents, sessions, workspacegraph,
AI ops, bulk ops), pin the full surface explicitly:

```bash
# stdio (Claude Code, Codex, …)
claude mcp add daruma -- daruma mcp --profile full
# or
export DARUMA_MCP_PROFILE=full
```

```text
# HTTP (Cursor remote MCP)
url: http://localhost:8080/v1/mcp?profile=full
```

Guarantees:

- `full` keeps every tool name, input schema, and response shape unchanged.
- No tool was renamed or removed as part of profiles.
- There is no single generic `daruma_call` wrapper and none is planned —
  tools stay individually addressable (non-goal).

## Default profile composition

The `default` profile covers the complete everyday loop with one tool per
job — competing/overlapping alternatives stay in `full`:

| Domain | In `default` | In `full` only (rationale) |
|--------|--------------|----------------------------|
| Tasks | get, update, list, search, comment, set_status, set_priority, complete, reopen, can_start | bulk_set_status (bulk = orchestration), split, move_project (rare), delete (destructive), lesson_recall |
| Projects | project_list, project_use, workspace_info, healthz | project_create (rare), project_delete (destructive, two-step), workspace_resolve, workspace_list, project_move_workspace (registry ops) |
| Plans | plan_materialize (the only task intake), plan_create, plan_get, plan_list, plan_add_task (attach an existing task, not intake), amend_plan_task (plan-owned task fields), plan_set_status, plan_progress, plan_drain_next | plan_update, plan_remove_task, plan_reorder, plan_archive, plan_delete, plan_next_task (superseded by drain_next), plan_graph, plan_fanout, bulk_attach_to_plan |
| Runs | run_start, run_complete, run_abort, run_note_append | run_start_step, run_finish_step, run_log, run_notes_list (step-level tracing) |
| Coordination | claim, release, audit_findings, audit_finding_ack (findings must be reachable without REST; capability gating unchanged) | reserve_files, release_files, active_work, ready, ready_drain, doctor, suggest_files, inbox_pull, work_unit_* (5) (multi-agent orchestration), handoff_* (3; dispatch gates), audit_stuck_tasks / audit_duplicate_tasks / audit_unread_documents (advisory hygiene) |
| Relations | link, relations | unlink (destructive) |
| Lifecycle rules | evidence_submit, evidence_list | rule_create, rule_update, rule_disable, rule_list (defining rules is an admin act) |
| Search/graph | — (plain `search` is in Tasks) | workspacegraph_* (5; competes with list/search for inventory questions) |
| Documents | — | doc_* (7) |
| History | — | history_* (6; incl. destructive rollback) |
| AI | — | ai_analyze_complexity (open-world, costed) |
| Events/admin | healthz | subscribe_project, events_since, sessions (7), signals (2) |

Why each excluded group is `full`-only:

- **WorkspaceGraph / documents / history / sessions / signals / events** —
  introspection and audit surfaces. Valuable, but they compete with the
  one-obvious-tool rule (`list` vs `search` vs `workspacegraph_search`)
  and are almost never needed in a routine coding session.
- **AI tools** — open-world (call an LLM provider), cost money, and the
  calling agent usually *is* the LLM; exposing them by default invites
  recursion an operator didn't ask for.
- **Destructive tools** (`delete`, `project_delete`, `plan_archive`, `plan_delete`,
  `doc_archive`, `unlink`, `history_rollback`) — explicit opt-in via `full`.
- **Multi-agent coordination** (leases, ready pool, doctor) — only
  meaningful in parallel-agent setups, which are configured deliberately.

## Annotations

Every advertised tool carries a human-readable `title` plus MCP
`ToolAnnotations` (spec 2025-06-18): `readOnlyHint`, `destructiveHint`,
`idempotentHint`, `openWorldHint`. Internally each entry picks one preset
(`Read`, `Write`, `WriteIdem`, `Destructive`, `AiRead`, `AiWrite`) in
`crates/mcp/src/tools.rs` — there is no default, so a new tool cannot skip
the decision.

## Adding a new tool — checklist

1. Add the entry in `tool_definitions()` (`crates/mcp/src/tools.rs`) via the
   `tool(...)` constructor — name, **title**, decision-oriented description,
   schema, **domain**, **profile**, **annotation preset**. All fields are
   mandatory by construction.
2. Profile choice: `default` only if the tool is part of the everyday
   workflow *and* does not compete with an existing default tool for the
   same question. When in doubt → `full`.
3. Description style: one sentence of purpose, then when-to-use; add a
   safety caveat only for genuinely risky calls (destructive, archive-sized
   responses). Don't restate the schema.
4. Add the dispatch arm in `call_tool` and cover the tool in tests
   (`tools::profile_tests` asserts metadata invariants automatically; add
   behavior tests in `apps/server/tests/`).
5. If the tool is destructive or open-world, double-check the annotation
   preset — clients use these hints for confirmation UX.
