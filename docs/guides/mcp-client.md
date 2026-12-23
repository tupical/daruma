---
audience: developer
intent: reference
owner: Daruma
status: active
source_of_truth: docs/guides/mcp-client.md
last_verified: '2026-12-23'
---

# MCP client local data (`daruma mcp`)

The stdio MCP binary keeps **no** state in the repository. All on-disk
files for the client live under a single directory:

```text
~/.agents/daruma/
  credentials.json   # optional local/self-host profiles
  workspaces.json    # legacy scope bindings; imported to the server once,
                     # then renamed to workspaces.json.migrated
  data/              # server SQLite (default DARUMA_DATA_DIR)
    daruma.sqlite
    daruma.sqlite.archive.sqlite  # created on the first archive write
    bootstrap.token
```

## Environment

| Variable | Purpose |
|----------|---------|
| `DARUMA_WORKSPACE` | Workspace key (default: process CWD). Used to infer the nearest repo scope bound on the server (`/v1/repo-scopes`). |
| `DARUMA_PROJECT_ID` | Overrides the server-side scope binding for this session. |
| `DARUMA_AGENT_DIR` | Override agent data root (default `~/.agents/daruma`). |
| `DARUMA_WORKSPACES_FILE` | Override path of the legacy `workspaces.json` imported on startup (see [Migration](#migration)). |
| `DARUMA_API_URL` / `DARUMA_TOKEN` | Remote server (see [ai-agent.md](ai-agent.md)). `daruma mcp --api-url … --token …` overrides both. Without a token, `daruma mcp` reads the active profile from `credentials.json`; an explicit URL still replaces the profile's `server_url`. |
| `DARUMA_WORKSPACE_ID` | Optional workspace UUID sent as `X-Daruma-Workspace-Id`. If unset, a UUID-valued `DARUMA_WORKSPACE` is used, then `workspace_id` from the active profile in `credentials.json` — but only when that profile also supplied the token. With an explicit `DARUMA_TOKEN` / `--token` the profile is not read at all, so set `DARUMA_WORKSPACE_ID` alongside it. |

Server SQLite and bootstrap tokens live under **`~/.agents/daruma/data/`**
(`DARUMA_DATA_DIR` when overridden). See [local-dev-data.md](local-dev-data.md).

For IDE chat traceability (`daruma_session_start` + `metadata`), see
[agent-session-metadata.md](agent-session-metadata.md).

## Optional plan critique service

`POST /v1/plans/{id}/critique` evaluates locally by default. To use the
standalone MeiSei `critique-server`, set both variables **on the Daruma server**.

| Variable | Value |
|----------|-------|
| `MEISEI_CRITIQUE_URL` | Trusted service base URL: `https://…` or loopback `http://` (`127.0.0.1`, `localhost`, `[::1]`), typically `http://127.0.0.1:8095`. Other URLs are ignored and evaluation stays local. |
| `MEISEI_CRITIQUE_PLATFORM_SECRET` | Shared signing key matching the service's `CRITIQUE_PLATFORM_SECRET`. Keep it out of client configuration. |

Daruma checks access, project policy and revision before calling
`critique_evaluate` at `/v1/mcp`. The `critique.v1` snapshot contains plan and
project IDs, revision, success criteria, task titles, statuses and dependency
IDs, cancelled IDs in the project, policy and caller-supplied code observations.
Only configure a service trusted to read this data. The Bearer token is scoped
to the workspace, project and tool and lasts at most 60 seconds.

Preflight and receipt replay stay local. Missing configuration, an unsupported
snapshot (including more than 500 tasks), an invalid reply or a request failure
(five-second timeout) use the local evaluator. Daruma rechecks the snapshot
before writing, accounts for subplans and task acceptance evidence locally,
and preserves findings beyond the three visible ones. Permissions, limits,
receipts, persistence and independent dispute review remain with Daruma.

## Tool profiles

The advertised tool surface is profile-gated: `default` (compact,
workflow-first, 33 tools) or `full` (the complete catalogue). Select with
`daruma mcp --profile full`, `DARUMA_MCP_PROFILE=full`, or
`/v1/mcp?profile=full`; unset means `default`. Hidden tools are not
callable in `default` — the error names the fix. Composition, migration
notes, and the new-tool checklist live in
[../mcp/PROFILES.md](../mcp/PROFILES.md).

## Token-safe recipes

Use one scoped inventory call first. Do not fan out into archive/history/graph
tools unless the user explicitly asks for that wider context.

| Question | Recipe | Max calls | Forbidden default |
|----------|--------|-----------|-------------------|
| What is open? | `daruma_list` with `status="active"` and `project_id`, `project_scope`, or `scope_path`. Keep the first page small (`limit=10` where supported). | 1 | `status="all"`, completed/archive scans, workspacegraph discovery |
| What is my active work? | `daruma_list` scoped to the project with `status="in_progress"`; filter by owner/client only when the tool/request supports it. | 1-2 | unscoped all-project inventory, session/history scans |
| What is the active plan? | `daruma_plan_list` with active statuses scoped to the project; `sort="updated" limit=1` returns the most recently updated one (the default order is by creation); if one plan must be inspected, call `daruma_plan_get` for that id. | 2 | `plan_list status="completed"`, enumerating completed plans |
| What tasks belong to this branch? | `daruma_search` for `branch:<name>` with `scope="comments"` and project scope. | 1 | using search as general inventory, workspacegraph search first |
| Close completed work. | `daruma_list status="active"` scoped to the project, then mutate only tasks whose completed state is confirmed by local evidence. | 1+N | bulk-closing unverified tasks, `status="all"` cleanup sweeps |

When a response reports more pages or a broader archive, show that fact to the
user and wait for an explicit request before fetching more.

## Remote HTTP MCP

`apps/server` exposes MCP over HTTP at `/v1/mcp`. Cursor can use a remote
entry with URL + headers, so no long-running `daruma mcp` stdio process is
needed:

```json
{
  "mcpServers": {
    "daruma": {
      "url": "http://localhost:8080/v1/mcp",
      "headers": {
        "Authorization": "Bearer ta_svc_..."
      }
    }
  }
}
```

Generate the same shape from the Rust CLI:

```bash
daruma install --print-config cursor
```

Persist a self-host or local profile into `credentials.json`:

```bash
DARUMA_API_URL=http://127.0.0.1:8080 \
DARUMA_TOKEN=ta_svc_... \
daruma install --mode self-host -y
```

For local mode, `DARUMA_TOKEN` may be omitted when
`$DARUMA_DATA_DIR/bootstrap.token` exists. If `DARUMA_DATA_DIR` is unset,
the CLI checks `$DARUMA_AGENT_DIR/data/bootstrap.token`, else
`~/.agents/daruma/data/bootstrap.token` — the same directory the server uses
(see [local-dev-data.md](local-dev-data.md#defaults-in-code)).

`daruma mcp` stdio remains available for clients that do not support remote
HTTP MCP.

## Repo scope bindings

Repo scope bindings (`scope_path → project_id`) are stored on the server in
the `repo_scopes` table, not in a local file. `GET /v1/repo-scopes` returns
every binding; `PUT /v1/repo-scopes` with
`{"scope_path": "...", "project_id": "..."}` upserts one, and
`"project_id": null` removes it:

```json
[
  { "scope_path": "/home/you/projects/daruma", "project_id": "01900000-0000-7000-8000-000000000001" },
  { "scope_path": "/home/you/projects/daruma-secondary", "project_id": "01900000-0000-7000-8000-000000000002" }
]
```

The server stores paths in canonical form (trailing slash trimmed, Windows
spellings such as `C:\Repos\app` and `C:/Repos/app/` collapse to one row).
Because bindings are server-side, local stdio sessions and hosted
(`/v1/mcp`) sessions resolve the same mapping. A server that predates
`/v1/repo-scopes` yields no bindings; explicit `project_id` arguments keep
working there.

Bind repo scopes via MCP tool `daruma_project_use` or override the whole
session with env `DARUMA_PROJECT_ID`. When a `scope_path` has no binding and
the server runs with `DARUMA_AUTO_PROVISION_REPO_PROJECT` on (default off),
the client asks `POST /v1/repo-scopes/provision` to create and bind a project
named after the directory.

For multi-repo folders, add one binding per repository. Task tools resolve project
scope in this order:

1. explicit `project_id`
2. explicit `project_scope` (or `scope` on tools where `scope` is not already a domain filter)
3. explicit `scope_path`
4. `DARUMA_PROJECT_ID`
5. nearest configured repo path prefix for `DARUMA_WORKSPACE` / process CWD

A relative `scope_path` resolves against the local workspace key
(`DARUMA_WORKSPACE`, else the CWD of `daruma mcp`), so it works only in a
stdio session. A hosted (`/v1/mcp`) session has no workspace key: pass an
absolute `scope_path` — POSIX (`/home/you/repo`), Windows (`C:\Repos\app`,
`C:/Repos/app`) or UNC (`\\host\share`). A relative one is rejected with
"relative `scope_path` … needs a local workspace; pass an absolute path", and
`daruma_project_use` without `scope_path` fails with "no local workspace for
this MCP session; pass `scope_path`". Step 5 never applies there either, so an
unscoped hosted call has no default project.

Supported launch modes:

- When MCP starts inside one configured repo, unscoped calls use that repo's
  project id.
- When MCP starts in a parent folder that contains multiple configured repos,
  there is no default project. Calls that need a project must pass `project_id`,
  `project_scope`, or `scope_path`; `daruma_workspace_info` returns every
  known repo scope and the inference error.
- When `daruma_list` or `daruma_plan_list` (without `source`) is called
  without a resolvable project, it does not fall back to listing every
  project's tasks or plans. It returns a compact
  `needs_project_selection` response with project ids/titles/slugs. Ask the
  user which project to use and bind it with the repository's absolute root
  path, e.g.
  `daruma_project_use {"project_id": "<id>", "scope_path": "/home/you/projects/daruma"}`
  (its `next_tool` carries the same two arguments). Then retry the same tool
  with that `scope_path` or `project_id`. The binding is persisted
  server-side, but a parent folder or a hosted session still has no default
  project, so later calls keep passing `scope_path` or `project_id`.
- An explicit `project_id: "all"` is the opt-in cross-project listing: it
  spans every project the token may read, drops foreign projects before
  pagination, and keeps the `status`, `limit` and `cursor` filters.
- `status` is optional on the list tools: `daruma_list` defaults to `active`,
  `daruma_plan_list` to `draft,active`. There is no `ready`/`blocked` task
  status — ready plan tasks come from `daruma_plan_progress` /
  `daruma_plan_drain_next`, and the 400 for an unknown status lists the valid
  values.
- Id parameter names differ between tools, so the mismatched name is
  accepted as an alias. Every task, plan, run, document, session, rule, work
  unit, artifact and relation tool takes its schema name, the kind's own name
  (`task_id`, `plan_id`, `run_id`, `doc_id` / `document_id`, `session_id`,
  `rule_id`, `work_unit_id`, `artifact_id`, `relation_id`) or the generic `id`:
  `daruma_get {task_id}`, `daruma_comment {id}` and
  `daruma_plan_progress {id}` all work. The schemas of the key tools —
  `daruma_get`, `daruma_update`, `daruma_set_status`, `daruma_complete`,
  `daruma_comment`, `daruma_relations`, `daruma_claim`, `daruma_release`,
  `daruma_plan_get`, `daruma_plan_progress`, `daruma_plan_drain_next`,
  `daruma_plan_next_task` — list both names and require neither, so a client
  that validates arguments against the schema accepts either one; a call with
  neither passes the schema and fails in the tool with the accepted names.
  Every other tool's schema lists and requires only its own name
  (`daruma_run_complete` requires `run_id`): the tool itself still accepts the
  alias, so a client that sends arguments unchecked may pass `id` there, but
  a client that validates against the schema rejects that call before it is
  sent — use the schema name outside the key tools. "At least one of" is not
  expressed as a top-level `anyOf`: the Anthropic API rejects tool schemas
  with a top-level `anyOf`/`oneOf`/`allOf`, and no tool schema has one. The
  call examples and the key-tool list above are checked against the published
  schemas (`crates/mcp/tests/it/schema_id_alias_contract.rs`). Bulk tools take
  `ids` or `task_ids` (an array, or a single `task_id`). A tool with two ids of
  different kinds (`daruma_plan_add_task`, `daruma_run_start_step`, …) lets a
  generic `id` fill the missing one; `daruma_doc_link_task` too: beside
  `document_id` an `id` names the task, while an explicit `task_id: null`
  still unlinks and `id` alone names the document. `from_work_unit_id` /
  `to_work_unit_id` of `daruma_handoff_request` take no alias. `run_id` is
  optional on `daruma_plan_next_task` — the server generates one. An id whose prefix names
  another kind (`pln_…` where a task is expected) fails before any request, and
  a missing id lists the accepted names. Bare UUIDs carry no kind, so a plan
  UUID sent to a task tool still reaches the server and returns 404. Project,
  agent, workspace, handoff, finding, history and graph-node ids keep their
  single name.
- The same server-side bindings serve both modes. To bind projects while
  running from a parent folder, call `daruma_project_use` once per repository
  with an absolute `scope_path`, e.g.
  `{"project_id": "<id>", "scope_path": "/home/you/projects/daruma"}`. A
  relative `scope_path` resolves from `DARUMA_WORKSPACE` / process CWD only in
  a stdio session; a hosted session rejects it.

## Migration

Earlier clients kept bindings in `~/.agents/daruma/workspaces.json`
(`DARUMA_WORKSPACES_FILE` when overridden), shaped
`{"workspaces": {"<repo path>": "<project id>"}}`. On `daruma mcp` (stdio)
startup the client imports that file into the server:

1. If `~/.agents/daruma/workspaces.json` is missing, it is first copied from
   the first existing legacy location:
   1. `~/.config/daruma/workspaces.json`
   2. `$XDG_CONFIG_HOME/daruma/workspaces.json`
   3. `./daruma/workspaces.json` (old repo-local path — do not commit this)

   The legacy source is not deleted: remove it after the import, or it is
   copied and imported again on the next startup.
2. Each non-empty binding is sent to `PUT /v1/repo-scopes`. A binding whose
   project no longer exists (HTTP 404) is dropped.
3. After all bindings are pushed, the file is renamed to
   `workspaces.json.migrated` and is no longer read. Bindings are managed
   only on the server from then on; editing the renamed file has no effect.

If any other `PUT` fails, the file stays in place and the import is retried
on the next startup. Hosted `/v1/mcp` sessions never read a local
`workspaces.json`.

## Do not use

- `~/.config/daruma/` — retired in favour of `~/.agents/daruma/`
- `./daruma/workspaces.json` in the git tree
- `.local-data/` — unused; ignored if present in a checkout

## Versioned read queries

Use `POST /v1/query` or `daruma_query` in the full MCP profile. Its arguments are
the REST body. Check `initialize.capabilities.experimental["daruma/query"]` for
the contract version and unavailable operations. An older server can still serve
ordinary lists. A client that needs an exact selection must report unsupported
queries instead of substituting a legacy list. Both transports authenticate and
authorize the request before returning rows. The full-profile tool schema shows
three levels of filter expressions. Both transports validate up to six levels,
counting the outer expression and the leaf.

This query returns every visible project and the creation date of its latest
task, including closed tasks. The nested limit applies to each project. Empty
projects return `"tasks": null`. To continue the project list, send the same
request with its `next_cursor`.

```json
{
  "query_version": 1,
  "resource": "projects",
  "scope": {"all_visible": true},
  "select": ["id", "title"],
  "include": {
    "tasks": {
      "select": ["created_at"],
      "sort": [
        {"field": "created_at", "direction": "desc"},
        {"field": "id", "direction": "asc"}
      ],
      "limit": 1
    }
  }
}
```

Task queries accept recursive `and`, `or`, and `not` expressions and typed
`{field, op, value}` leaves. A null test uses `is_null` with the value omitted.
`dependencies.none` means the union of current incoming Blocks and every plan
membership's prerequisites is empty. `dependencies.satisfied` means every
prerequisite in that union exists and is Done. An empty set satisfies both.
A missing prerequisite or unavailable permission produces an error. A successful
page contains exactly the selected fields. Nullable selected fields are present
with JSON null. `has_more` is true exactly when a continuation cursor is present.
The default order is creation time followed by ID ascending. A page is a single
read snapshot. Between pages data and permissions can change. Cursors are bound
to the query, authority and database and expire on server restart.

The versioned request reserves `assignee.eq({"self":true})` for durable
assignment to the acting logical agent. Assignment records belong to the sticky
assignment writer. They carry the assignee, next action, reason, author,
assignment time, original age and optional explicit end condition. Claim expiry
or a change of holder does not end an assignment. The read adapter uses the nullable `tasks.assignee_logical_agent_id` projection
when installed. The hosted gateway checks the selected logical agent in the
authenticated account and workspace and binds the resolved alias group to the
request and cursor. The selected value is null or `{"logical_agent_id":"…"}`.
A missing assignment projection or readiness evaluator returns
`query_capability_unavailable`. Standalone OSS requires a trusted identity
adapter for equality with a logical agent.

Task `revision` projects the last update's event ID. The originating
`source_event_id`, update actor, creator, result owner, durable assignee and
current holder have distinct meanings. The task field ownership taxonomy in
`daruma_domain::field_ownership` governs amendments and execution updates.
Selecting a field grants read access only.

A project-scoped caller can read an accessible task with `daruma_get` even when
a blocker belongs to another project. The response contains the task and its
current claim.

A linked read grant requires an authenticated Task or Plan root and a verified
typed relationship. A linked-context adapter must return the stable owner
reference, `is_foreign` relative to the acting owner, the root reference and the
relationship that granted access. Clients cannot supply an owner or grant in the
AST. Selecting `include.plans.select: ["description", "read_context"]` on a task
returns the complete plan description and the stored membership that grants access.
The caller needs TaskRead on the root and PlanRead. Each query page checks the
current root scope and current memberships. Direct plan reads and writes use
their own permissions.

`owner_ref` is a tagged object: `{"kind":"user","id":"<uuid>"}`,
`{"kind":"workspace"}`, or `{"kind":"unknown"}`. `is_foreign` compares two
identified users. It is JSON null for legacy owners without an ID, for non-user
owners, and when there is no authenticated user principal.

Use `daruma_workspacegraph_context` with a task or plan node and `view=linked`
to page through live plan memberships, current task relations, comments,
documents and non-deprecated artifacts. Each page rechecks the root and
returns whole text fields. Both `linked` and `summary` accept a `budget` of
1024–65536 bytes (default 8192). If the first item exceeds the budget, increase
it and retry. Pass `next_cursor` as `cursor` with the same root for the next page.

A workspace graph lineage string does not grant access.
`daruma_get`, `daruma_search`, `daruma_doc_get`, and `daruma_plan_get` (detail view) accept
`root_task_id` for a contextual read.

### Versioned owner links

In `view=linked`, the optional `read_context.owner_link` identifies a target by
`owner`, `kind` and `id`. Local entities use `owner: "daruma"` and a prefixed ID.
Direction is relative to the read root.

| Item | `relation` | `direction` |
|---|---|---|
| Root task or plan | `self` | `outgoing` |
| Linked task | First edge of the path, one of `blocks`, `relates_to`, `duplicates`, `plan_task` | `outgoing` if the first edge leaves the root, `incoming` if it points to the root |
| Comment on a reachable task | `comment_on` | `outgoing` |
| Document or artifact attached to a reachable task | `attached_to` | `outgoing` |
| Source of a linked plan | `derived_from` | `outgoing` |

Membership points from plan to task. When several paths reach the same task,
Daruma returns it once, using the lexicographically smallest pair
`(relation, direction)`. With `root_task_id`, `daruma_doc_get` and the detail
view of `daruma_plan_get` return the same links as the task-rooted graph.

A linked plan with a visible `source_ref` uses `kind: "source"` and the original
reference as its ID. HTTP and HTTPS sources use `owner: "external"`. Other
references such as `note:...` and `self://...` use `owner: "daruma"`. For a
plan-rooted read, Daruma omits the source link of any plan outside the
token's project scope. Daruma does not contact the source.

Pass an optional string `expected_version` to `daruma_workspacegraph_context`
with `view=linked` or to `daruma_doc_get` with `root_task_id`. The comparison
applies independently to each locally owned document. Its `version` is the current
record revision as a string. Renaming, freezing or archiving the document also
changes this revision. A known revision is `current` when the pin matches or
is omitted, and `stale` when it differs. Both resolutions return the current
revision. A missing revision gives `version: null` and `resolution: "unverified"`.

Artifact versions are caller-supplied labels and always remain `unverified`,
even when the label matches the pin. Tasks, comments, plans and source links
have no confirmed version and are also `unverified`. The `unavailable` state
means the requested body could not be read. Links grant no access. An unreadable item
and its link are omitted just like a missing item.

### Reading document and artifact bodies

`daruma_doc_get` preserves the string `document.content`. Check `content_state`
before using it. Daruma returns non-empty local text first (`local`), then a
verified archive copy (`archived`). It never fetches an external URI. A failed
read returns `unavailable`, an empty string and MCP `incomplete: true`. The
context link then reports `resolution: "unavailable"`. This read does not
advance the read counter or justify a read receipt.

Pass `metadata_only: true` to `daruma_doc_list`, `daruma_artifact_list` or
`daruma_role_artifact_list`, or `metadata_only=true` on the
HTTP document, artifact or role-artifact list. Body fields are empty or null.
The state describes the recorded source, including `external` for an external
reference without local bytes. A metadata response proves no body was read.
Lists return bodies by default.

The item's `owner_link` contains `owner`, `uri`, `version`, `sha256` and
`state`. It is null when ownership is unknown. Only a valid `file://` artifact
URI implies Git. Document kinds, audit labels and `env://` imply no owner.
For a linked body, `read_context.owner_link` keeps the relationship and uses
the owner's URI as its ID. Owner versions are unverified labels. A document
rule with `min_version: "latest"` requires an exact external version or the
current local revision for a Daruma document. An unknown version on a known
document blocks the rule.

### Preparing the isolated archive

Use the HTTP routes below under `/v1/projects/{project_id}`. D1 keeps existing
writers and original bodies.

* `POST /owner-link` requires ProjectWrite and, for documents, DocumentWrite.
  Send `{"kind":"document","id":"<id>","link":{"owner":"git","uri":"file://docs/spec.md","version":"<commit>","sha256":"<64 hex digits>"}}`.
  For `kind: "artifact"` hash the stored role JSON bytes or the plain artifact
  description. Hash the exact UTF-8 body with SHA-256 whenever Daruma holds it.
  Use credential-free URIs without query or fragment. Allowed external owners
  are `git`, `shirabe`, `bunko`, `meisei`, `kioku` and `producer`.
* Admins call `POST /archive/prepare` with `{}` for a preview. Send
  `{"dry_run":false,"limit":50}` to copy unowned bodies, including both sides
  of each revision. Pass `report.next_cursor` as `cursor` until null. The
  limit is 1–200 body slots. Review counters and `report.failures` on each page.
  The archive commits before the workspace link. Retry interrupted pages safely.
* Run `POST /archive/verify` from the first page with the same pagination.
  It rereads each linked copy, checks its digest, URI and any remaining local
  bytes. Repeat preparation after concurrent edits. Only the server issues
  `archive://sha256/<hash>`. Use `GET /archive/{hash}` with the source project's
  read access. Missing and inaccessible copies both return 404.

Back up the workspace DB and its sibling `<database-path>.archive.sqlite` as
a pair with writes paused, using SQLite backups or a clean shutdown. Restore
both together and verify every project before resuming migration. In-memory
workspaces have a separate volatile archive.

Before D2, confirm owner versions or verified copies for all bodies, resolve
failed pages and test recovery without local text. Account for all four
document copies in the removal and replay checks — `documents.content`,
`entity_versions` snapshots and diffs, document create/replace/append event
payloads, and `workspacegraph_nodes.text` with its FTS index. Check artifact
descriptions and `role_payload_json` separately. Archive preparation alone
leaves those copies intact.
