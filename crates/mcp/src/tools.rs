//! MCP tool catalogue + dispatch.
//!
//! Every tool is a thin shim over a `daruma-server` HTTP endpoint —
//! the inputs come in as JSON arguments from the MCP client and the
//! outputs are forwarded as JSON `content` text frames.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::client::ApiClient;
use crate::session_metadata;
use crate::workspace;

mod workflow;

/// In-memory store of one-time confirm tokens used by `daruma_project_delete`.
///
/// `token → (project_id, issued_at)`.  Tokens expire after [`CONFIRM_TTL`].
/// Cleared on MCP process restart — that is by design: the agent must
/// regenerate the token within the same session.
fn confirm_store() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    static STORE: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

const CONFIRM_TTL: Duration = Duration::from_secs(300);
const MCP_DEFAULT_COLLECTION_LIMIT: usize = 10;
const MCP_MAX_COLLECTION_LIMIT: usize = 500;

enum ProjectFilter {
    All,
    Project(String),
    None,
}

fn random_confirm_token() -> String {
    // 128-bit random token, formatted as a UUID.
    uuid::Uuid::new_v4().to_string()
}

fn issue_confirm_token(project_id: &str) -> String {
    let token = random_confirm_token();
    let now = Instant::now();
    let mut guard = confirm_store().lock().expect("confirm_store poisoned");
    // Sweep expired tokens opportunistically to keep the map small.
    guard.retain(|_, (_, ts)| now.duration_since(*ts) < CONFIRM_TTL);
    guard.insert(token.clone(), (project_id.to_string(), now));
    token
}

/// Consume `token`. Returns `Ok(())` if it exists, matches `project_id`, and
/// has not expired; otherwise `Err(reason)`.  The token is removed from the
/// store on every call so a leaked one cannot be replayed.
fn consume_confirm_token(token: &str, project_id: &str) -> std::result::Result<(), &'static str> {
    let mut guard = confirm_store().lock().expect("confirm_store poisoned");
    let (pid, issued_at) = guard.remove(token).ok_or("confirm_token_unknown_or_used")?;
    if Instant::now().duration_since(issued_at) >= CONFIRM_TTL {
        return Err("confirm_token_expired");
    }
    if pid != project_id {
        return Err("confirm_token_project_mismatch");
    }
    Ok(())
}

/// Tool surface profile — which subset of the catalogue is advertised.
///
/// * `Default` — compact, workflow-first surface for everyday agent work.
/// * `Full`    — the complete catalogue (backward-compatible superset).
///
/// Resolution order: explicit override (CLI `--profile`, `/v1/mcp?profile=`)
/// → `DARUMA_MCP_PROFILE` env → built-in `Default`. Clients that need the
/// advanced tools must opt into `full` (see docs/mcp/PROFILES.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolProfile {
    Default,
    Full,
}

impl ToolProfile {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "default" | "core" => Some(Self::Default),
            "full" | "all" | "compat" => Some(Self::Full),
            _ => None,
        }
    }

    /// Resolve from `DARUMA_MCP_PROFILE`; unset or unrecognized → `Default`.
    pub fn from_env() -> Self {
        std::env::var("DARUMA_MCP_PROFILE")
            .ok()
            .and_then(|v| Self::parse(&v))
            .unwrap_or(Self::Default)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Full => "full",
        }
    }
}

/// Internal grouping of tools by workflow domain. Never serialized to MCP
/// clients; exists so catalogue audits and profile composition stay explicit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolDomain {
    Tasks,
    Projects,
    Plans,
    Runs,
    Coordination,
    Sessions,
    Signals,
    Relations,
    WorkspaceGraph,
    Documents,
    History,
    Ai,
    Events,
    Admin,
}

/// Feature tier in the Meisei/Daruma three-tier rubric. Internal catalogue
/// metadata; never serialized to MCP clients.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Core,
    Enhancing,
    Extending,
}

impl Tier {
    pub fn ru_label(self) -> &'static str {
        match self {
            Self::Core => "основные",
            Self::Enhancing => "усиливающие",
            Self::Extending => "расширяющие",
        }
    }
}

/// MCP `ToolAnnotations` (spec 2025-06-18): behavior hints for clients.
#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    pub read_only_hint: bool,
    pub destructive_hint: bool,
    pub idempotent_hint: bool,
    pub open_world_hint: bool,
}

/// Annotation presets. Every tool entry must pick one — there is no
/// `Default` impl on purpose, so a new tool cannot skip the decision.
#[derive(Clone, Copy, Debug)]
enum Ann {
    /// Pure read: no state change, repeatable.
    Read,
    /// Mutating, additive (create/append), not idempotent.
    Write,
    /// Mutating but idempotent (set-style updates, releases).
    WriteIdem,
    /// Deletes/archives/overwrites user-visible data.
    Destructive,
    /// LLM-backed, talks to an external model, persists results.
    AiWrite,
}

impl Ann {
    fn build(self) -> ToolAnnotations {
        let (read_only, destructive, idempotent, open_world) = match self {
            Ann::Read => (true, false, true, false),
            Ann::Write => (false, false, false, false),
            Ann::WriteIdem => (false, false, true, false),
            Ann::Destructive => (false, true, false, false),
            Ann::AiWrite => (false, false, false, true),
        };
        ToolAnnotations {
            read_only_hint: read_only,
            destructive_hint: destructive,
            idempotent_hint: idempotent,
            open_world_hint: open_world,
        }
    }
}

/// Static description of a tool, returned by `tools/list`.
///
/// `domain`, `profile`, and `tier` are internal catalogue metadata (skipped in
/// serialization); everything else maps 1:1 onto the MCP `Tool` object.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ToolDefinition {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    pub annotations: ToolAnnotations,
    #[serde(skip)]
    pub domain: ToolDomain,
    #[serde(skip)]
    pub profile: ToolProfile,
    #[serde(skip)]
    pub tier: Tier,
}

#[allow(clippy::too_many_arguments)]
fn tool(
    name: &'static str,
    title: &'static str,
    description: &'static str,
    input_schema: Value,
    domain: ToolDomain,
    profile: ToolProfile,
    tier: Tier,
    ann: Ann,
) -> ToolDefinition {
    ToolDefinition {
        name,
        title,
        description,
        input_schema,
        annotations: ann.build(),
        domain,
        profile,
        tier,
    }
}

/// Full catalogue of tools (the `full` profile). Use
/// [`tool_definitions_for`] to get a profile-filtered surface.
pub fn tool_definitions() -> Vec<ToolDefinition> {
    use ToolDomain as Dom;
    const D: ToolProfile = ToolProfile::Default;
    const F: ToolProfile = ToolProfile::Full;
    const C: Tier = Tier::Core;
    const E: Tier = Tier::Enhancing;
    const X: Tier = Tier::Extending;

    vec![
        // ── Tasks ─────────────────────────────────────────────────────────
        // Intake is plan-only (ADR-0007): tasks are materialized by a plan via
        // `daruma_plan_materialize`. The former create/capture tools are gone
        // from the catalogue; calling them returns a bridge error naming the
        // replacement.
        tool(
            "daruma_plan_materialize",
            "Materialize plan with tasks",
            "Atomic intake. Tasks inherit project, source and git context. Set plan.source.ref (URI) or plan.source.label, and plan.git_context.branch. On plan_choice_required use plan.id for the same subject, else plan.separate.",
            schema_plan_materialize(),
            Dom::Plans, D, C, Ann::Write,
        ),
        tool(
            "daruma_get",
            "Get task",
            "Read task details when a list row is insufficient. max_tokens bounds prose; dedup may return unchanged. comments=true always adds full comments.",
            with_id_alias(schema_get_task(), "id", "task_id"),
            Dom::Tasks, D, C, Ann::Read,
        ),
        tool(
            "daruma_update",
            "Update task",
            "Update a task's title, description, due_at or git_context (where the work lives: branch/head_sha/mr_url/repo; null clears). Under plan-only intake title/description are plan-owned — use daruma_amend_plan_task. Status/priority: daruma_set_status / daruma_set_priority.",
            with_id_alias(schema_update(), "id", "task_id"),
            Dom::Tasks, D, C, Ann::WriteIdem,
        ),
        tool(
            "daruma_amend_plan_task",
            "Amend plan task",
            "Amend the plan-owned fields (title/description/project_id) of a plan member task. Required under plan-only intake (otherwise daruma_update also works). Pass plan_id, task_id and a patch of only plan-owned fields; status/priority/triage_state/due_at go through daruma_set_status, daruma_set_priority, daruma_update.",
            schema_amend_plan_task(),
            Dom::Plans, D, C, Ann::WriteIdem,
        ),
        tool(
            "daruma_query", "Query tasks or projects",
            "Typed query v1. Scope is intersected with authenticated access. Requested operations must be available.",
            daruma_api_dto::query_schema::mcp_request_schema(),
            Dom::Tasks, F, C, Ann::Read,
        ),
        tool(
            "daruma_list",
            "List tasks",
            "List tasks — the default for \"what's open / inventory\"; call it first, no `daruma_healthz` preflight (a transport error means the server is down). `view=summary` rows carry id/title/status/priority/project — `daruma_get`/`view=detail` only for description or comments. `status` (default `active`): `inbox`/`todo`/`in_progress`/`in_review`/`done`/`cancelled`, a comma list, `active` (non-terminal), or `all` (the archive, very large — only if asked). `project_id`: `inbox` = no project, `all` = every project; omitted → the repo project if unambiguous, else a compact project-selection response.",
            schema_list(),
            Dom::Tasks, D, C, Ann::Read,
        ),
        tool(
            "daruma_search",
            "Search tasks and comments",
            "Search tasks, comments and plans. root_task_id limits hits to the task and its context. For inventory use daruma_list.",
            schema_search(),
            Dom::Tasks, D, X, Ann::Read,
        ),
        tool(
            "daruma_lesson_recall",
            "Recall lessons",
            "Recall lesson comments from Daruma. Searches comments whose body starts with `lesson:`; optional `query` narrows the lesson prefix. Implemented by the core comment store; available under `full`.",
            schema_lesson_recall(),
            Dom::Tasks, F, X, Ann::Read,
        ),
        tool(
            "daruma_set_status",
            "Set task status",
            "Set a task's status. Optional `comment` {body, kind} lands atomically with the transition — no separate daruma_comment.",
            with_id_alias(schema_set_status(), "id", "task_id"),
            Dom::Tasks, D, C, Ann::WriteIdem,
        ),
        tool(
            "daruma_set_priority",
            "Set task priority",
            "Set a task's priority (p0 / p1 / p2 / p3).",
            schema_set_priority(),
            Dom::Tasks, D, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_move_project",
            "Move task to another project",
            "Move a task to another project while preserving its id, comments, relations, and event history. Pass `project_id`, `project_scope`, or `scope_path`.",
            schema_move_project(),
            Dom::Tasks, F, C, Ann::WriteIdem,
        ),
        tool(
            "daruma_complete",
            "Complete task",
            "Complete a task. Optional note (reason / result_summary / acceptance_criteria_status / related_artifacts) replaces a separate daruma_comment; the actor is recorded automatically.",
            with_id_alias(schema_complete(), "id", "task_id"),
            Dom::Tasks, D, C, Ann::WriteIdem,
        ),
        tool(
            "daruma_reopen",
            "Reopen task",
            "Reopen a completed task (sets status back to `todo`).",
            schema_with_id("id"),
            Dom::Tasks, D, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_delete",
            "Delete task",
            "Delete a task permanently.",
            schema_with_id("id"),
            Dom::Tasks, F, C, Ann::Destructive,
        ),
        tool(
            "daruma_split",
            "Split task into subtasks",
            "Split a parent task into 2+ subtasks.",
            schema_split(),
            Dom::Tasks, F, E, Ann::Write,
        ),
        tool(
            "daruma_bulk_set_status",
            "Bulk set task status",
            "Atomically set the same status on up to 50 tasks. Duplicate ids are deduped; fail-fast if any id is missing.",
            schema_bulk_set_status(),
            Dom::Tasks, F, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_comment",
            "Comment on task",
            "Comment. intent/progress: todo→in_progress; outcome: →in_review. Use outcome for handoff/summary, progress for note/update. Intent UUID replays for 7 days.",
            with_id_alias(schema_comment(), "task_id", "id"),
            Dom::Tasks, D, E, Ann::Write,
        ),
        tool(
            "daruma_can_start",
            "Check task readiness",
            "Check task blockers and lifecycle rules. `ready` includes both; `rule_warnings` are advisory. `session_id` excludes sibling claims from selection.",
            schema_can_start(),
            Dom::Tasks, D, X, Ann::Read,
        ),
        // ── Projects / workspace ──────────────────────────────────────────
        tool(
            "daruma_project_list",
            "List projects",
            "List every project (id, title, description). Projects whose titles name the same thing (e.g. `Corporate game` and `corporate-game`) carry `possible_duplicates`: the other project ids. Tasks, plans and audit findings may be split between them — check every id before concluding history is missing.",
            empty_schema(),
            Dom::Projects, D, C, Ann::Read,
        ),
        tool(
            "daruma_project_create",
            "Create project",
            "Create a new project.",
            schema_project_create(),
            Dom::Projects, F, C, Ann::Write,
        ),
        tool(
            "daruma_project_use",
            "Bind workspace to project",
            "Bind a workspace/repo scope to a daruma project. In a folder with several repos pass `scope_path` so parent-folder calls stay explicit. `project_id: null` clears the scope.",
            schema_project_use(),
            Dom::Projects, D, C, Ann::WriteIdem,
        ),
        tool(
            "daruma_project_delete",
            "Delete project",
            "Delete a project. Two-step, destructive: (1) call with only `id` to receive a one-time `confirm_token` (TTL 5 min) plus a contents summary; (2) call again with the same `id`, the issued `confirm_token`, AND `confirm` set to the project's exact title. The server still refuses unless the project has 0 tasks and 0 plans.",
            schema_project_delete(),
            Dom::Projects, F, E, Ann::Destructive,
        ),
        tool(
            "daruma_workspace_info",
            "Show workspace info",
            "Show this MCP session's workspace key, inferred project, inference error, and known repo scopes.",
            empty_schema(),
            Dom::Admin, D, X, Ann::Read,
        ),
        tool(
            "daruma_workspace_resolve",
            "Resolve/bind workspace for a path",
            "Resolve a filesystem root to its logical workspace + default project via the server registry. Unknown roots are created-and-bound on first call (pass `create:false` to probe only); the resolved project is persisted as this scope's default. Use when starting in a repo daruma has never seen.",
            schema_workspace_resolve(),
            Dom::Projects, F, X, Ann::WriteIdem,
        ),
        tool(
            "daruma_workspace_list",
            "List logical workspaces",
            "List logical workspaces from the server registry: id, name, bound filesystem roots, and project count.",
            empty_schema(),
            Dom::Projects, F, X, Ann::Read,
        ),
        tool(
            "daruma_project_move_workspace",
            "Move project to workspace",
            "Move a project into another logical workspace (registry API), optionally binding a filesystem root to the project.",
            schema_project_move_workspace(),
            Dom::Projects, F, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_project_settings_get",
            "Get project settings",
            "Read per-project settings: the auto-append toggles for the Interview (AI log) and Human Log documents (both ON by default), the plan-source policy `intake_source` (null = warn), and the audit thresholds object `audit` (null = engine defaults).",
            schema_with_id("project_id"),
            Dom::Projects, F, E, Ann::Read,
        ),
        tool(
            "daruma_source_extend",
            "Extend plan source chain",
            "Extend a plan's source chain with a source found above it — only one that the issue/e-mail body or the user states, never invented. Pass exactly one of `plan_id` / `ref`. A plan without a source takes `source` as its nearest node (no auto-parent); otherwise `upstream` (nearest first) attaches to the top node of the plan's chain, or to `ref`, which must be that top (else 409 names it). Returns the chain.",
            schema_source_extend(),
            Dom::Plans, F, E, Ann::Write,
        ),
        tool(
            "daruma_project_settings_update",
            "Update project settings",
            "Partially update per-project settings: pass `interview` and/or `human_log` booleans to toggle auto-append into the corresponding log document; pass `intake_source` to replace the plan-source policy (null removes it); pass `audit` to replace the audit thresholds object whole (null removes it).",
            schema_project_settings_update(),
            Dom::Projects, F, E, Ann::WriteIdem,
        ),
        // ── Lifecycle rules (docs/LIFECYCLE_RULES_SPEC.md) ──────────────────
        tool(
            "daruma_rule_list",
            "List lifecycle rules",
            "List lifecycle rules at a scope. No scope params = tenant (workspace) rules; pass `project_id`, `plan_id`, or `task_id` for a narrower scope. Rules declare what evidence a lifecycle transition requires (read a doc, check impact, attach a completion note). At transition time the gate already reports the active requirement in `rule_warnings`/`rule_blocked`, so this admin tool is for managing rules, not for the hot path.",
            schema_rule_list(),
            Dom::Admin, F, E, Ann::Read,
        ),
        tool(
            "daruma_rule_get",
            "Get a lifecycle rule",
            "Fetch a single lifecycle rule by id.",
            schema_with_id("id"),
            Dom::Admin, F, E, Ann::Read,
        ),
        tool(
            "daruma_rule_create",
            "Create a lifecycle rule",
            "Create a lifecycle rule (admin). A rule is `event → condition → requirement → allowed|warning|blocked`; it has no actions. Pass the `rule` object (rule_key, title, scope, trigger, requirement, mode, message, override_allowed). `mode: required` blocks the transition until satisfied; `recommendation` warns; `off` is inert.",
            schema_rule_create(),
            Dom::Admin, F, E, Ann::Write,
        ),
        tool(
            "daruma_rule_update",
            "Update a lifecycle rule",
            "Patch a lifecycle rule (admin): any of mode, condition, requirement, message, override_allowed, enabled, title. `scope`, `trigger` and `rule_key` are immutable.",
            schema_rule_update(),
            Dom::Admin, F, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_rule_disable",
            "Disable a lifecycle rule",
            "Disable a lifecycle rule (admin). A disabled rule is not evaluated by the gate.",
            schema_with_id("id"),
            Dom::Admin, F, E, Ann::Destructive,
        ),
        // ── Evidence registry (OSS task 019eb65a-3185) ─────────────────────
        tool(
            "daruma_evidence_submit",
            "Record lifecycle evidence",
            "Submit lifecycle evidence to satisfy a `required` rule and unblock the transition. Scope ceilings per kind: acceptance_criteria_defined/completion_note/owner_assigned → task; impact_assessment/risk_check_completed → plan; decision_record/artifact_created → project; document_read_ack → tenant. Wider records satisfy nothing — use the described entity's scope. Evidence is immutable; `supersedes` replaces a prior record.",
            schema_evidence_submit(),
            // Default profile, not full: defining a rule is an admin act, but
            // attesting that a requirement is met is the executor's — and it is
            // the only way to clear a `required` rule. Admin-only made
            // agent-facing rules unclearable rather than deliberate.
            Dom::Coordination, D, E, Ann::Write,
        ),
        tool(
            "daruma_evidence_list",
            "List lifecycle evidence",
            "List evidence at a scope (tenant by default; `project_id`/`plan_id`/`task_id` narrow it). Superseded records are hidden unless `include_superseded`.",
            schema_evidence_list(),
            // Paired with submit: an executor that can attest must be able to
            // see what is already attested, or it re-submits blindly.
            Dom::Coordination, D, E, Ann::Read,
        ),
        // ── Audit primitives ───────────────────────────────────────────────
        tool(
            "daruma_audit_findings",
            "List audit findings",
            "List by project_id, newest first. Use id to read a finding and its dispute history.",
            schema_audit_findings(),
            // Default, not full: without it the only way to see findings is
            // REST, which agents don't know about. Read-only; ack below is a
            // ProjectWrite-gated, idempotent status flip.
            Dom::Coordination, D, E, Ann::Read,
        ),
        tool(
            "daruma_audit_finding_ack",
            "Acknowledge/mute/resolve a finding",
            "Set status. Critique requires plan_revision, reason and evidence_ids: acknowledged records a response; an independent actor decides muted or resolved.",
            schema_audit_finding_ack(),
            Dom::Coordination, D, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_audit_stuck_tasks",
            "Tasks stuck in a status",
            "Tasks stuck in a status longer than a threshold (heuristic, no LLM). `status` defaults to `in_progress`; `threshold_hours` defaults to 72. Complements daruma_doctor — this catches tasks wedged in *any* status, not just claim-less in_progress.",
            schema_audit_stuck_tasks(),
            Dom::Coordination, F, E, Ann::Read,
        ),
        tool(
            "daruma_audit_duplicate_tasks",
            "Duplicate-task candidates",
            "Lexical duplicate-task candidates within a project (heuristic, no LLM): title-similar task pairs to review. Not semantic duplicates — a cheap pre-filter for a human pass.",
            schema_audit_duplicate_tasks(),
            Dom::Coordination, F, E, Ann::Read,
        ),
        tool(
            "daruma_audit_unread_documents",
            "Documents not read recently",
            "Documents in a project not read in the last N `days` (default 30); documents never read always qualify. Built on passive read-tracking, distinct from the explicit evidence document_read_ack.",
            schema_audit_unread_documents(),
            Dom::Coordination, F, E, Ann::Read,
        ),
        // ── AI tools ──────────────────────────────────────────────────────
        tool(
            "daruma_ai_analyze_complexity",
            "AI: analyze plan complexity",
            "Score all plan tasks in one LLM call and upsert complexity hints (1–10, subtasks, expansion, reasoning). Does not decompose the plan.",
            schema_ai_analyze_complexity(),
            Dom::Ai, F, X, Ann::AiWrite,
        ),
        // ── Events / health ───────────────────────────────────────────────
        tool(
            "daruma_inbox_pull",
            "Pull agent inbox",
            "Poll a single agent's inbox; optionally long-poll up to 60 s.",
            schema_inbox_pull(),
            Dom::Coordination, F, E, Ann::Write,
        ),
        tool(
            "daruma_subscribe_project",
            "Snapshot project events",
            "One-shot snapshot of events for a project (the streaming form lives on /v1/ws).",
            schema_subscribe_project(),
            Dom::Events, F, E, Ann::Read,
        ),
        tool(
            "daruma_events_since",
            "Load events since seq",
            "Load events after `seq`, capped at `limit` (default 25, max 1000). Page by passing the last returned `seq`.",
            schema_events_since(),
            Dom::Events, F, E, Ann::Read,
        ),
        tool(
            "daruma_healthz",
            "Server health check",
            "Server health check — no auth required.",
            empty_schema(),
            Dom::Admin, D, X, Ann::Read,
        ),
        // ── Plans ─────────────────────────────────────────────────────────
        tool(
            "daruma_plan_create",
            "Create plan",
            "Create an empty plan (no tasks) for a project. New tasks: `daruma_plan_materialize`; existing tasks: `daruma_plan_add_task`.",
            schema_plan_create(),
            Dom::Plans, D, C, Ann::Write,
        ),
        tool(
            "daruma_plan_update",
            "Update plan",
            "Update a plan's title, description, goal, success criteria, or parent. Pass null for parent_plan_id to unparent (move to root); omit the field to leave the parent unchanged.",
            schema_plan_update(),
            Dom::Plans, F, C, Ann::WriteIdem,
        ),
        tool(
            "daruma_plan_get",
            "Get plan",
            "Summarize one plan. view=tasks includes every task (even done), status, priority and blockers. Use detail for plan fields.",
            with_id_alias(schema_plan_get(), "id", "plan_id"),
            Dom::Plans, D, C, Ann::Read,
        ),
        tool(
            "daruma_plan_list",
            "List plans",
            "List plans. `status` (default `draft,active`): `draft`/`active`/`completed`/`abandoned`, a comma list, or `all`. Completed plans are token-heavy — use `daruma_plan_get` for one plan. `project_id` defaults to the repo project; `all` spans projects.",
            schema_plan_list(),
            Dom::Plans, D, C, Ann::Read,
        ),
        tool(
            "daruma_plan_add_task",
            "Attach task to plan",
            "Recompose plans: attach an EXISTING (already materialized) task to another plan, optionally at a position with dependencies. Not intake — new tasks enter only via `daruma_plan_materialize`.",
            schema_plan_add_task(),
            Dom::Plans, D, C, Ann::Write,
        ),
        tool(
            "daruma_plan_remove_task",
            "Detach task from plan",
            "Detach a task from a plan. Aborts any in-progress step atomically.",
            schema_plan_task_ref(),
            Dom::Plans, F, C, Ann::Write,
        ),
        tool(
            "daruma_plan_reorder",
            "Reorder plan tasks",
            "Replace the full task order within a plan.",
            schema_plan_reorder(),
            Dom::Plans, F, C, Ann::WriteIdem,
        ),
        tool(
            "daruma_plan_archive",
            "Archive plan",
            "Archive a plan and atomically abort all active runs.",
            schema_with_id("id"),
            Dom::Plans, F, E, Ann::Destructive,
        ),
        tool(
            "daruma_plan_delete",
            "Delete plan",
            "Permanently delete an empty plan and atomically abort all active runs. Delete or detach every task first.",
            schema_with_id("plan_id"),
            Dom::Plans, F, E, Ann::Destructive,
        ),
        tool(
            "daruma_plan_set_status",
            "Set plan status",
            "Set plan status (draft, active, completed, abandoned).",
            schema_plan_set_status(),
            Dom::Plans, D, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_plan_next_task",
            "Peek next eligible plan task",
            "Return the first eligible task in a plan for a given run, respecting dependencies. May acquire a claim when `claim_ttl_secs` is set — prefer `daruma_plan_drain_next` for parallel agents.",
            with_id_alias(schema_plan_next_task(), "id", "plan_id"),
            Dom::Plans, F, E, Ann::Write,
        ),
        tool(
            "daruma_plan_progress",
            "Plan progress snapshot",
            "Executor snapshot for a plan: task counts by status plus the next ready task id (when the plan is Active). Alias of `plan_id`: `id`.",
            with_id_alias(schema_plan_progress(), "plan_id", "id"),
            Dom::Plans, D, E, Ann::Read,
        ),
        tool(
            "daruma_plan_drain_next",
            "Claim next plan task",
            "Claim the next eligible plan task. With expected_task_id, selection_changed means no claim. Omit run_id to open a run; keep the returned id for daruma_run_complete or daruma_run_abort. An empty or refused drain aborts its own run. Without an expectation, concurrent callers get distinct tasks or null when none is ready.",
            with_id_alias(schema_plan_drain_next(), "plan_id", "id"),
            Dom::Plans, D, E, Ann::Write,
        ),
        tool(
            "daruma_plan_graph",
            "Read plan DAG",
            "Read a plan's execution DAG: task nodes plus depends_on and blocks edges.",
            schema_with_plan_id(),
            Dom::Plans, F, X, Ann::Read,
        ),
        tool(
            "daruma_plan_fanout",
            "Plan execution waves",
            "Return parallel execution waves for a plan, respecting depends_on and active Blocks relations.",
            schema_with_plan_id(),
            Dom::Plans, F, X, Ann::Read,
        ),
        tool(
            "daruma_bulk_attach_to_plan",
            "Bulk attach tasks to plan",
            "Atomically attach up to 50 tasks to a single plan. Already-attached tasks are skipped (idempotent); fail-fast if any task or the plan is missing.",
            schema_bulk_attach_to_plan(),
            Dom::Plans, F, E, Ann::WriteIdem,
        ),
        // ── Artifact Registry (P4) ───────────────────────────────────────
        tool(
            "daruma_artifact_register",
            "Register artifact",
            "Register a named artifact URI in the registry (creates a Pending artifact node). \
             `uri` must use a supported scheme: `artifact://`, `file://`, `contract://`, or `env://`. \
             Optional `task_id` links the artifact to the task that produces it.",
            schema_artifact_register(),
            Dom::WorkspaceGraph, F, X, Ann::Write,
        ),
        tool(
            "daruma_artifact_update",
            "Update artifact",
            "Update an artifact's title and/or description.",
            schema_artifact_update(),
            Dom::WorkspaceGraph, F, X, Ann::Write,
        ),
        tool(
            "daruma_artifact_commit_write",
            "Commit artifact write",
            "Commit an artifact write using the authenticated agent's live fencing token. Stale or foreign tokens are rejected.",
            schema_artifact_commit_write(),
            Dom::WorkspaceGraph, F, X, Ann::Write,
        ),
        tool(
            "daruma_artifact_deprecate",
            "Deprecate artifact",
            "Soft-deprecate an artifact. Needs `reason` unless a `supersedes` relation names the replacement. Repeated deprecation is a successful no-op.",
            schema_artifact_deprecate(),
            Dom::WorkspaceGraph, F, X, Ann::WriteIdem,
        ),
        tool(
            "daruma_artifact_relation_add",
            "Add artifact relation",
            "Add a typed directional relation between two registered artifacts.",
            schema_artifact_relation(),
            Dom::WorkspaceGraph, F, X, Ann::Write,
        ),
        tool(
            "daruma_artifact_relation_remove",
            "Remove artifact relation",
            "Remove a typed directional relation between two registered artifacts.",
            schema_artifact_relation(),
            Dom::WorkspaceGraph, F, X, Ann::Write,
        ),
        tool(
            "daruma_artifact_list",
            "List artifacts",
            "List project or task artifacts with owner and version. Deprecated records require `include_superseded` or `status=deprecated`.",
            schema_artifact_list(),
            Dom::WorkspaceGraph, F, X, Ann::Read,
        ),
        tool(
            "daruma_artifact_impact",
            "Artifact impact analysis",
            "Downstream dependents of an artifact node via ArtDependsOn, ArtImplements, \
             ArtTests, ArtDocuments, ArtSupersedes, ArtConflictsWith, and Produces edges. \
             Answers \"what breaks if I change this artifact\".",
            schema_artifact_impact(),
            Dom::WorkspaceGraph, F, X, Ann::Read,
        ),
        // ── Role artifacts (ADR-0011 п.3) ─────────────────────────────────
        tool(
            "daruma_role_artifact_propose",
            "Propose role artifact",
            "Record a workflow role's structured result for a task (e.g. role=draft kind=patch) \
             as a registry artifact with status `proposed` and the next generation of \
             (task, role, kind). Parallel instances each get their own generation and stay \
             proposed side by side; pass `supersedes` to retire one earlier proposed artifact \
             of the same (task, role, kind). Use instead of a role prefix in a comment.",
            schema_role_artifact_propose(),
            Dom::WorkspaceGraph, F, X, Ann::Write,
        ),
        tool(
            "daruma_role_artifact_set_status",
            "Set role artifact status",
            "Move a role artifact out of `proposed`: `applied`, `rejected` or `superseded`. \
             Other transitions are rejected; repeating the current status is a no-op.",
            schema_role_artifact_set_status(),
            Dom::WorkspaceGraph, F, X, Ann::WriteIdem,
        ),
        tool(
            "daruma_role_artifact_list",
            "List role artifacts",
            "List a task's role artifacts by role, kind and status. Includes generation and payload.",
            schema_role_artifact_list(),
            Dom::WorkspaceGraph, F, X, Ann::Read,
        ),
        tool(
            "daruma_role_artifact_apply_patch",
            "Apply draft patch",
            "Builder-side revalidation of a proposed draft patch (role artifact kind=patch, \
             ADR-0011 п.6). Send the file's current `content`; the anchor (symbol + unchanged \
             lines around the change, never line numbers) must match exactly once. On a \
             match the result has outcome=applied and the patched `content` to write, and the \
             artifact becomes applied; otherwise outcome=regenerate with the reason, no \
             content, and the artifact becomes rejected — leave the file untouched and \
             request a new draft. No fuzzy application. `dry_run` checks without status change.",
            schema_role_artifact_apply_patch(),
            Dom::WorkspaceGraph, F, X, Ann::Write,
        ),
        // ── WorkspaceGraph ────────────────────────────────────────────────
        tool(
            "daruma_workspacegraph_status",
            "WorkspaceGraph index health",
            "WorkspaceGraph index health: schema version, node/edge counts, event lag, and last error.",
            empty_schema(),
            Dom::WorkspaceGraph, F, X, Ann::Read,
        ),
        tool(
            "daruma_workspacegraph_context",
            "Graph node neighborhood",
            "Immediate neighborhood of a graph node (incoming/outgoing edges plus ranked neighbors).",
            schema_workspacegraph_context(),
            Dom::WorkspaceGraph, F, X, Ann::Read,
        ),
        tool(
            "daruma_workspacegraph_related",
            "Graph related nodes",
            "Breadth-first related nodes around a graph node, capped by depth and limit.",
            schema_workspacegraph_related(),
            Dom::WorkspaceGraph, F, X, Ann::Read,
        ),
        tool(
            "daruma_workspacegraph_search",
            "Search WorkspaceGraph nodes",
            "Full-text search over Daruma WorkspaceGraph nodes, implemented by the core FTS projection. Find a node before exploring its graph neighborhood. Available under `full`. Not for listing open work (use `daruma_list status=active`).",
            schema_workspacegraph_search(),
            Dom::WorkspaceGraph, F, X, Ann::Read,
        ),
        tool(
            "daruma_workspacegraph_impact",
            "Graph impact analysis",
            "Downstream tasks and plans affected through Blocks, PlanContains, and ownership edges. Daruma core traverses the graph and applies project filtering. Available under `full`.",
            schema_workspacegraph_impact(),
            Dom::WorkspaceGraph, F, X, Ann::Read,
        ),
        // ── Runs ──────────────────────────────────────────────────────────
        tool(
            "daruma_run_start",
            "Start run",
            "Start a new agent run of a plan.",
            schema_run_start(),
            Dom::Runs, D, E, Ann::Write,
        ),
        tool(
            "daruma_run_start_step",
            "Start run step",
            "Mark the beginning of a task step within a run; a todo task moves to in_progress.",
            schema_run_step(),
            Dom::Runs, F, E, Ann::Write,
        ),
        tool(
            "daruma_run_finish_step",
            "Finish run step",
            "Mark the completion of a task step with an outcome. Repeating it with the outcome the latest closed attempt already holds is a no-op (data.already_finished=true).",
            schema_run_finish_step(),
            Dom::Runs, F, E, Ann::Write,
        ),
        tool(
            "daruma_run_complete",
            "Complete run",
            "Terminate a run successfully. 409 run_postcondition_unmet while a step is open or a step finished done has no task handoff (in_review/done/reject/advance_pipeline) since it started. The owner repeating it on an already completed run gets success with data.already_completed=true and no new event; others and failed/aborted runs get 409.",
            schema_with_id("run_id"),
            Dom::Runs, D, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_run_abort",
            "Abort run",
            "Abort a run with a reason (e.g. plan archived or explicit stop).",
            schema_run_abort(),
            Dom::Runs, D, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_run_note_append",
            "Append run note",
            "Append a journal note (body required, ≤ 4 KiB) to an active run; the actor comes from the session token.",
            schema_run_note_append(),
            Dom::Runs, D, E, Ann::Write,
        ),
        tool(
            "daruma_run_log",
            "Append run log entry",
            "Append a leveled progress log entry to an active run. Uses the run notes stream with body formatted as `[level] message`.",
            schema_run_log(),
            Dom::Runs, F, E, Ann::Write,
        ),
        tool(
            "daruma_run_notes_list",
            "List run notes",
            "List journal notes for a run in chronological order. Optional `limit` (default 50, max 500) and `after` (cursor = id of last note from previous page).",
            schema_run_notes_list(),
            Dom::Runs, F, E, Ann::Read,
        ),
        // ── Claims & leases (parallel-agent coordination) ─────────────────
        tool(
            "daruma_claim",
            "Claim task",
            "Claim a task for a TTL in seconds; agent_id defaults to daruma_workspace_info.mcp_agent_id. Moves todo to in_progress.",
            with_id_alias(schema_claim(), "task_id", "id"),
            Dom::Coordination, D, E, Ann::Write,
        ),
        tool(
            "daruma_release",
            "Release task claim",
            "Release a previously-acquired task claim.",
            with_id_alias(schema_release(), "task_id", "id"),
            Dom::Coordination, D, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_reserve_files",
            "Reserve file paths",
            "Reserve resources for a task so parallel agents don't collide. Pass repo-relative `paths` (globs) and/or `targets` URIs (file://, artifact://, contract://, env://) plus an optional `mode` (exclusive default; shared_read/review coexist; intent is advisory). Returns `reserved:true` with leases carrying `fencing_token`, or `reserved:false` with `conflict_path` + `holder` — then take a different task. Re-reserving extends the TTL; leases auto-release when the task closes or the TTL lapses.",
            schema_reserve_files(),
            Dom::Coordination, F, E, Ann::Write,
        ),
        tool(
            "daruma_release_files",
            "Release file leases",
            "Release all file/path leases held by an agent for a task. Usually automatic on task completion; call explicitly to free files early.",
            schema_release_files(),
            Dom::Coordination, F, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_active_work",
            "List active file leases",
            "List the active work backlog: live file/path leases (who is touching which files) for a project. Use before reserving to see contended areas. Pass `project_id` to scope; omit for all.",
            schema_active_work(),
            Dom::Coordination, F, E, Ann::Read,
        ),
        tool(
            "daruma_ready",
            "List project ready pool",
            "List the project-wide ready pool: tasks across ALL active plans whose dependencies are satisfied and that no other agent holds. The read-only view behind `daruma_ready_drain`.",
            schema_ready(),
            Dom::Coordination, F, E, Ann::Read,
        ),
        tool(
            "daruma_ready_drain",
            "Claim next ready task (project-wide)",
            "Atomically claim the next ready task across the project's active plans. Concurrent callers each get a distinct task; sets it in_progress. Returns null when nothing is ready — loop until null.",
            schema_ready_drain(),
            Dom::Coordination, F, E, Ann::Write,
        ),
        tool(
            "daruma_doctor",
            "Reconcile stuck parallel work",
            "Reconcile parallel-agent state for a project: reports tasks stuck `in_progress` with no live claim (an agent likely crashed and its claim TTL lapsed). These are reclaimable — reopen or re-drain them.",
            schema_doctor(),
            Dom::Coordination, F, E, Ann::Read,
        ),
        tool(
            "daruma_suggest_files",
            "Suggest paths to reserve",
            "Suggest path globs to reserve for a task by extracting path-like tokens from its title/description. Use to seed `daruma_reserve_files` at claim time. Heuristic only — review before reserving.",
            schema_suggest_files(),
            Dom::Coordination, F, X, Ann::Read,
        ),
        tool(
            "daruma_work_unit_create",
            "Create work unit",
            "Create a work unit under a task — the minimal dispatchable unit for multi-agent work on one task. Declare `artifact_refs` (file://, artifact://, contract://, env://) so the dispatcher can lease them on claim. Simple tasks don't need work units.",
            schema_work_unit_create(),
            Dom::Coordination, F, E, Ann::Write,
        ),
        tool(
            "daruma_work_unit_list",
            "List task work units",
            "List all work units under a task (full decomposition state, including done/cancelled).",
            schema_with_id("task_id"),
            Dom::Coordination, F, E, Ann::Read,
        ),
        tool(
            "daruma_work_unit_drain_next",
            "Claim next work unit",
            "Atomically claim the next dispatchable work unit under a task and acquire its declared exclusive resource leases. Concurrent callers each get a distinct unit. Returns a briefing {work_unit, leases (with fencing_token), acceptance}; null when nothing is dispatchable; lease_conflict (claim reverted) when the unit's resources are held elsewhere.",
            schema_work_unit_drain(),
            Dom::Coordination, F, E, Ann::Write,
        ),
        tool(
            "daruma_work_unit_complete",
            "Complete work unit",
            "Mark a work unit done with an outcome and the produced artifact URIs (mineable payload). Releases the holder claim.",
            schema_work_unit_complete(),
            Dom::Coordination, F, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_work_unit_release",
            "Release work unit claim",
            "Release a claimed work unit back to the dispatch pool (status returns to ready).",
            schema_with_id("id"),
            Dom::Coordination, F, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_handoff_request",
            "Request work-unit handoff",
            "Request a handoff between two work units (P5): name the artifacts and checklist the consuming unit needs. The consumer is NOT dispatchable until the handoff is accepted. Re-requesting the same (from, to) pair after a rejection reopens the contract.",
            schema_handoff_request(),
            Dom::Coordination, F, E, Ann::Write,
        ),
        tool(
            "daruma_handoff_respond",
            "Accept or reject handoff",
            "Respond to an open handoff contract: `decision: accept` (optional notes) unblocks the consuming unit; `decision: reject` (reason + required_changes) sends it back for a re-request.",
            schema_handoff_respond(),
            Dom::Coordination, F, E, Ann::Write,
        ),
        tool(
            "daruma_handoff_list",
            "List work-unit handoffs",
            "Every handoff contract touching a work unit (either side), newest first — why a unit is (not) dispatchable, without digging through comments.",
            schema_with_id("work_unit_id"),
            Dom::Coordination, F, E, Ann::Read,
        ),
        // ── Sessions ──────────────────────────────────────────────────────
        tool(
            "daruma_session_start",
            "Start agent session",
            "Start an agent session; pass its id as session_id when claiming. `metadata` traces work back to the IDE chat.",
            schema_session_start(),
            Dom::Sessions, F, X, Ann::Write,
        ),
        tool(
            "daruma_session_get",
            "Get agent session",
            "Fetch an agent session by id (includes metadata: client, model, chat_id, transcript_path).",
            schema_with_id("id"),
            Dom::Sessions, F, X, Ann::Read,
        ),
        tool(
            "daruma_session_list",
            "List agent sessions",
            "List agent sessions for an agent id (defaults to daruma_workspace_info.mcp_agent_id).",
            schema_session_list(),
            Dom::Sessions, F, X, Ann::Read,
        ),
        tool(
            "daruma_session_end",
            "End agent session",
            "End an agent session.",
            schema_with_id("id"),
            Dom::Sessions, F, X, Ann::WriteIdem,
        ),
        tool(
            "daruma_session_set_plan",
            "Set session plan steps",
            "Replace the session's plan-steps list (max 100 steps).",
            schema_session_set_plan(),
            Dom::Sessions, F, X, Ann::WriteIdem,
        ),
        tool(
            "daruma_session_artifact",
            "Attach session artifact",
            "Attach a file/url/diff artifact reference to an agent session.",
            schema_session_artifact(),
            Dom::Sessions, F, X, Ann::Write,
        ),
        tool(
            "daruma_session_artifacts_list",
            "List session artifacts",
            "List artifact references attached to an agent session.",
            schema_with_id("id"),
            Dom::Sessions, F, X, Ann::Read,
        ),
        // ── Signals ───────────────────────────────────────────────────────
        tool(
            "daruma_signal_send",
            "Send run signal",
            "Send a typed signal to a run (stop / elicit / auth_required).",
            schema_signal_send(),
            Dom::Signals, F, E, Ann::Write,
        ),
        tool(
            "daruma_signal_respond",
            "Respond to run signal",
            "Human responds to an elicitation request on a run.",
            schema_signal_respond(),
            Dom::Signals, F, E, Ann::Write,
        ),
        // ── Relations ─────────────────────────────────────────────────────
        tool(
            "daruma_link",
            "Link tasks",
            "Create a typed relation (blocks / relates_to / duplicates) between two tasks. Idempotent via `client_command_id`.",
            schema_link(),
            Dom::Relations, D, E, Ann::WriteIdem,
        ),
        tool(
            "daruma_unlink",
            "Delete task relation",
            "Delete a relation by its id.",
            schema_unlink(),
            Dom::Relations, F, E, Ann::Destructive,
        ),
        tool(
            "daruma_relations",
            "Read task relations",
            "Task relations in 5 groups (blocks, blocked_by, relates_to, duplicates, duplicated_by).",
            with_id_alias(schema_relations(), "task_id", "id"),
            Dom::Relations, D, E, Ann::Read,
        ),
        // ── Documents ─────────────────────────────────────────────────────
        tool(
            "daruma_doc_create",
            "Create document",
            "Create a markdown document for a project. `kind` is `interview` or `human_log`; multiple docs of the same kind are allowed.",
            schema_doc_create(),
            Dom::Documents, F, X, Ann::Write,
        ),
        tool(
            "daruma_doc_get",
            "Get document",
            "Fetch a document by id, including its full markdown body. Pass optional `max_tokens` for a bounded excerpt when the body may be large.",
            {
                let mut schema = schema_bounded_read("document_id", "Document identifier");
                schema["properties"]["root_task_id"] = json!({"type":"string"});
                schema["properties"]["expected_version"] = schema_expected_version();
                schema
            },
            Dom::Documents, F, X, Ann::Read,
        ),
        tool(
            "daruma_doc_append",
            "Append to document",
            "Append markdown to a document. A blank-line separator is inserted by the server when the existing body is non-empty.",
            schema_doc_append(),
            Dom::Documents, F, X, Ann::Write,
        ),
        tool(
            "daruma_doc_replace",
            "Replace document body",
            "Replace a document's entire markdown body.",
            schema_doc_replace(),
            Dom::Documents, F, X, Ann::WriteIdem,
        ),
        tool(
            "daruma_doc_rename",
            "Rename document",
            "Rename a document (title only; body is unchanged).",
            schema_doc_rename(),
            Dom::Documents, F, X, Ann::WriteIdem,
        ),
        tool(
            "daruma_doc_archive",
            "Archive document",
            "Soft-archive a document. It remains queryable via `daruma_doc_list` when `include_archived=true`.",
            schema_with_id("document_id"),
            Dom::Documents, F, X, Ann::Destructive,
        ),
        tool(
            "daruma_doc_set_status",
            "Set document status",
            "Change a document's lifecycle status (draft/active/outdated/archived). Setting `archived` behaves like archive; leaving `archived` un-archives.",
            schema_doc_set_status(),
            Dom::Documents, F, X, Ann::WriteIdem,
        ),
        tool(
            "daruma_doc_link_task",
            "Link document to task",
            "Bind a document to a task as its artifact (vision: documents are task artifacts, not free-floating notes). Pass `task_id: null` (or omit it) to unlink back to a project-level document.",
            schema_doc_link_task(),
            Dom::Documents, F, X, Ann::WriteIdem,
        ),
        tool(
            "daruma_doc_list",
            "List documents",
            "List documents for a project. Defaults to the resolved repo project. For ambiguous scope pass `project_id`, `project_scope` or `scope_path`. Archived docs are hidden by default.",
            schema_doc_list(),
            Dom::Documents, F, X, Ann::Read,
        ),
        // ── Version history ───────────────────────────────────────────────
        tool(
            "daruma_history_list",
            "List version history",
            "List immutable version records for one task or document, newest first.",
            schema_history_entity(),
            Dom::History, F, X, Ann::Read,
        ),
        tool(
            "daruma_history_get",
            "Get version record",
            "Fetch one immutable version record by version id.",
            schema_with_id("version_id"),
            Dom::History, F, X, Ann::Read,
        ),
        tool(
            "daruma_history_compare",
            "Compare versions",
            "Compare two version numbers for the same task or document.",
            schema_history_compare(),
            Dom::History, F, X, Ann::Read,
        ),
        tool(
            "daruma_history_latest",
            "List latest versions",
            "List latest task/document version records visible to this token.",
            schema_history_latest(),
            Dom::History, F, X, Ann::Read,
        ),
        tool(
            "daruma_history_summary",
            "Version summary timeline",
            "Return a compact agent-readable summary timeline for one task or document.",
            schema_history_entity(),
            Dom::History, F, X, Ann::Read,
        ),
        tool(
            "daruma_history_rollback",
            "Rollback to version",
            "Restore a task or document to a selected immutable version by creating a new rollback version.",
            schema_with_id("version_id"),
            Dom::History, F, X, Ann::Destructive,
        ),
        tool(
            "daruma_workspace_resume", "Resume project work",
            "Read active plans and tasks for one project, most recent plans first. Pages are independent snapshots.",
            workflow::resume_schema(), Dom::Projects, F, C, Ann::Read,
        ),
        tool(
            "daruma_task_finish", "Submit work for review",
            "Hand off the current claim generation with an outcome summary. Leaves run closure and independent review separate.",
            workflow::finish_schema(), Dom::Tasks, F, C, Ann::Write,
        ),
        tool(
            "daruma_plan_upsert", "Create or extend a plan",
            "Write keyed tasks and edges, then verify membership and edges. Replay identical input and UUID after an unknown outcome. Source URI follows project policy.",
            workflow::upsert_schema(), Dom::Plans, F, C, Ann::WriteIdem,
        ),
    ]
}

/// Catalogue filtered to `profile`. `Full` returns everything; `Default`
/// returns the compact workflow-first surface.
pub fn tool_definitions_for(profile: ToolProfile) -> Vec<ToolDefinition> {
    tool_definitions()
        .into_iter()
        .filter(|t| profile == ToolProfile::Full || t.profile == ToolProfile::Default)
        .collect()
}

/// True when `name` is a known catalogue tool that the given profile hides.
/// Unknown names return false so dispatch can produce its normal
/// unknown-tool error.
pub fn tool_hidden_in_profile(name: &str, profile: ToolProfile) -> bool {
    profile == ToolProfile::Default
        && tool_definitions()
            .iter()
            .any(|t| t.name == name && t.profile == ToolProfile::Full)
}

/// Profile-gated dispatch: hidden tools are not callable and return an
/// actionable error instead of silently working.
pub async fn call_tool_in_profile(
    client: &ApiClient,
    profile: ToolProfile,
    name: &str,
    arguments: Value,
) -> anyhow::Result<Value> {
    if tool_hidden_in_profile(name, profile) {
        anyhow::bail!(
            "tool `{name}` is not available in the `{}` MCP profile; \
             restart the MCP server with DARUMA_MCP_PROFILE=full \
             (or `daruma mcp --profile full`) to enable the full catalogue",
            profile.as_str()
        );
    }
    call_tool(client, name, arguments).await
}

/// Names of catalogue tools that mutate state (readOnlyHint == false),
/// computed once — building the full catalogue per call would allocate
/// ~30 KB of definitions for one boolean, on every tool call. Only mutation
/// responses carry the request echo worth projecting away; read tools are
/// out of scope here (separate task).
fn mutation_tool_names() -> &'static HashSet<&'static str> {
    static NAMES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    NAMES.get_or_init(|| {
        tool_definitions()
            .into_iter()
            .filter(|t| !t.annotations.read_only_hint)
            .map(|t| t.name)
            .collect()
    })
}

fn is_mutation_tool(name: &str) -> bool {
    mutation_tool_names().contains(name)
}

/// Object keys whose values are the *result* of a mutation, never echo.
/// Kept even when byte-identical to an input value — e.g. the `status` a
/// `daruma_set_status` caller just sent comes back as the confirmation, and
/// `daruma_claim` returns the very `task_id` it was given as part of the
/// granted claim. A result field's subtree is kept verbatim too: projection
/// does not descend into it.
fn is_result_key(key: &str) -> bool {
    key == "id"
        || key == "ids"
        || key == "task_ids_by_key"
        || key.ends_with("_id")
        || key.ends_with("_ids")
        || key.ends_with("_at")
        || matches!(
            key,
            "status"
                | "seq"
                | "event_seq"
                | "version"
                | "success"
                | "error"
                | "errors"
                | "code"
                | "message"
                | "truncation"
                | "critique"
        )
}

/// MCP-only response projection for mutating tools: drop every value that is
/// byte-identical to something the client itself sent in this call's
/// arguments (`body` of a comment, plan/task titles of a materialize,
/// completion-note fields, …), keeping everything the client cannot derive
/// on its own — ids, status, seq, version, timestamps, error fields
/// (see [`is_result_key`]). This is a projection, not a truncation: nothing
/// is shortened, only request echo is removed.
fn strip_request_echo(mut response: Value, args: &Map<String, Value>) -> Value {
    let mut sent: Vec<Value> = Vec::new();
    for (key, value) in args {
        if key != "verbose" {
            collect_arg_values(value, &mut sent);
        }
    }
    if sent.is_empty() {
        return response;
    }
    strip_echo_values(&mut response, &sent);
    response
}

/// Every nested value of `v`, itself included — the set of things the client
/// already knows because it just sent them.
fn collect_arg_values(v: &Value, out: &mut Vec<Value>) {
    out.push(v.clone());
    match v {
        Value::Object(map) => {
            for child in map.values() {
                collect_arg_values(child, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_arg_values(child, out);
            }
        }
        _ => {}
    }
}

fn strip_echo_values(value: &mut Value, sent: &[Value]) {
    match value {
        Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                // A result field is kept verbatim, subtree included: its
                // contents are the mutation's outcome, so nothing inside it
                // can be request echo.
                if is_result_key(&key) {
                    continue;
                }
                let child = map.get_mut(&key).expect("key collected from this map");
                if is_echo(child, sent) {
                    map.remove(&key);
                } else {
                    strip_echo_values(child, sent);
                }
            }
        }
        // Array elements keep their position — stripping happens at the
        // object-field level (an echoed array matches its argument as a
        // whole and is removed with its key).
        Value::Array(items) => {
            for item in items.iter_mut() {
                strip_echo_values(item, sent);
            }
        }
        _ => {}
    }
}

/// Minimum length of a string eligible for echo stripping. The echo worth
/// projecting away is bulk prose — comment bodies, descriptions, titles,
/// completion notes. Short enum-like strings (statuses, priorities, event
/// `from`/`to` values) are a handful of bytes: stripping them saves nothing
/// and can slice a server-produced record in half — a `task_status_changed`
/// payload whose `to` equals the `status` the caller just sent would keep
/// `from` but lose `to`, reporting a transition with an origin and no
/// destination. Anything shorter than a real sentence is kept.
const ECHO_MIN_STRIP_LEN: usize = 32;

/// A value is echo when it deep-equals something from the request arguments.
/// Strings qualify only above [`ECHO_MIN_STRIP_LEN`]; objects/arrays qualify
/// as a whole (an echoed object matches its argument wholesale). Numbers,
/// bools and null never qualify — too cheap to matter and too easy to
/// false-positive (e.g. `success: true`).
fn is_echo(value: &Value, sent: &[Value]) -> bool {
    match value {
        Value::String(s) => {
            s.len() >= ECHO_MIN_STRIP_LEN && sent.iter().any(|candidate| candidate == value)
        }
        Value::Object(_) | Value::Array(_) => sent.iter().any(|candidate| candidate == value),
        _ => false,
    }
}

/// Dispatch a single tool call by name. The MCP client passes `arguments`
/// as a JSON object; this function returns the JSON body the server
/// should embed in `content[0].text`.
///
/// Mutating tools (readOnlyHint == false) go through [`strip_request_echo`]
/// on the way out: the HTTP API echoes the request body back in mutation
/// responses, and forwarding that verbatim makes the agent pay tokens twice
/// for the same text. The HTTP surface is intentionally untouched — the web
/// cabinet and other non-agent clients need the full body. Escape hatch:
/// `verbose: true` in the tool arguments returns the raw, unprojected body
/// (deliberately not advertised in input schemas — `tools/list` size is a
/// separate budget; the field validates because schemas allow extra keys).
pub async fn call_tool(client: &ApiClient, name: &str, arguments: Value) -> anyhow::Result<Value> {
    match name {
        "daruma_workspace_resume" => return workflow::resume(client, arguments).await,
        "daruma_task_finish" => return workflow::finish(client, arguments).await,
        "daruma_plan_upsert" => return workflow::upsert(client, arguments).await,
        _ => {}
    }
    let args = arguments.as_object().cloned().unwrap_or_default();
    let verbose = args
        .get("verbose")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let result = dispatch_tool(client, name, arguments).await?;
    // Errors never reach the projection: they are `Err` long before this.
    if verbose || !is_mutation_tool(name) {
        return Ok(result);
    }
    let result = strip_request_echo(result, &args);
    Ok(attach_lifecycle_hint(client, name, &args, result).await)
}

/// A failed or unavailable advisory must not change a successful mutation receipt.
async fn attach_critique(
    client: &ApiClient,
    plan: &str,
    key: Option<uuid::Uuid>,
    result: &mut Value,
) {
    let Ok(plan) = plan.parse::<daruma_shared::PlanId>() else {
        return;
    };
    let path = format!("/v1/plans/{plan}/critique");
    let body = key.map_or_else(|| json!({}), |id| json!({"client_command_id":id}));
    let request = client.post_json(&path, body);
    if let Ok(Ok(report)) = tokio::time::timeout(std::time::Duration::from_secs(2), request).await {
        if report["findings"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
        {
            result["critique"] = report;
        }
    }
}

/// Declarative lifecycle hint on task mutations: `task` — the task's state
/// after the call (`{id, status, claim_expires_at?}`), `next_tool` — the
/// lifecycle step that follows (`{name, arguments}`, or `null` when the
/// lifecycle is over), and `task_ids` for a materialize. Data, not a command
/// (docs/mcp-tool-poisoning-policy.md §3.1): the client decides. Added after
/// the echo projection, so nothing here can be stripped as echo. Reading the
/// task back is best effort — a failed read drops `task`, never the mutation
/// result.
async fn attach_lifecycle_hint(
    client: &ApiClient,
    name: &str,
    args: &Map<String, Value>,
    mut result: Value,
) -> Value {
    if !result.is_object() || result.get("success").and_then(Value::as_bool) == Some(false) {
        return result;
    }
    let (task_id, next_tool) = match name {
        "daruma_plan_materialize" => {
            // A `claim` that granted a task continues like a drain; any other
            // outcome (or no `claim`) leaves draining as the next step.
            let claimed = result
                .pointer("/claim/task_id")
                .filter(|_| result["claim"]["outcome"] == "claimed")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(task_id) = claimed {
                (
                    task_id.clone(),
                    Some(json!({
                        "name": "daruma_comment",
                        "arguments": {"task_id": task_id, "kind": "outcome"},
                    })),
                )
            } else {
                let next_tool = result["plan_id"].as_str().map(|plan_id| {
                    json!({"name": "daruma_plan_drain_next", "arguments": {"plan_id": plan_id}})
                });
                result["next_tool"] = next_tool.unwrap_or(Value::Null);
                return result;
            }
        }
        "daruma_plan_drain_next" | "daruma_claim" => {
            let task_id = result_task_id(&result).or_else(|| {
                (name == "daruma_claim")
                    .then(|| resolve_task_id(args, "task_id").ok())
                    .flatten()
            });
            let Some(task_id) = task_id else {
                return result;
            };
            let next = json!({
                "name": "daruma_comment",
                "arguments": {"task_id": task_id, "kind": "outcome"},
            });
            (task_id, Some(next))
        }
        "daruma_comment" => {
            let outcome = args
                .get("kind")
                .and_then(Value::as_str)
                .and_then(|kind| normalise_comment_kind(kind).ok())
                == Some("outcome");
            let Ok(task_id) = resolve_task_id(args, "task_id") else {
                return result;
            };
            if !outcome {
                return result;
            }
            (task_id, None)
        }
        "daruma_complete" => {
            let Ok(task_id) = resolve_task_id(args, "id") else {
                return result;
            };
            (task_id, None)
        }
        _ => return result,
    };
    let task = match client.get_json(&format!("/v1/tasks/{task_id}")).await {
        Ok(task) => task_state(&task_id, &task),
        Err(_) => None,
    };
    let next_tool = match name {
        // The outcome is recorded; completion is the next step while the task
        // is still open. An unread task state proposes nothing.
        "daruma_comment" => task
            .as_ref()
            .and_then(|task| task["status"].as_str())
            .filter(|status| !matches!(*status, "done" | "cancelled"))
            .map(|_| json!({"name": "daruma_complete", "arguments": {"id": task_id}})),
        _ => next_tool,
    };
    if let Some(task) = task {
        if result.get("task").is_none() {
            result["task"] = task;
        }
    }
    result["next_tool"] = next_tool.unwrap_or(Value::Null);
    result
}

/// `{id, status, claim_expires_at?}` of a `GET /v1/tasks/{id}` body;
/// `claim_expires_at` only for the caller's own live claim.
fn task_state(task_id: &str, task: &Value) -> Option<Value> {
    let status = task.get("status").and_then(Value::as_str)?;
    let mut state = json!({"id": task_id, "status": status});
    let claim = task
        .get("current_claim")
        .filter(|claim| claim["is_mine"] == true);
    if let Some(expires_at) = claim.and_then(|claim| claim.get("expires_at")) {
        state["claim_expires_at"] = expires_at.clone();
    }
    Some(state)
}

/// Task id a drain/claim response was issued for: top-level `task_id`, the
/// `MutationResponse.data` envelope, or an embedded `task` object.
fn result_task_id(result: &Value) -> Option<String> {
    ["/task_id", "/data/task_id", "/task/id", "/data/task/id"]
        .iter()
        .find_map(|pointer| result.pointer(pointer).and_then(Value::as_str))
        .map(str::to_string)
}

fn materialize_claim_body(claim: &Value) -> anyhow::Result<Value> {
    anyhow::ensure!(claim.is_object(), "`claim` must be an object");
    let mut body = json!({});
    if !claim["ttl_secs"].is_null() {
        body["claim_ttl_secs"] = json!(serde_json::from_value::<u32>(claim["ttl_secs"].clone())
            .map_err(|_| anyhow::anyhow!("`claim.ttl_secs` must be an unsigned 32-bit integer"))?);
    }
    if !claim["run_id"].is_null() {
        body["run_id"] = json!(claim["run_id"]
            .as_str()
            .and_then(|s| s.parse::<daruma_shared::RunId>().ok())
            .ok_or_else(|| anyhow::anyhow!("`claim.run_id` must be a run ID"))?);
    }
    if !claim["session_id"].is_null() {
        body["session_id"] = json!(claim["session_id"]
            .as_str()
            .and_then(|s| s.trim().parse::<daruma_shared::AgentSessionId>().ok())
            .ok_or_else(|| anyhow::anyhow!("`claim.session_id` must be a session ID"))?);
    }
    Ok(body)
}

/// `daruma_plan_materialize` with `claim`: the plan is created first, then the
/// same call drains the plan's next ready task (`POST /v1/plans/{id}/drain-next`)
/// under the caller's TTL/run. Two steps, not one transaction: a failed or
/// empty drain leaves the plan in place and is reported as an explicit
/// partial outcome in `claim` — `{outcome: "not_claimed", reason, plan_id}` —
/// so the caller retries `daruma_plan_drain_next` instead of re-materializing.
/// A claimed task comes back as `{outcome: "claimed", task_id, run_id,
/// claim_id, agent_id, in_batch}`; `in_batch` is false when an appended plan
/// handed out an older task first.
async fn claim_after_materialize(
    client: &ApiClient,
    plan_id: &str,
    task_ids: &[String],
    body: Value,
    mut result: Value,
) -> Value {
    if result.get("success").and_then(Value::as_bool) == Some(false) {
        return result;
    }
    let not_claimed =
        |reason: String| json!({"outcome": "not_claimed", "reason": reason, "plan_id": plan_id});
    result["claim"] = match client
        .post_json(&format!("/v1/plans/{plan_id}/drain-next"), body)
        .await
    {
        Ok(drained) if drained.is_null() => not_claimed("no_ready_task".to_string()),
        Ok(drained) => match result_task_id(&drained) {
            Some(task_id) => {
                let mut granted = json!({
                    "outcome": "claimed",
                    "task_id": task_id,
                    "in_batch": task_ids.contains(&task_id),
                });
                if let Some(run_id) = drained.get("run_id") {
                    granted["run_id"] = run_id.clone();
                }
                for key in ["claim_id", "agent_id"] {
                    if let Some(v) = drained.pointer(&format!("/claim/{key}")) {
                        granted[key] = v.clone();
                    }
                }
                granted
            }
            None => not_claimed(format!("unexpected drain response: {drained}")),
        },
        Err(err) => not_claimed(err.to_string()),
    };
    result
}

/// Plan id and the plan's task ids, in creation order, from the event
/// envelopes of a materialize (`plan_task_added`, or `task_created` /
/// `plan_created` when no membership event is present). Falls back to the
/// `plan.id` the caller appended to.
fn materialized_ids(result: &Value, args: &Map<String, Value>) -> (Option<String>, Vec<String>) {
    let events = result
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut plan_id = None;
    let mut task_ids = Vec::new();
    for event in &events {
        let payload = &event["payload"];
        match payload["type"].as_str() {
            Some("plan_task_added") => {
                plan_id = plan_id.or_else(|| payload["plan_id"].as_str().map(str::to_string));
                if let Some(id) = payload["task_id"].as_str() {
                    task_ids.push(id.to_string());
                }
            }
            // Redelivered external_key already in this plan: the batch
            // records its comment without emitting another membership event.
            Some("task_commented") => {
                if let Some(id) = payload["task_id"].as_str() {
                    task_ids.push(id.to_owned());
                }
            }
            Some("plan_created") => {
                plan_id = plan_id.or_else(|| payload["plan"]["id"].as_str().map(str::to_string));
            }
            Some("task_created") => {
                if let Some(id) = payload["task"]["id"].as_str() {
                    task_ids.push(id.to_string());
                }
                plan_id =
                    plan_id.or_else(|| payload["task"]["plan_id"].as_str().map(str::to_string));
            }
            _ => {}
        }
    }
    let plan_id = plan_id.or_else(|| {
        args.get("plan")
            .and_then(|plan| plan.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let mut seen = HashSet::new();
    task_ids.retain(|id| seen.insert(id.clone()));
    (plan_id, task_ids)
}

/// Check the current graph, including on receipt replay, before any optional claim.
async fn verify_materialized_graph<'a>(
    client: &ApiClient,
    plan_id: &str,
    project_id: &str,
    tasks: &'a [Value],
    ids: &'a [String],
) -> anyhow::Result<HashMap<&'a str, &'a str>> {
    anyhow::ensure!(tasks.len() == ids.len(), "unique task count mismatch");
    let by_key: HashMap<_, _> = tasks
        .iter()
        .zip(ids)
        .filter_map(|(task, id)| Some((task["key"].as_str()?, id.as_str())))
        .collect();
    anyhow::ensure!(
        by_key.is_empty() || by_key.len() == tasks.len(),
        "duplicate task key"
    );
    let graph = client
        .get_json(&format!("/v1/plans/{plan_id}/graph"))
        .await?;
    let nodes = graph["nodes"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing graph nodes"))?;
    let edges = graph["edges"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing graph edges"))?;
    let project = project_id.strip_prefix("prj_").unwrap_or(project_id);
    let members: HashSet<_> = nodes.iter()
        .filter(|node| node["project_id"] == project)
        .filter_map(|node| node["task_id"].as_str())
        .collect();
    for (task, id) in tasks.iter().zip(ids) {
        anyhow::ensure!(
            members.contains(id.as_str()),
            "missing membership in requested project for {id}"
        );
        for kind in ["depends_on", "blocks"] {
            for key in task[kind].as_array().into_iter().flatten() {
                let other = key
                    .as_str()
                    .and_then(|k| by_key.get(k))
                    .ok_or_else(|| anyhow::anyhow!("unknown edge endpoint"))?;
                let (from, to) = if kind == "blocks" {
                    (id.as_str(), *other)
                } else {
                    (*other, id.as_str())
                };
                anyhow::ensure!(
                    edges
                        .iter()
                        .any(|e| e["kind"] == kind && e["from"] == from && e["to"] == to),
                    "missing {kind} edge {from} -> {to}"
                );
            }
        }
    }
    Ok(by_key)
}

/// ADR-0009 plan source arguments shared by plan_materialize and
/// plan_create: `source` (the nearest node `{ref?, label?, occurred_at?,
/// note?, upstream?}`, validated by the server) and `git_context` pass
/// through; wrong shapes fail before any request. The trigger text goes in
/// `source_brief`.
fn apply_plan_source(args: &Map<String, Value>, plan: &mut Value) -> anyhow::Result<()> {
    if let Some(source) = args.get("source").filter(|v| !v.is_null()) {
        if !source.is_object() {
            return Err(anyhow::anyhow!("`source` must be an object"));
        }
        plan["source"] = source.clone();
    }
    if let Some(git_context) = args.get("git_context").filter(|v| !v.is_null()) {
        if !git_context.is_object() {
            return Err(anyhow::anyhow!("`git_context` must be an object"));
        }
        plan["git_context"] = git_context.clone();
    }
    Ok(())
}

// Keep examples independent of caller data. IDs are placeholders, never guessed.
const MATERIALIZE_RETRY: &str = r#"Use the real request and replace the IDs. Create (source follows project policy):
{"plan":{"project_id":"<project_id>","title":"Review documentation","source":{"label":"Documentation review request"}},"tasks":[{"title":"Review the guide"}]}
Append to the same plan:
{"plan":{"id":"<plan_id>"},"tasks":[{"title":"Check the examples"}]}"#;

// Only command submission and its subsequent readback can leave a write unconfirmed.
#[derive(Debug)]
struct MaterializeWriteError(anyhow::Error);

impl std::fmt::Display for MaterializeWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for MaterializeWriteError {}

/// Raw dispatch by tool name, without the mutation-response projection.
async fn dispatch_tool(client: &ApiClient, name: &str, arguments: Value) -> anyhow::Result<Value> {
    let args = arguments.as_object().cloned().unwrap_or_default();

    match name {
        // Bridge errors (ADR-0007 Q4): the removed create/capture paths do not
        // vanish silently — they name the replacement.
        "daruma_create" | "daruma_capture" | "daruma_capture_batch" => Err(anyhow::anyhow!(
            "plan_only_intake: `{name}` is removed — tasks are materialized by a plan. \
                 Use `daruma_plan_materialize` with the plan and its tasks (ADR-0007)."
        )),
        "daruma_plan_materialize" => {
            let key = args
                .get("client_command_id")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value::<uuid::Uuid>(v.clone()))
                .transpose()?;
            let claim = args
                .get("claim")
                .filter(|v| !v.is_null())
                .map(materialize_claim_body)
                .transpose()
                .map_err(|err| anyhow::anyhow!("{err}. {MATERIALIZE_RETRY}"))?;
            if key.is_some() && claim.is_some() {
                anyhow::bail!("client_command_id cannot be combined with claim");
            }
            let plan_args = args
                .get("plan")
                .and_then(Value::as_object)
                .ok_or_else(|| anyhow::anyhow!("`plan` must be an object. {MATERIALIZE_RETRY}"))?;
            if let Some(id) = plan_args.get("id").filter(|v| !v.is_null()) {
                anyhow::ensure!(
                    id.as_str().is_some_and(|s| !s.trim().is_empty()),
                    "`plan.id` must be a non-empty string. {MATERIALIZE_RETRY}"
                );
            }
            if let Some(pid) = plan_args.get("project_id").filter(|v| !v.is_null()) {
                anyhow::ensure!(
                    pid.as_str().is_some_and(|s| !s.trim().is_empty()),
                    "plan.project_id must be a non-empty string. {MATERIALIZE_RETRY}"
                );
            }
            let requested_project = plan_args
                .get("project_id")
                .and_then(Value::as_str)
                .map(str::trim);
            let tasks = args
                .get("tasks")
                .and_then(|v| v.as_array())
                .filter(|a| !a.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("`tasks` must be a non-empty array. {MATERIALIZE_RETRY}")
                })?;
            for (index, task) in tasks.iter().enumerate() {
                anyhow::ensure!(
                    task.get("title").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()),
                    "`tasks[{index}]` must be an object with a non-empty string title. {MATERIALIZE_RETRY}"
                );
            }
            let graph = tasks.iter().any(|t| {
                t.get("key").is_some_and(|v| !v.is_null())
                    || ["depends_on", "blocks"].iter().any(|k| {
                        t.get(*k)
                            .is_some_and(|v| v.as_array().map_or(!v.is_null(), |a| !a.is_empty()))
                    })
            });
            if graph {
                anyhow::ensure!(
                    tasks
                        .iter()
                        .all(|t| t["key"].as_str().is_some_and(|key| !key.trim().is_empty())),
                    "every graph task needs a non-empty key"
                );
            }
            let title = plan_args
                .get("title")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            // `plan.id` appends the tasks to that existing plan: the server
            // takes its project and ignores the other plan fields, so `title`
            // is optional and the project comes from the plan itself.
            let existing_plan = match plan_args.get("id").and_then(|v| v.as_str()) {
                Some(id) => Some((
                    id.to_string(),
                    client.get_json(&format!("/v1/plans/{id}")).await?,
                )),
                None => None,
            };
            let (title, project_id) = match &existing_plan {
                Some((id, resp)) => {
                    let project_id = resp
                        .pointer("/plan/project_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow::anyhow!("plan {id}: response has no project_id"))?;
                    if let Some(requested) = requested_project {
                        anyhow::ensure!(
                            requested.strip_prefix("prj_").unwrap_or(requested)
                                == project_id.strip_prefix("prj_").unwrap_or(project_id),
                            "plan.project_id does not match plan.id"
                        );
                    }
                    let stored_title = resp
                        .pointer("/plan/title")
                        .and_then(Value::as_str)
                        .filter(|_| key.is_none());
                    (
                        title.or(stored_title).unwrap_or_default().to_string(),
                        project_id.to_string(),
                    )
                }
                None => {
                    let title = title
                        .ok_or_else(|| anyhow::anyhow!("`plan.title` is required to create (non-empty string), or provide `plan.id` to append. {MATERIALIZE_RETRY}"))?
                        .to_string();
                    // NewPlan.project_id is mandatory: take it from the plan
                    // object or resolve the repo-scoped default project (same
                    // idiom as list/get).
                    let project_id = match requested_project {
                        Some(pid) => pid.to_string(),
                        None => match resolve_project_filter(client, &args, false, false, true)
                            .await?
                        {
                            ProjectFilter::Project(pid) => pid,
                            ProjectFilter::None | ProjectFilter::All => {
                                return Err(anyhow::anyhow!(
                                "`plan.project_id` is required (no unambiguous repo project resolved)"
                            ))
                            }
                        },
                    };
                    (title, project_id)
                }
            };
            let mut plan = json!({
                "title": title,
                "project_id": project_id,
                "owner": {"kind": "user"},
            });
            for key in ["description", "goal", "parent_plan_id", "source_brief"] {
                if let Some(v) = plan_args.get(key).and_then(|v| v.as_str()) {
                    plan[key] = json!(v);
                }
            }
            if let Some(criteria) = plan_args.get("success_criteria") {
                plan["success_criteria"] = criteria.clone();
            }
            if plan_args.get("separate").and_then(Value::as_bool) == Some(true) {
                plan["separate"] = json!(true);
            }
            apply_plan_source(plan_args, &mut plan)
                .map_err(|err| anyhow::anyhow!("{err}. {MATERIALIZE_RETRY}"))?;
            let mut command = json!({
                "type": "materialize_plan",
                "plan": plan,
                "tasks": tasks,
            });
            if let Some((id, _)) = existing_plan {
                command["plan_id"] = json!(id);
            }
            let mut result = client
                .post_command_with_id(command, key)
                .await
                .map_err(MaterializeWriteError)?;
            let (plan_id, task_ids) = materialized_ids(&result, &args);
            let plan_id = plan_id.ok_or_else(|| {
                MaterializeWriteError(anyhow::anyhow!(
                    "materialize readback unconfirmed: missing plan ID"
                ))
            })?;
            if let Some(expected) = plan_args.get("id").and_then(Value::as_str) {
                if expected.strip_prefix("pln_").unwrap_or(expected)
                    != plan_id.strip_prefix("pln_").unwrap_or(&plan_id)
                {
                    return Err(MaterializeWriteError(anyhow::anyhow!(
                        "materialize readback unconfirmed: unexpected plan ID"
                    ))
                    .into());
                }
            }
            let ids = verify_materialized_graph(client, &plan_id, &project_id, tasks, &task_ids).await
                .map_err(|error| MaterializeWriteError(anyhow::anyhow!("materialize readback unconfirmed after command response for plan {plan_id}: {error}; inspect the plan or replay the original client_command_id")))?;
            if graph {
                result["task_ids_by_key"] = json!(ids);
            }
            result["plan_id"] = json!(plan_id);
            result["task_ids"] = json!(task_ids);
            attach_critique(client, &plan_id, key, &mut result).await;
            match claim {
                Some(claim) => Ok(claim_after_materialize(client, &plan_id, &task_ids, claim, result).await),
                None => Ok(result),
            }
        }
        "daruma_get" => {
            let id = resolve_task_id(&args, "id")?;
            let root = if args.get("root_task_id").is_some_and(|v| !v.is_null()) {
                format!("?root_task_id={}",urlencode(&resolve_exact_id(&args, IdKind::Task,"root_task_id")?))
            } else { String::new() };
            let resp = client.get_json(&format!("/v1/tasks/{id}{root}")).await?;
            if args.get("comments").and_then(Value::as_bool) == Some(true) {
                // Comments are attached after bounding so `max_tokens` only
                // trims the description; dedup is skipped because the task
                // version stamp does not cover comments.
                let mut out = maybe_bounded(resp, &args, &id, "task description");
                let comments = client.get_json(&format!("/v1/tasks/{id}/comments{root}")).await?;
                out["comments"] = comments;
                return Ok(out);
            }
            if !root.is_empty() { return Ok(maybe_bounded(resp,&args,&id,"task description")); }
            let updated_at = resp
                .get("updated_at")
                .and_then(Value::as_str)
                .map(str::to_string);
            Ok(maybe_dedup(
                client,
                resp,
                &args,
                &id,
                "task description",
                updated_at.as_deref(),
            ))
        }
        "daruma_update" => {
            let id = resolve_task_id(&args, "id")?;
            let mut patch = Map::new();
            if let Some(title) = args.get("title") {
                let title = title
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("`title` must be a string"))?;
                patch.insert("title".to_string(), Value::String(title.to_string()));
            }
            if let Some(description) = args.get("description") {
                let description = description
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("`description` must be a string"))?;
                patch.insert(
                    "description".to_string(),
                    Value::String(description.to_string()),
                );
            }
            if let Some(due_at) = args.get("due_at") {
                if due_at.is_null() {
                    patch.insert("due_at".to_string(), Value::Null);
                } else {
                    let due_at = due_at
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("`due_at` must be a string or null"))?;
                    patch.insert("due_at".to_string(), Value::String(due_at.to_string()));
                }
            }
            if let Some(git_context) = args.get("git_context") {
                if !(git_context.is_null() || git_context.is_object()) {
                    anyhow::bail!("`git_context` must be an object or null");
                }
                patch.insert("git_context".to_string(), git_context.clone());
            }
            if patch.is_empty() {
                anyhow::bail!(
                    "at least one of `title`, `description`, `due_at`, or `git_context` is required"
                );
            }
            client
                .post_command(json!({"type":"update_task","id": id, "patch": patch}))
                .await
        }
        "daruma_query" => {
            use daruma_api_dto::query::{ProjectRow, QueryRequest, QueryResponse, Resource, TaskRow};
            let request: QueryRequest = serde_json::from_value(arguments.clone())?;
            let response = client.post_json("/v1/query", arguments).await?;
            let hash = match request.resource {
                Resource::Tasks => serde_json::from_value::<QueryResponse<TaskRow>>(response.clone())?.query_hash,
                Resource::Projects => serde_json::from_value::<QueryResponse<ProjectRow>>(response.clone())?.query_hash,
            };
            anyhow::ensure!(hash == request.query_hash(), "query response hash mismatch");
            Ok(response)
        }
        "daruma_list" => {
            let status = string_or_default(&args, "status", "active");
            let view = view_arg(&args, "summary", &["summary", "detail"])?;
            let cursor = args.get("cursor").and_then(|v| v.as_str());
            let limit = mcp_collection_limit(&args);
            let mut params: Vec<(&str, String)> = vec![("status", urlencode(status.trim()))];
            match resolve_project_filter(client, &args, true, false, true).await? {
                ProjectFilter::All => {}
                ProjectFilter::None => {
                    return project_selection_response(client, "daruma_list", status.trim()).await;
                }
                ProjectFilter::Project(pid) => params.push(("project_id", urlencode(&pid))),
            }
            let qs = params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            let resp = mcp_page_by_id(
                client.get_json(&format!("/v1/tasks?{qs}")).await?,
                cursor,
                limit,
            );
            Ok(if view == "detail" {
                resp
            } else {
                summarize_rows_protected(
                    resp,
                    &[
                        "id",
                        "title",
                        "status",
                        "priority",
                        "project_id",
                        "updated_at",
                    ],
                )
            })
        }
        "daruma_search" => {
            let query = required_string(&args, "query")?;
            let scope = args.get("scope").and_then(|v| v.as_str());
            let view = view_arg(&args, "summary", &["summary", "detail"])?;
            let cursor = args.get("cursor").and_then(|v| v.as_str());
            let limit = mcp_collection_limit(&args);
            let mut params: Vec<(&str, String)> = vec![("query", urlencode(&query))];
            if args.get("root_task_id").is_some_and(|v| !v.is_null()) {
                params.push(("root_task_id", urlencode(&resolve_exact_id(&args, IdKind::Task, "root_task_id")?)));
            }
            if let Some(s) = scope {
                let s = s.trim();
                if !s.is_empty() {
                    params.push(("scope", urlencode(s)));
                }
            }
            match resolve_project_filter(client, &args, true, false, false).await? {
                ProjectFilter::All => params.push(("project_id", "all".to_string())),
                ProjectFilter::Project(pid) => params.push(("project_id", urlencode(&pid))),
                ProjectFilter::None => {}
            }
            let qs = params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            let resp = mcp_page_by_offset(
                client.get_json(&format!("/v1/search?{qs}")).await?,
                cursor,
                limit,
            );
            Ok(if view == "detail" {
                resp
            } else {
                summarize_rows_protected(
                    resp,
                    &[
                        "kind",
                        "id",
                        "title",
                        "snippet",
                        "task_id",
                        "plan_id",
                        "project_id",
                    ],
                )
            })
        }
        "daruma_lesson_recall" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let limit = args.get("limit").and_then(|v| v.as_u64());
            let lesson_query = if query.trim().is_empty() {
                "lesson:".to_string()
            } else {
                format!("lesson: {}", query.trim())
            };
            let mut params: Vec<(&str, String)> = vec![
                ("query", urlencode(&lesson_query)),
                ("scope", "comments".to_string()),
            ];
            match resolve_project_filter(client, &args, true, false, false).await? {
                ProjectFilter::All => params.push(("project_id", "all".to_string())),
                ProjectFilter::Project(pid) => params.push(("project_id", urlencode(&pid))),
                ProjectFilter::None => {}
            }
            if let Some(limit) = limit {
                params.push(("limit", limit.to_string()));
            }
            let qs = params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            client.get_json(&format!("/v1/search?{qs}")).await
        }
        "daruma_project_list" => {
            let mut projects = client.get_json("/v1/projects").await?;
            mark_possible_duplicates(&mut projects);
            Ok(projects)
        }
        "daruma_project_create" => {
            let title = required_string(&args, "title")?;
            let description = args
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let resp = client
                .post_command(
                    json!({"type":"create_project","title": title, "description": description}),
                )
                .await?;
            // Server returns MutationResponse; surface the new project_id
            // up-front for convenience.
            let project_id = resp["data"].as_array().and_then(|arr| {
                arr.iter().find_map(|env| {
                    env.pointer("/payload/project/id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
            });
            Ok(json!({ "project_id": project_id, "events": resp }))
        }
        "daruma_project_delete" => {
            let id = required_string(&args, "id")?;
            let confirm_token = args.get("confirm_token").and_then(|v| v.as_str());
            let confirm = args.get("confirm").and_then(|v| v.as_str());

            // Look up the project so we can match `confirm` against its title
            // and surface a summary regardless of which call this is.
            let projects = client.get_json("/v1/projects").await?;
            let project = projects
                .as_array()
                .and_then(|arr| {
                    arr.iter()
                        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                })
                .ok_or_else(|| anyhow::anyhow!("project_not_found: {id}"))?
                .clone();
            let title = project
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            // Counts for the summary; we hit the server fresh so the agent
            // sees the same state the route handler will gate on.
            let tasks = client
                .get_json(&format!(
                    "/v1/tasks?project_id={}&status=all",
                    urlencode(&id)
                ))
                .await?;
            let tasks_count = tasks.as_array().map(|a| a.len()).unwrap_or(0);
            let plans = client
                .get_json(&format!(
                    "/v1/plans?project_id={}&status=all",
                    urlencode(&id)
                ))
                .await?;
            let plans_count = plans.as_array().map(|a| a.len()).unwrap_or(0);

            // ── Step 1: no token yet → issue one and return preview. ─────
            if confirm_token.is_none() && confirm.is_none() {
                let token = issue_confirm_token(&id);
                return Ok(json!({
                    "status": "confirmation_required",
                    "project_id": id,
                    "project_title": title,
                    "tasks_count": tasks_count,
                    "plans_count": plans_count,
                    "empty": tasks_count == 0 && plans_count == 0,
                    "confirm_token": token,
                    "ttl_seconds": CONFIRM_TTL.as_secs(),
                    "instructions": "To delete, call again with the same `id`, this `confirm_token`, and `confirm` set to the project's exact title.",
                }));
            }

            // ── Step 2: both fields must be present, no partial calls. ───
            let token = confirm_token
                .ok_or_else(|| anyhow::anyhow!("`confirm_token` is required on the second call"))?;
            let confirm = confirm.ok_or_else(|| {
                anyhow::anyhow!("`confirm` is required and must equal the project title")
            })?;
            if confirm != title {
                anyhow::bail!(
                    "confirm_mismatch: expected exact title `{}`, got `{}`",
                    title,
                    confirm
                );
            }
            consume_confirm_token(token, &id).map_err(|reason| anyhow::anyhow!(reason))?;

            // Final guard before the wire call.  The server enforces this
            // again — we surface it early for a more useful error message.
            if tasks_count > 0 || plans_count > 0 {
                anyhow::bail!("project_not_empty: tasks={tasks_count}, plans={plans_count}");
            }

            let resp = client
                .delete_json(&format!("/v1/projects/{}", urlencode(&id)))
                .await?;
            Ok(json!({
                "status": "deleted",
                "project_id": id,
                "project_title": title,
                "response": resp,
            }))
        }
        "daruma_project_use" => {
            let view = workspace::ScopeView::fetch_or_empty(client).await;
            let scope_path = args.get("scope_path").and_then(|v| v.as_str());
            match args.get("project_id") {
                Some(v) if v.is_null() => {
                    let scope = view.scope_for_binding(scope_path)?;
                    workspace::bind(client, &scope, None).await?;
                    Ok(json!({"workspace": view.key(), "scope": scope, "project_id": Value::Null}))
                }
                Some(v) => {
                    let pid = v
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("`project_id` must be a string or null"))?;
                    let scope = view.scope_for_binding(scope_path)?;
                    if let Some(remote) = args.get("remote_url").filter(|v| !v.is_null()) {
                        let remote = remote
                            .as_str()
                            .ok_or_else(|| anyhow::anyhow!("remote_url must be a string"))?;
                        let key = daruma_shared::scope_path::remote_key(remote)
                            .ok_or_else(|| anyhow::anyhow!("unsupported Git remote URL"))?;
                        let response = client
                            .put_json(
                                "/v1/repo-scopes",
                                json!({"scope_path":scope,"project_id":pid,"remote_url":remote}),
                            )
                            .await?;
                        anyhow::ensure!(
                            response["remote_key"].as_str() == Some(key.as_str()),
                            "server did not confirm remote binding"
                        );
                    } else {
                        workspace::bind(client, &scope, Some(pid)).await?;
                    }
                    Ok(json!({"workspace": view.key(), "scope": scope, "project_id": pid}))
                }
                None => anyhow::bail!("`project_id` is required (use null to clear)"),
            }
        }
        "daruma_workspace_info" => {
            let view = workspace::ScopeView::fetch_or_empty(client).await;
            let mcp_agent_id = client.authenticated_agent_id().await?;
            let (inferred_project, inferred_project_error) = match view.inferred_project() {
                Ok(project_id) => (project_id, None),
                Err(err) => (None, Some(err.to_string())),
            };
            Ok(json!({
                "workspace": view.key(),
                "mcp_agent_id": mcp_agent_id,
                "default_project": inferred_project.clone(),
                "inferred_project": inferred_project,
                "inferred_project_error": inferred_project_error,
                "scopes": view.scopes()
                    .iter()
                    .map(|(scope, project_id)| json!({
                        "scope": scope,
                        "name": std::path::Path::new(scope)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or(scope),
                        "project_id": project_id,
                    }))
                    .collect::<Vec<_>>(),
            }))
        }
        "daruma_set_status" => {
            let id = resolve_task_id(&args, "id")?;
            let status = required_string(&args, "status")?;
            let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut command =
                json!({"type":"set_status","id": id, "status": status, "force": force});
            // Omitted rather than sent as null: the server treats a blank reason
            // as no reason, and an explicit null would read like an attempted
            // override that silently did nothing.
            if let Some(reason) = args
                .get("override_reason")
                .and_then(|v| v.as_str())
                .filter(|r| !r.trim().is_empty())
            {
                command["override_reason"] = json!(reason);
            }
            if let Some(comment) = args.get("comment").filter(|v| !v.is_null()) {
                let body = comment
                    .get("body")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("`comment.body` (string) is required"))?;
                let mut note = json!({"body": body});
                if let Some(kind_raw) = comment.get("kind").and_then(|v| v.as_str()) {
                    note["kind"] = json!(normalise_comment_kind(kind_raw)?);
                }
                command["comment"] = note;
            }
            client.post_command(command).await
        }
        "daruma_set_priority" => {
            let id = resolve_task_id(&args, "id")?;
            let priority = required_string(&args, "priority")?;
            client
                .post_command(json!({"type":"set_priority","id": id, "priority": priority}))
                .await
        }
        "daruma_amend_plan_task" => {
            let (plan_id, task_id) = resolve_plan_and_task_ids(&args)?;
            let patch = args
                .get("patch")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("`patch` (object) is required"))?;
            let mut result = client
                .post_command(
                    json!({"type":"amend_plan_task","plan_id": plan_id,"task_id": task_id,"patch": patch}),
                )
                .await?;
            attach_critique(client, &plan_id, None, &mut result).await;
            Ok(result)
        }
        "daruma_move_project" => {
            let id = resolve_task_id(&args, "id")?;
            let project_id = match resolve_project_filter(client, &args, false, false, true).await?
            {
                ProjectFilter::Project(pid) => pid,
                ProjectFilter::None => {
                    anyhow::bail!("`project_id`, `project_scope`, or `scope_path` is required")
                }
                ProjectFilter::All => unreachable!("allow_all=false"),
            };
            client
                .post_command(json!({
                    "type":"update_task",
                    "id": id,
                    "patch": {
                        "project_id": project_id
                    }
                }))
                .await
        }
        "daruma_complete" => {
            let id = resolve_task_id(&args, "id")?;
            // Assemble an optional completion note from the loose args. Only
            // include `note` when at least one field is present, so a bare
            // `{id}` call stays byte-identical to the legacy command.
            let mut note = serde_json::Map::new();
            for key in ["reason", "result_summary", "acceptance_criteria_status"] {
                if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
                    note.insert(key.to_string(), json!(v));
                }
            }
            let comment = completion_comment(&args)?;
            if let Some(comment) = &comment {
                match note.get("result_summary").and_then(Value::as_str).map(str::trim) {
                    None | Some("") => {
                        note.insert("result_summary".to_string(), json!(comment.body));
                    }
                    Some(summary) if summary == comment.body => {}
                    Some(_) => anyhow::bail!(
                        "conflicting completion summaries: `comment` is an alias of `result_summary`; pass one"
                    ),
                }
            }
            if let Some(arts) = args.get("related_artifacts").and_then(|v| v.as_array()) {
                if !arts.is_empty() {
                    note.insert("related_artifacts".to_string(), json!(arts));
                }
            }
            let mut cmd = json!({"type":"complete_task","id": id});
            if !note.is_empty() {
                cmd["note"] = Value::Object(note);
            }
            let mut result = client.post_command(cmd).await?;
            // Like the set_status comment fusion, the summary becomes a task
            // comment only once the completion itself is accepted. A failed
            // post is reported, not hidden: the note still carries the text.
            if let Some(comment) = comment.filter(|_| result["success"] != false) {
                let posted = client
                    .post_json(
                        &format!("/v1/tasks/{id}/comments"),
                        json!({"body": comment.body, "kind": comment.kind}),
                    )
                    .await;
                if let Some(object) = result.as_object_mut() {
                    match posted {
                        Ok(posted) => object.insert("comment".into(), posted),
                        Err(error) => {
                            object.insert("comment_error".into(), json!(error.to_string()))
                        }
                    };
                }
            }
            Ok(result)
        }
        "daruma_delete" => {
            let id = resolve_task_id(&args, "id")?;
            client
                .post_command(json!({"type":"delete_task","id": id}))
                .await
        }
        "daruma_split" => {
            let parent = resolve_task_id(&args, "parent")?;
            let subtasks = args
                .get("subtasks")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("`subtasks` (array) is required"))?;
            client
                .post_command(json!({"type":"split_task","parent": parent, "subtasks": subtasks}))
                .await
        }
        "daruma_bulk_set_status" => {
            let ids = resolve_task_ids(&args, "ids")?;
            let status = required_string(&args, "status")?;
            client
                .post_command(json!({"type":"bulk_set_status","ids": ids, "status": status}))
                .await
        }
        "daruma_bulk_attach_to_plan" => {
            let plan_id = resolve_plan_id(&args, "plan_id")?;
            let task_ids = resolve_task_ids(&args, "ids")?;
            client
                .post_command(json!({
                    "type":"bulk_attach_to_plan",
                    "plan_id": plan_id,
                    "task_ids": task_ids,
                }))
                .await
        }
        // Forward to the Daruma server's batch complexity implementation.
        "daruma_ai_analyze_complexity" => {
            let plan_id = resolve_plan_id(&args, "plan_id")?;
            let mut body = json!({});
            if let Some(flag) = args.get("use_research_provider").and_then(|v| v.as_bool()) {
                body["use_research_provider"] = json!(flag);
            }
            client
                .post_json(&format!("/v1/ai/analyze-complexity/{plan_id}"), body)
                .await
        }
        "daruma_comment" => {
            let task_id = resolve_task_id(&args, "task_id")?;
            let body_text = required_string(&args, "body")?;
            // §3.8.8: optional semantic classification. We validate locally
            // against the canonical set so MCP callers get an immediate
            // error rather than a server-side 400. The authoritative parser
            // lives in `daruma_domain::CommentKind::FromStr`, mirrored
            // here so the mcp crate doesn't need a domain dependency.
            let mut body_json = json!({"body": body_text});
            if let Some(kind_raw) = args.get("kind").and_then(|v| v.as_str()) {
                let normalised = normalise_comment_kind(kind_raw)?;
                body_json["kind"] = json!(normalised);
            }
            if let Some(value) = args.get("client_command_id").filter(|v| !v.is_null()) {
                let key: uuid::Uuid = serde_json::from_value(value.clone())?;
                if body_json["kind"] != "intent" {
                    anyhow::bail!("client_command_id requires kind=intent");
                }
                body_json["client_command_id"] = json!(key);
            }
            client
                .post_json(&format!("/v1/tasks/{task_id}/comments"), body_json)
                .await
        }
        "daruma_reopen" => {
            let id = resolve_task_id(&args, "id")?;
            client
                .post_command(json!({"type":"set_status","id": id, "status": "todo"}))
                .await
        }
        "daruma_inbox_pull" => {
            let agent_id = required_string(&args, "agent_id")?;
            let long_poll = args
                .get("long_poll_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let max = args.get("max").and_then(|v| v.as_u64()).unwrap_or(100);
            client
                .get_json(&format!(
                    "/v1/agents/{agent_id}/inbox?long_poll={long_poll}&max={max}"
                ))
                .await
        }
        "daruma_subscribe_project" => {
            // One-shot polling form: deliver any events whose target_project
            // matches the requested project. The streaming form lives on
            // `/v1/ws` (subscribe with `projects: [...]`). For MVP, we just
            // return the snapshot of recent events.
            let since = args.get("since_seq").and_then(|v| v.as_u64()).unwrap_or(0);
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(100);
            client
                .get_json(&format!("/v1/events?since={since}&limit={limit}"))
                .await
        }
        "daruma_events_since" => client.get_json(&events_since_path(&args)).await,
        "daruma_healthz" => client.get_json("/v1/healthz").await,

        // ── Plan tools (W3.2) ─────────────────────────────────────────────
        "daruma_plan_create" => {
            let title = required_string(&args, "title")?;
            let project_id = required_string(&args, "project_id")?;
            // Server expects {plan: NewPlan, external_ref?}; NewPlan requires
            // an `owner: Actor` (we default to {kind: "user"}, matching the
            // /v1/plans e2e tests). Other fields are optional.
            let mut plan = json!({
                "title": title,
                "project_id": project_id,
                "owner": {"kind": "user"},
            });
            if let Some(desc) = args.get("description").and_then(|v| v.as_str()) {
                plan["description"] = json!(desc);
            }
            if let Some(goal) = args.get("goal").and_then(|v| v.as_str()) {
                plan["goal"] = json!(goal);
            }
            if let Some(parent) = args.get("parent_plan_id").and_then(|v| v.as_str()) {
                plan["parent_plan_id"] = json!(parent);
            }
            if let Some(criteria) = args.get("success_criteria") {
                plan["success_criteria"] = criteria.clone();
            }
            if let Some(brief) = args.get("source_brief").and_then(|v| v.as_str()) {
                plan["source_brief"] = json!(brief);
            }
            apply_plan_source(&args, &mut plan)?;
            client.post_json("/v1/plans", json!({ "plan": plan })).await
        }
        "daruma_plan_update" => {
            let id = resolve_plan_id(&args, "id")?;
            let patch = args
                .get("patch")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("`patch` (object) is required"))?;
            // Server expects {patch: PlanPatch}; wrap the patch payload.
            client
                .patch_json(&format!("/v1/plans/{id}"), json!({ "patch": patch }))
                .await
        }
        "daruma_plan_get" => {
            let id = resolve_plan_id(&args, "id")?;
            let view = view_arg(&args, "progress", &["progress", "detail", "tasks"])?;
            if args.get("root_task_id").is_some_and(|v| !v.is_null()) {
                if view != "detail" { anyhow::bail!("root_task_id requires view=detail"); }
                let root = resolve_exact_id(&args, IdKind::Task,"root_task_id")?;
                let resp = client.get_json(&format!("/v1/plans/{id}?root_task_id={}",urlencode(&root))).await?;
                return Ok(maybe_bounded(resp, &args, &id, "plan detail"));
            }
            let resp = client.get_json(&format!("/v1/plans/{id}")).await?;
            if view == "detail" {
                // Dedup applies to the detail view only — `progress` is already
                // compact, so replacing it with an `unchanged` marker saves
                // little and would surprise the common (progress) path.
                let updated_at = resp
                    .pointer("/plan/updated_at")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Ok(maybe_dedup(
                    client,
                    resp,
                    &args,
                    &id,
                    "plan detail",
                    updated_at.as_deref(),
                ))
            } else {
                let graph = client.get_json(&format!("/v1/plans/{id}/graph")).await?;
                if view == "tasks" {
                    Ok(plan_tasks_view(resp, graph))
                } else {
                    Ok(plan_progress_view(resp, graph))
                }
            }
        }
        "daruma_plan_list" => {
            let status = string_or_default(&args, "status", "draft,active");
            let view = view_arg(&args, "summary", &["summary", "detail"])?;
            let sort = string_or_default(&args, "sort", "created");
            let recently_updated_first = match sort.trim() {
                "created" => false,
                "updated" => true,
                other => {
                    anyhow::bail!("unknown sort: {other:?} (expected one of: created, updated)")
                }
            };
            let cursor = args.get("cursor").and_then(|v| v.as_str());
            let limit = mcp_collection_limit(&args);
            let mut params: Vec<(&str, String)> = vec![("status", urlencode(status.trim()))];
            for key in ["source", "channel"] {
                if let Some(value) = args.get(key).and_then(Value::as_str) {
                    params.push((key, urlencode(value)));
                }
            }
            if view == "detail" {
                params.push(("source_chain", "true".into()));
            }
            // A source spans projects on its own; without one the server needs
            // a project or an explicit `all`.
            let has_source = args.get("source").and_then(Value::as_str).is_some();
            match resolve_project_filter(client, &args, true, false, true).await? {
                ProjectFilter::All if has_source => {}
                ProjectFilter::All => params.push(("project_id", "all".to_string())),
                ProjectFilter::None if has_source => {}
                ProjectFilter::None => {
                    return project_selection_response(client, "daruma_plan_list", status.trim())
                        .await;
                }
                ProjectFilter::Project(pid) => {
                    params.push(("project_id", urlencode(&pid)));
                }
            }
            let qs = params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            let mut rows = client.get_json(&format!("/v1/plans?{qs}")).await?;
            if recently_updated_first {
                sort_rows_recently_updated(&mut rows);
            }
            let resp = mcp_page_by_id(rows, cursor, limit);
            Ok(if view == "detail" {
                resp
            } else {
                summarize_rows_protected(
                    resp,
                    &[
                        "id",
                        "title",
                        "status",
                        "project_id",
                        "parent_plan_id",
                        "updated_at",
                    ],
                )
            })
        }
        "daruma_plan_add_task" => {
            let (plan_id, task_id) = resolve_plan_and_task_ids(&args)?;
            let mut body = json!({"task_id": task_id});
            if let Some(pos) = args.get("position").and_then(|v| v.as_u64()) {
                body["position"] = json!(pos);
            }
            if let Some(deps) = args.get("depends_on").cloned() {
                body["depends_on"] = deps;
            }
            client
                .post_json(&format!("/v1/plans/{plan_id}/tasks"), body)
                .await
        }
        "daruma_plan_remove_task" => {
            let (plan_id, task_id) = resolve_plan_and_task_ids(&args)?;
            client
                .delete_json(&format!("/v1/plans/{plan_id}/tasks/{task_id}"))
                .await
        }
        "daruma_plan_reorder" => {
            let plan_id = resolve_plan_id(&args, "plan_id")?;
            let order = args
                .get("order")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("`order` (array of task ids) is required"))?;
            client
                .post_json(
                    &format!("/v1/plans/{plan_id}/reorder"),
                    json!({"order": order}),
                )
                .await
        }
        "daruma_plan_archive" => {
            let id = resolve_plan_id(&args, "id")?;
            client
                .post_json(&format!("/v1/plans/{id}/archive"), json!({}))
                .await
        }
        "daruma_plan_delete" => {
            let plan_id = resolve_plan_id(&args, "plan_id")?;
            client.delete_json(&format!("/v1/plans/{plan_id}")).await
        }
        "daruma_plan_set_status" => {
            let id = resolve_plan_id(&args, "plan_id")?;
            let status = required_string(&args, "status")?;
            let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut body = json!({ "status": status, "force": force });
            if let Some(reason) = args
                .get("override_reason")
                .and_then(|v| v.as_str())
                .filter(|r| !r.trim().is_empty())
            {
                body["override_reason"] = json!(reason);
            }
            client
                .post_json(&format!("/v1/plans/{id}/status"), body)
                .await
        }
        "daruma_plan_next_task" => {
            let id = resolve_plan_id(&args, "id")?;
            let ttl = args
                .get("claim_ttl_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            // `run_id` is optional: the server generates one when absent,
            // the same contract as `daruma_plan_drain_next`.
            let run = args
                .get("run_id")
                .and_then(Value::as_str)
                .map(|run_id| format!("run_id={}&", urlencode(run_id)))
                .unwrap_or_default();
            client
                .get_json(&format!(
                    "/v1/plans/{id}/next-task?{run}claim_ttl_secs={ttl}"
                ))
                .await
        }
        "daruma_plan_progress" => {
            let plan_id = resolve_plan_id(&args, "plan_id")?;
            let query = if args.get("session_id").is_some_and(|v| !v.is_null()) {
                format!(
                    "?session_id={}",
                    urlencode(&resolve_exact_id(&args, IdKind::Session, "session_id")?)
                )
            } else {
                String::new()
            };
            client
                .get_json(&format!("/v1/plans/{plan_id}/progress{query}"))
                .await
        }
        "daruma_plan_drain_next" => {
            let plan_id = resolve_plan_id(&args, "plan_id")?;
            let mut body = json!({});
            if let Some(run_id) = args.get("run_id").and_then(|v| v.as_str()) {
                body["run_id"] = json!(run_id);
            }
            if let Some(ttl) = args.get("claim_ttl_secs").and_then(|v| v.as_u64()) {
                body["claim_ttl_secs"] = json!(ttl);
            }
            if args
                .get("expected_task_id")
                .is_some_and(|value| !value.is_null())
            {
                body["expected_task_id"] =
                    json!(resolve_exact_id(&args, IdKind::Task, "expected_task_id")?);
            }
            forward_claim_session(&args, &mut body)?;
            client
                .post_json(&format!("/v1/plans/{plan_id}/drain-next"), body)
                .await
        }
        "daruma_plan_graph" => {
            let plan_id = resolve_plan_id(&args, "plan_id")?;
            client.get_json(&format!("/v1/plans/{plan_id}/graph")).await
        }
        "daruma_plan_fanout" => {
            let plan_id = resolve_plan_id(&args, "plan_id")?;
            client
                .get_json(&format!("/v1/plans/{plan_id}/fanout"))
                .await
        }
        "daruma_can_start" => {
            let task_id = resolve_task_id(&args, "task_id")?;
            let query = if args.get("session_id").is_some_and(|v| !v.is_null()) {
                format!(
                    "?session_id={}",
                    urlencode(&resolve_exact_id(&args, IdKind::Session, "session_id")?)
                )
            } else {
                String::new()
            };
            client
                .get_json(&format!("/v1/tasks/{task_id}/can_start{query}"))
                .await
        }

        // ── WorkspaceGraph tools (P3) ─────────────────────────────────────
        "daruma_workspacegraph_status" => client.get_json("/v1/workspacegraph/status").await,
        "daruma_workspacegraph_context" => {
            let node_id = required_string(&args, "node_id")?;
            let mut params: Vec<(&str, String)> = vec![("node_id", urlencode(&node_id))];
            if let Some(limit) = args.get("limit").and_then(|v| v.as_u64()) {
                params.push(("limit", limit.to_string()));
            }
            for key in ["view", "cursor", "expected_version"] {
                if let Some(value) = args.get(key).filter(|v| !v.is_null()) {
                    params.push((
                        key,
                        urlencode(
                            value
                                .as_str()
                                .ok_or_else(|| anyhow::anyhow!("{key} must be a string"))?,
                        ),
                    ));
                }
            }
            if let Some(value) = args.get("budget").filter(|v| !v.is_null()) {
                params.push((
                    "budget",
                    value
                        .as_u64()
                        .ok_or_else(|| anyhow::anyhow!("budget must be an integer"))?
                        .to_string(),
                ));
            }
            let qs = params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            client
                .get_json(&format!("/v1/workspacegraph/context?{qs}"))
                .await
        }
        "daruma_workspacegraph_related" => {
            let node_id = required_string(&args, "node_id")?;
            let mut params: Vec<(&str, String)> = vec![("node_id", urlencode(&node_id))];
            if let Some(depth) = args.get("depth").and_then(|v| v.as_u64()) {
                params.push(("depth", depth.to_string()));
            }
            if let Some(limit) = args.get("limit").and_then(|v| v.as_u64()) {
                params.push(("limit", limit.to_string()));
            }
            let qs = params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            client
                .get_json(&format!("/v1/workspacegraph/related?{qs}"))
                .await
        }
        "daruma_workspacegraph_search" => {
            let query = required_string(&args, "query")?;
            let limit = args.get("limit").and_then(|v| v.as_u64());
            let mut params: Vec<(&str, String)> = vec![("query", urlencode(&query))];
            match resolve_project_filter(client, &args, true, false, true).await? {
                ProjectFilter::All => params.push(("project_id", "all".to_string())),
                ProjectFilter::Project(pid) => params.push(("project_id", urlencode(&pid))),
                ProjectFilter::None => {}
            }
            if let Some(limit) = limit {
                params.push(("limit", limit.to_string()));
            }
            let qs = params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            client
                .get_json(&format!("/v1/workspacegraph/search?{qs}"))
                .await
        }
        "daruma_workspacegraph_impact" => {
            let node_id = required_string(&args, "node_id")?;
            let mut params: Vec<(&str, String)> = vec![("node_id", urlencode(&node_id))];
            if let Some(limit) = args.get("limit").and_then(|v| v.as_u64()) {
                params.push(("limit", limit.to_string()));
            }
            let qs = params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            client
                .get_json(&format!("/v1/workspacegraph/impact?{qs}"))
                .await
        }

        // ── Run tools (W3.2) ──────────────────────────────────────────────
        "daruma_run_start" => {
            let plan_id = resolve_plan_id(&args, "plan_id")?;
            // agent_id is optional: the server defaults it to the token's agent.
            let mut body = json!({"plan_id": plan_id});
            if let Some(agent_id) = optional_agent_id(&args) {
                body["agent_id"] = json!(agent_id);
            }
            if let Some(parent) = args.get("parent_run_id").and_then(|v| v.as_str()) {
                body["parent_run_id"] = json!(parent);
            }
            client.post_json("/v1/runs", body).await
        }
        "daruma_run_start_step" => {
            let (run_id, task_id) = resolve_id_pair(&args, IdKind::Run, IdKind::Task)?;
            client
                .post_json(
                    &format!("/v1/runs/{run_id}/step/start"),
                    json!({"task_id": task_id}),
                )
                .await
        }
        "daruma_run_finish_step" => {
            let (run_id, task_id) = resolve_id_pair(&args, IdKind::Run, IdKind::Task)?;
            let outcome = args.get("outcome").cloned().ok_or_else(|| {
                anyhow::anyhow!("`outcome` (object with `kind` field) is required")
            })?;
            client
                .post_json(
                    &format!("/v1/runs/{run_id}/step/finish"),
                    json!({"task_id": task_id, "outcome": outcome}),
                )
                .await
        }
        "daruma_run_complete" => {
            let run_id = resolve_run_id(&args, "run_id")?;
            client
                .post_json(&format!("/v1/runs/{run_id}/complete"), json!({}))
                .await
        }
        "daruma_run_abort" => {
            let run_id = resolve_run_id(&args, "run_id")?;
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("user_requested")
                .to_string();
            client
                .post_json(
                    &format!("/v1/runs/{run_id}/abort"),
                    json!({"reason": reason}),
                )
                .await
        }

        // ── Run note tools (§3.8.2) ───────────────────────────────────────
        "daruma_run_note_append" => {
            let run_id = resolve_run_id(&args, "run_id")?;
            let body = required_string(&args, "body")?;
            client
                .post_json(&format!("/v1/runs/{run_id}/notes"), json!({"body": body}))
                .await
        }
        "daruma_run_log" => {
            let run_id = resolve_run_id(&args, "run_id")?;
            let level = args
                .get("level")
                .and_then(|v| v.as_str())
                .unwrap_or("info")
                .trim()
                .to_ascii_lowercase();
            let level = match level.as_str() {
                "debug" | "info" | "warn" | "error" => level,
                _ => "info".to_string(),
            };
            let body = required_string(&args, "body")?;
            client
                .post_json(
                    &format!("/v1/runs/{run_id}/notes"),
                    json!({"body": format!("[{level}] {body}")}),
                )
                .await
        }
        "daruma_run_notes_list" => {
            let run_id = resolve_run_id(&args, "run_id")?;
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50);
            let mut path = format!("/v1/runs/{run_id}/notes?limit={limit}");
            if let Some(after) = args.get("after").and_then(|v| v.as_str()) {
                path.push_str("&after=");
                path.push_str(after);
            }
            client.get_json(&path).await
        }

        // ── Claim tools (W3.2) ────────────────────────────────────────────
        "daruma_claim" => {
            // The server claims for the authenticated agent; agent_id is optional.
            let task_id = resolve_task_id(&args, "task_id")?;
            let ttl_secs = args.get("ttl_secs").and_then(|v| v.as_u64()).unwrap_or(300);
            let mut body = json!({"task_id": task_id, "ttl_secs": ttl_secs});
            if let Some(agent_id) = optional_agent_id(&args) {
                body["agent_id"] = json!(agent_id);
            }
            forward_claim_session(&args, &mut body)?;
            client.post_json("/v1/claims", body).await
        }
        "daruma_release" => {
            // `me` = the authenticated holder when agent_id is omitted.
            let agent_id = optional_agent_id(&args).unwrap_or_else(|| "me".to_string());
            let task_id = resolve_task_id(&args, "task_id")?;
            let path = if args.get("claim_id").is_some_and(|v| !v.is_null()) {
                let task = task_id.parse::<daruma_shared::TaskId>()?;
                let agent = if agent_id == "me" {
                    agent_id
                } else {
                    agent_id.parse::<daruma_shared::AgentId>()?.to_string()
                };
                let claim = required_string(&args, "claim_id")?.parse::<daruma_shared::ClaimId>()?;
                format!("/v1/claims/{agent}/{task}/{}", claim.as_uuid())
            } else {
                format!("/v1/claims/{agent_id}/{task_id}")
            };
            client.delete_json(&path).await
        }

        // ── Work-lease tools (parallel-agent file coordination) ──────────
        "daruma_work_unit_create" => {
            let task_id = resolve_task_id(&args, "task_id")?;
            let title = required_string(&args, "title")?;
            let mut wu = json!({ "task_id": task_id, "title": title });
            for key in ["description", "stage_plan_id", "priority"] {
                if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
                    wu[key] = json!(v);
                }
            }
            for key in ["capability_tags", "artifact_refs", "acceptance"] {
                if let Some(v) = args.get(key).and_then(|v| v.as_array()) {
                    wu[key] = json!(v);
                }
            }
            client
                .post_json("/v1/work-units", json!({ "work_unit": wu }))
                .await
        }
        "daruma_work_unit_list" => {
            let task_id = resolve_task_id(&args, "task_id")?;
            client
                .get_json(&format!("/v1/tasks/{task_id}/work-units"))
                .await
        }
        "daruma_work_unit_drain_next" => {
            let task_id = resolve_task_id(&args, "task_id")?;
            let mut body = json!({ "task_id": task_id });
            if let Some(ttl) = args.get("ttl_secs").and_then(|v| v.as_u64()) {
                body["ttl_secs"] = json!(ttl);
            }
            client.post_json("/v1/work-units/drain-next", body).await
        }
        "daruma_work_unit_complete" => {
            let id = resolve_work_unit_id(&args, "id")?;
            let mut body = json!({});
            if let Some(o) = args.get("outcome").and_then(|v| v.as_str()) {
                body["outcome"] = json!(o);
            }
            if let Some(a) = args.get("produced_artifacts").and_then(|v| v.as_array()) {
                body["produced_artifacts"] = json!(a);
            }
            if let Some(n) = args.get("next_suggested_units").and_then(|v| v.as_array()) {
                body["next_suggested_units"] = json!(n);
            }
            client
                .post_json(&format!("/v1/work-units/{id}/complete"), body)
                .await
        }
        "daruma_handoff_request" => {
            let mut handoff = json!({
                "from_work_unit_id": resolve_exact_id(&args, IdKind::WorkUnit, "from_work_unit_id")?,
                "to_work_unit_id": resolve_exact_id(&args, IdKind::WorkUnit, "to_work_unit_id")?,
            });
            for key in ["required_artifact_ids", "checklist"] {
                if let Some(v) = args.get(key).and_then(|v| v.as_array()) {
                    handoff[key] = json!(v);
                }
            }
            if let Some(v) = args.get("required_state").and_then(|v| v.as_str()) {
                handoff["required_state"] = json!(v);
            }
            client
                .post_json("/v1/handoffs", json!({ "handoff": handoff }))
                .await
        }
        "daruma_handoff_respond" => {
            let id = required_string(&args, "handoff_id")?;
            let decision = required_string(&args, "decision")?;
            match decision.as_str() {
                "accept" => {
                    let mut body = json!({});
                    if let Some(n) = args.get("notes").and_then(|v| v.as_str()) {
                        body["notes"] = json!(n);
                    }
                    client
                        .post_json(&format!("/v1/handoffs/{id}/accept"), body)
                        .await
                }
                "reject" => {
                    let reason = required_string(&args, "reason")?;
                    let mut body = json!({ "reason": reason });
                    if let Some(c) = args.get("required_changes").and_then(|v| v.as_array()) {
                        body["required_changes"] = json!(c);
                    }
                    client
                        .post_json(&format!("/v1/handoffs/{id}/reject"), body)
                        .await
                }
                other => anyhow::bail!("decision must be `accept` or `reject`, got {other:?}"),
            }
        }
        "daruma_handoff_list" => {
            let id = resolve_work_unit_id(&args, "work_unit_id")?;
            client
                .get_json(&format!("/v1/work-units/{id}/handoffs"))
                .await
        }
        "daruma_work_unit_release" => {
            let id = resolve_work_unit_id(&args, "id")?;
            client
                .post_json(&format!("/v1/work-units/{id}/release"), json!({}))
                .await
        }
        "daruma_project_settings_get" => {
            let project_id = required_string(&args, "project_id")?;
            client
                .get_json(&format!("/v1/projects/{project_id}/settings"))
                .await
        }
        "daruma_source_extend" => {
            let mut body = json!({});
            for key in ["plan_id", "ref", "source", "upstream"] {
                if let Some(value) = args.get(key) {
                    body[key] = value.clone();
                }
            }
            client.post_json("/v1/sources/extend", body).await
        }
        "daruma_project_settings_update" => {
            let project_id = required_string(&args, "project_id")?;
            let mut auto_append = json!({});
            if let Some(v) = args.get("interview").and_then(|v| v.as_bool()) {
                auto_append["interview"] = json!(v);
            }
            if let Some(v) = args.get("human_log").and_then(|v| v.as_bool()) {
                auto_append["human_log"] = json!(v);
            }
            let mut body = json!({ "auto_append": auto_append });
            // Present-but-null is meaningful: it removes the policy.
            if let Some(policy) = args.get("intake_source") {
                body["intake_source"] = policy.clone();
            }
            if let Some(audit) = args.get("audit") {
                body["audit"] = audit.clone();
            }
            client
                .patch_json(&format!("/v1/projects/{project_id}/settings"), body)
                .await
        }
        "daruma_rule_list" => {
            let mut qs = Vec::new();
            for key in ["project_id", "plan_id", "task_id"] {
                if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
                    qs.push(format!("{key}={v}"));
                }
            }
            let path = if qs.is_empty() {
                "/v1/rules".to_string()
            } else {
                format!("/v1/rules?{}", qs.join("&"))
            };
            client.get_json(&path).await
        }
        "daruma_rule_get" => {
            let id = resolve_rule_id(&args, "id")?;
            client.get_json(&format!("/v1/rules/{id}")).await
        }
        "daruma_rule_create" => {
            let rule = args
                .get("rule")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("`rule` is required"))?;
            client.post_json("/v1/rules", json!({ "rule": rule })).await
        }
        "daruma_rule_update" => {
            let id = resolve_rule_id(&args, "id")?;
            let mut patch = args.clone();
            patch.remove("id");
            client
                .patch_json(&format!("/v1/rules/{id}"), Value::Object(patch))
                .await
        }
        "daruma_rule_disable" => {
            let id = resolve_rule_id(&args, "id")?;
            client
                .patch_json(&format!("/v1/rules/{id}"), json!({ "enabled": false }))
                .await
        }
        "daruma_evidence_submit" => {
            let evidence = args
                .get("evidence")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("`evidence` is required"))?;
            client
                .post_json("/v1/evidence", json!({ "evidence": evidence }))
                .await
        }
        "daruma_evidence_list" => {
            let mut qs = Vec::new();
            for key in ["project_id", "plan_id", "task_id"] {
                if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
                    qs.push(format!("{key}={v}"));
                }
            }
            if let Some(true) = args.get("include_superseded").and_then(|v| v.as_bool()) {
                qs.push("include_superseded=true".to_string());
            }
            let path = if qs.is_empty() {
                "/v1/evidence".to_string()
            } else {
                format!("/v1/evidence?{}", qs.join("&"))
            };
            client.get_json(&path).await
        }
        // ── Audit primitives ─────────────────────────────────────────────
        "daruma_audit_findings" => {
            if let Some(raw) = args
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
            {
                let id = raw.parse::<daruma_shared::AuditFindingId>()?;
                let found = client.get_json(&format!("/v1/audit/findings/{id}")).await?;
                if let Some(project) = args.get("project_id").and_then(Value::as_str) {
                    let expected = if project == "workspace" {
                        Value::Null
                    } else {
                        json!(project.parse::<daruma_shared::ProjectId>()?)
                    };
                    anyhow::ensure!(
                        found["finding"]["project_id"] == expected,
                        "finding outside requested project"
                    );
                }
                return Ok(found);
            }
            let project_id = args
                .get("project_id")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("either project_id or id is required"))?;
            let mut qs = vec![if project_id == "workspace" {
                "scope=workspace".to_string()
            } else {
                format!("project_id={project_id}")
            }];
            for key in ["severity", "category", "status"] {
                if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
                    qs.push(format!("{key}={v}"));
                }
            }
            client
                .get_json(&format!("/v1/audit/findings?{}", qs.join("&")))
                .await
        }
        "daruma_audit_finding_ack" => {
            let id = required_string(&args, "id")?.parse::<daruma_shared::AuditFindingId>()?;
            let status = required_string(&args, "status")?;
            let mut body = json!({"status":status});
            for key in ["reason", "plan_revision", "evidence_ids"] {
                if let Some(value) = args.get(key).filter(|v| !v.is_null()) {
                    body[key] = value.clone();
                }
            }
            client
                .post_json(&format!("/v1/audit/findings/{id}/status"), body)
                .await
        }
        "daruma_audit_stuck_tasks" => {
            let project_id = required_string(&args, "project_id")?;
            let mut qs = vec![format!("project_id={project_id}")];
            if let Some(s) = args.get("status").and_then(|v| v.as_str()) {
                qs.push(format!("status={s}"));
            }
            if let Some(h) = args.get("threshold_hours").and_then(|v| v.as_i64()) {
                qs.push(format!("threshold_hours={h}"));
            }
            client
                .get_json(&format!(
                    "/v1/audit/heuristics/stuck-tasks?{}",
                    qs.join("&")
                ))
                .await
        }
        "daruma_audit_duplicate_tasks" => {
            let project_id = required_string(&args, "project_id")?;
            let mut qs = vec![format!("project_id={project_id}")];
            if let Some(t) = args.get("threshold").and_then(|v| v.as_f64()) {
                qs.push(format!("threshold={t}"));
            }
            if let Some(l) = args.get("limit").and_then(|v| v.as_u64()) {
                qs.push(format!("limit={l}"));
            }
            client
                .get_json(&format!(
                    "/v1/audit/heuristics/duplicate-tasks?{}",
                    qs.join("&")
                ))
                .await
        }
        "daruma_audit_unread_documents" => {
            let project_id = required_string(&args, "project_id")?;
            let mut qs = vec![format!("project_id={project_id}")];
            if let Some(d) = args.get("days").and_then(|v| v.as_i64()) {
                qs.push(format!("days={d}"));
            }
            client
                .get_json(&format!(
                    "/v1/audit/heuristics/unread-documents?{}",
                    qs.join("&")
                ))
                .await
        }
        "daruma_workspace_resolve" => {
            let ws = workspace::global();
            let raw_path = args.get("scope_path").and_then(|v| v.as_str());
            let root_path = match (raw_path, ws) {
                (Some(p), Some(ws)) if !daruma_shared::is_absolute_scope_path(p) => {
                    std::path::Path::new(ws.key())
                        .join(p)
                        .to_string_lossy()
                        .into_owned()
                }
                (Some(p), _) => p.to_string(),
                (None, Some(ws)) => ws.key().to_string(),
                (None, None) => anyhow::bail!("`scope_path` is required (no workspace state)"),
            };
            let root_path = daruma_shared::normalize_scope_path(&root_path);
            let mut body = json!({ "root_path": root_path });
            if let Some(c) = args.get("create").and_then(|v| v.as_bool()) {
                body["create"] = json!(c);
            }
            if let Some(w) = args.get("workspace_id").and_then(|v| v.as_str()) {
                body["workspace_id"] = json!(w);
            }
            let resp = client
                .post_json("/v1/workspace-registry/resolve", body)
                .await?;
            // Persist the resolved project as this scope's default so later
            // unscoped calls hit it without re-resolving.
            if let Some(project_id) = resp.get("project_id").and_then(|v| v.as_str()) {
                let _ = workspace::bind(client, &root_path, Some(project_id)).await;
            }
            Ok(resp)
        }
        "daruma_workspace_list" => client.get_json("/v1/workspace-registry").await,
        "daruma_project_move_workspace" => {
            let project_id = required_string(&args, "project_id")?;
            let workspace_id = required_string(&args, "workspace_id")?;
            let mut body = json!({ "workspace_id": workspace_id });
            if let Some(r) = args.get("root_path").and_then(|v| v.as_str()) {
                body["root_path"] = json!(r);
            }
            client
                .patch_json(&format!("/v1/projects/{project_id}/workspace"), body)
                .await
        }
        "daruma_reserve_files" => {
            let agent_id = required_string(&args, "agent_id")?;
            let task_id = resolve_task_id(&args, "task_id")?;
            let paths = args.get("paths").and_then(|v| v.as_array()).cloned();
            let targets = args.get("targets").and_then(|v| v.as_array()).cloned();
            if paths.as_ref().is_none_or(|p| p.is_empty())
                && targets.as_ref().is_none_or(|t| t.is_empty())
            {
                anyhow::bail!("`paths` and/or `targets` (array of strings) is required");
            }
            let mut body = json!({
                "agent_id": agent_id,
                "task_id": task_id,
            });
            if let Some(p) = paths {
                body["paths"] = json!(p);
            }
            if let Some(t) = targets {
                body["targets"] = json!(t);
            }
            if let Some(m) = args.get("mode").and_then(|v| v.as_str()) {
                body["mode"] = json!(m);
            }
            if let Some(p) = args.get("project_id").and_then(|v| v.as_str()) {
                body["project_id"] = json!(p);
            }
            if let Some(ttl) = args.get("ttl_secs").and_then(|v| v.as_u64()) {
                body["ttl_secs"] = json!(ttl);
            }
            client.post_json("/v1/leases", body).await
        }
        "daruma_release_files" => {
            let agent_id = required_string(&args, "agent_id")?;
            let task_id = resolve_task_id(&args, "task_id")?;
            client
                .delete_json(&format!("/v1/leases/{agent_id}/{task_id}"))
                .await
        }
        "daruma_active_work" => {
            let path = match args.get("project_id").and_then(|v| v.as_str()) {
                Some(p) if !p.is_empty() => format!("/v1/leases?project_id={p}"),
                _ => "/v1/leases".to_string(),
            };
            client.get_json(&path).await
        }

        // ── Project-wide ready pool ──────────────────────────────────────
        "daruma_ready" => {
            let project_id = required_string(&args, "project_id")?;
            let session = if args.get("session_id").is_some_and(|v| !v.is_null()) {
                format!(
                    "&session_id={}",
                    urlencode(&resolve_exact_id(&args, IdKind::Session, "session_id")?)
                )
            } else {
                String::new()
            };
            client
                .get_json(&format!("/v1/ready?project_id={project_id}{session}"))
                .await
        }
        "daruma_ready_drain" => {
            let project_id = required_string(&args, "project_id")?;
            let mut body = json!({});
            if let Some(ttl) = args.get("claim_ttl_secs").and_then(|v| v.as_u64()) {
                body["claim_ttl_secs"] = json!(ttl);
            }
            client
                .post_json(&format!("/v1/ready/drain?project_id={project_id}"), body)
                .await
        }
        "daruma_doctor" => {
            let project_id = required_string(&args, "project_id")?;
            client
                .get_json(&format!("/v1/doctor?project_id={project_id}"))
                .await
        }
        "daruma_suggest_files" => {
            let task_id = resolve_task_id(&args, "task_id")?;
            client
                .get_json(&format!("/v1/leases/suggest?task_id={task_id}"))
                .await
        }

        // ── Session tools (W3.2 / Linear B.1) ────────────────────────────
        "daruma_session_start" => {
            let agent_id = session_agent_id(client, &args).await;
            let mut body = json!({"agent_id": agent_id});
            if let Some(parent) = args.get("parent_agent_id").and_then(|v| v.as_str()) {
                body["parent_agent_id"] = json!(parent);
            }
            let metadata = args.get("metadata").cloned().unwrap_or_else(|| json!({}));
            body["metadata"] = session_metadata::merge_defaults(metadata);
            client.post_json("/v1/sessions", body).await
        }
        "daruma_session_get" => {
            let id = resolve_session_id(&args, "id")?;
            client.get_json(&format!("/v1/sessions/{id}")).await
        }
        "daruma_session_list" => {
            let agent_id = session_agent_id(client, &args).await;
            client
                .get_json(&format!("/v1/sessions?agent_id={agent_id}"))
                .await
        }
        "daruma_session_end" => {
            let id = resolve_session_id(&args, "id")?;
            client
                .post_json(&format!("/v1/sessions/{id}/end"), json!({}))
                .await
        }
        "daruma_session_set_plan" => {
            let id = resolve_session_id(&args, "id")?;
            let steps = args
                .get("steps")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("`steps` (array, max 100) is required"))?;
            client
                .patch_json(
                    &format!("/v1/sessions/{id}/plan-steps"),
                    json!({"steps": steps}),
                )
                .await
        }
        "daruma_session_artifact" => {
            let session_id = resolve_session_id(&args, "session_id")?;
            let kind = required_string(&args, "kind")?;
            let reference = required_string(&args, "ref")?;
            let mut body = json!({"kind": kind, "ref": reference});
            if let Some(metadata) = args.get("metadata").cloned() {
                body["metadata"] = metadata;
            }
            client
                .post_json(&format!("/v1/sessions/{session_id}/artifacts"), body)
                .await
        }
        "daruma_session_artifacts_list" => {
            let id = resolve_session_id(&args, "id")?;
            client
                .get_json(&format!("/v1/sessions/{id}/artifacts"))
                .await
        }

        // ── Signal tools (W3.2 / Linear B.5) ─────────────────────────────
        "daruma_signal_send" => {
            let run_id = resolve_run_id(&args, "run_id")?;
            let kind = args
                .get("kind")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("`kind` (signal object) is required"))?;
            client
                .post_json(&format!("/v1/runs/{run_id}/signal"), json!({"kind": kind}))
                .await
        }
        "daruma_signal_respond" => {
            let run_id = resolve_run_id(&args, "run_id")?;
            let choice = required_string(&args, "choice")?;
            client
                .post_json(
                    &format!("/v1/runs/{run_id}/signal/respond"),
                    json!({"choice": choice}),
                )
                .await
        }

        // ── Relation tools (§3.2 W3.2) ───────────────────────────────────
        "daruma_link" => {
            let from = required_string(&args, "from")?;
            let to = required_string(&args, "to")?;
            let kind = required_string(&args, "kind")?;
            let mut body = serde_json::json!({"from": from, "to": to, "kind": kind});
            if let Some(ccid) = args.get("client_command_id").and_then(|v| v.as_str()) {
                body["client_command_id"] = serde_json::json!(ccid);
            }
            client.post_json("/v1/relations", body).await
        }
        "daruma_unlink" => {
            let relation_id = resolve_relation_id(&args, "relation_id")?;
            client
                .delete_json(&format!("/v1/relations/{relation_id}"))
                .await
        }
        "daruma_relations" => {
            let task_id = resolve_task_id(&args, "task_id")?;
            client
                .get_json(&format!("/v1/tasks/{task_id}/relations"))
                .await
        }

        // ── Document tools (PR1 §7) ───────────────────────────────────────
        "daruma_doc_create" => {
            let project_id = required_string(&args, "project_id")?;
            let kind = required_string(&args, "kind")?;
            let title = required_string(&args, "title")?;
            let mut new_doc = json!({
                "project_id": project_id,
                "kind": kind,
                "title": title,
            });
            if let Some(content) = args.get("content").and_then(|v| v.as_str()) {
                new_doc["content"] = json!(content);
            }
            for key in ["status", "task_id", "trigger_kind", "consumer"] {
                if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
                    new_doc[key] = json!(v);
                }
            }
            client
                .post_json("/v1/documents", json!({ "new_doc": new_doc }))
                .await
        }
        "daruma_doc_get" => {
            let id = resolve_doc_id(&args, "document_id")?;
            let mut path = format!("/v1/documents/{id}");
            if args.get("root_task_id").is_some_and(|v| !v.is_null()) {
                path.push_str(&format!(
                    "?root_task_id={}",
                    urlencode(&resolve_exact_id(&args, IdKind::Task, "root_task_id")?)
                ));
            }
            if args.get("expected_version").is_some_and(|v| !v.is_null()) {
                let sep = if path.contains('?') { '&' } else { '?' };
                path.push_str(&format!(
                    "{sep}expected_version={}",
                    urlencode(&required_string(&args, "expected_version")?)
                ));
            }
            let mut resp = client.get_json(&path).await?;
            if resp["document"]["content"]
                .as_str()
                .unwrap_or_default()
                .is_empty()
            {
                resp["incomplete"] = json!(true);
                resp["document"]["content_state"] = json!("unavailable");
            }
            Ok(maybe_bounded(resp, &args, &id, "document content"))
        }
        "daruma_doc_append" => {
            let id = resolve_doc_id(&args, "document_id")?;
            let content = required_string(&args, "content")?;
            client
                .post_json(
                    &format!("/v1/documents/{id}/append"),
                    json!({ "content": content }),
                )
                .await
        }
        "daruma_doc_replace" => {
            let id = resolve_doc_id(&args, "document_id")?;
            let content = required_string(&args, "content")?;
            client
                .patch_json(
                    &format!("/v1/documents/{id}"),
                    json!({ "content": content }),
                )
                .await
        }
        "daruma_doc_rename" => {
            let id = resolve_doc_id(&args, "document_id")?;
            let title = required_string(&args, "title")?;
            client
                .patch_json(&format!("/v1/documents/{id}"), json!({ "title": title }))
                .await
        }
        "daruma_doc_archive" => {
            let id = resolve_doc_id(&args, "document_id")?;
            client
                .post_json(&format!("/v1/documents/{id}/archive"), json!({}))
                .await
        }
        "daruma_doc_set_status" => {
            let id = resolve_doc_id(&args, "document_id")?;
            let status = required_string(&args, "status")?;
            client
                .patch_json(&format!("/v1/documents/{id}"), json!({ "status": status }))
                .await
        }
        "daruma_doc_link_task" => {
            let id = resolve_doc_id(&args, "document_id")?;
            // Explicit `task_id: null` (or absent with no task-side `id`)
            // unlinks — the PATCH body distinguishes present-null from
            // absent, so always send the key.
            let task_id = match doc_link_task_id(&args, &id)? {
                Some(task_id) => {
                    check_id_kind("task_id", task_id, IdKind::Task)?;
                    json!(task_id)
                }
                None => Value::Null,
            };
            client
                .patch_json(
                    &format!("/v1/documents/{id}"),
                    json!({ "task_id": task_id }),
                )
                .await
        }
        "daruma_doc_list" => {
            // `project_id` falls back to the workspace default. The URL
            // path requires a project id, so we bail with a friendly error
            // if neither is set instead of producing a malformed URL.
            let project_id = match resolve_project_filter(client, &args, false, false, true).await?
            {
                ProjectFilter::Project(pid) => pid,
                ProjectFilter::None => {
                    anyhow::bail!(
                        "`project_id`, `project_scope`, or `scope_path` is required and no daruma scope is resolved"
                    )
                }
                ProjectFilter::All => unreachable!("allow_all=false"),
            };
            let mut qs = String::new();
            if let Some(kind) = args.get("kind").and_then(|v| v.as_str()) {
                qs.push_str(&format!("kind={}&", urlencode(kind)));
            }
            let include_archived = args
                .get("include_archived")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            qs.push_str(&format!("include_archived={include_archived}"));
            if args.get("metadata_only").and_then(Value::as_bool) == Some(true) {
                qs.push_str("&metadata_only=true");
            }
            client
                .get_json(&format!("/v1/projects/{project_id}/documents?{qs}"))
                .await
        }

        // ── Version-history tools ─────────────────────────────────────────
        "daruma_history_list" => {
            let entity_type = required_string(&args, "entity_type")?;
            let entity_id = required_string(&args, "entity_id")?;
            let limit = optional_u32(&args, "limit").unwrap_or(50);
            client
                .get_json(&format!(
                    "/v1/history?entity_type={}&entity_id={}&limit={limit}",
                    urlencode(&entity_type),
                    urlencode(&entity_id)
                ))
                .await
        }
        "daruma_history_get" => {
            let id = required_string(&args, "version_id")?;
            client.get_json(&format!("/v1/history/{id}")).await
        }
        "daruma_history_compare" => {
            let entity_type = required_string(&args, "entity_type")?;
            let entity_id = required_string(&args, "entity_id")?;
            let from = required_i64(&args, "from")?;
            let to = required_i64(&args, "to")?;
            client
                .get_json(&format!(
                    "/v1/history/compare?entity_type={}&entity_id={}&from={from}&to={to}",
                    urlencode(&entity_type),
                    urlencode(&entity_id)
                ))
                .await
        }
        "daruma_history_latest" => {
            let limit = optional_u32(&args, "limit").unwrap_or(50);
            client
                .get_json(&format!("/v1/history/latest?limit={limit}"))
                .await
        }
        "daruma_history_summary" => {
            let entity_type = required_string(&args, "entity_type")?;
            let entity_id = required_string(&args, "entity_id")?;
            let limit = optional_u32(&args, "limit").unwrap_or(50);
            client
                .get_json(&format!(
                    "/v1/history/summary?entity_type={}&entity_id={}&limit={limit}",
                    urlencode(&entity_type),
                    urlencode(&entity_id)
                ))
                .await
        }
        "daruma_history_rollback" => {
            let id = required_string(&args, "version_id")?;
            client
                .post_json(&format!("/v1/history/{id}/rollback"), json!({}))
                .await
        }

        // ── Artifact Registry (P4) ───────────────────────────────────────
        "daruma_artifact_register" => {
            let uri = required_string(&args, "uri")?;
            let title = required_string(&args, "title")?;
            let mut body = json!({"uri": uri, "title": title});
            for key in ["description", "task_id", "project_id"] {
                if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
                    body[key] = json!(v);
                }
            }
            client.post_json("/v1/artifacts", body).await
        }
        "daruma_artifact_update" => {
            let artifact_id = resolve_artifact_id(&args, "artifact_id")?;
            let mut body = json!({});
            for key in ["title", "description"] {
                if let Some(value) = args.get(key).and_then(|value| value.as_str()) {
                    body[key] = json!(value);
                }
            }
            client
                .post_json(&format!("/v1/artifacts/{artifact_id}/update"), body)
                .await
        }
        "daruma_artifact_commit_write" => {
            let artifact_id = resolve_artifact_id(&args, "artifact_id")?;
            let fencing_token = required_i64(&args, "fencing_token")?;
            let mut body = json!({"fencing_token": fencing_token});
            if let Some(version) = args.get("version").and_then(|value| value.as_str()) {
                body["version"] = json!(version);
            }
            client
                .post_json(&format!("/v1/artifacts/{artifact_id}/commit-write"), body)
                .await
        }
        "daruma_artifact_deprecate" => {
            let artifact_id = resolve_artifact_id(&args, "artifact_id")?;
            let body = match args.get("reason").and_then(|v| v.as_str()) {
                Some(reason) => json!({ "reason": reason }),
                None => json!({}),
            };
            client
                .post_json(&format!("/v1/artifacts/{artifact_id}/deprecate"), body)
                .await
        }
        name @ ("daruma_artifact_relation_add" | "daruma_artifact_relation_remove") => {
            let from = required_string(&args, "from")?;
            let to = required_string(&args, "to")?;
            let kind = required_string(&args, "kind")?;
            let path = if name == "daruma_artifact_relation_add" {
                "/v1/artifact-relations"
            } else {
                "/v1/artifact-relations/remove"
            };
            client
                .post_json(path, json!({"from": from, "to": to, "kind": kind}))
                .await
        }
        "daruma_artifact_list" => {
            let mut params: Vec<(&str, String)> = vec![];
            if let Some(p) = args.get("project_id").and_then(|v| v.as_str()) {
                params.push(("project_id", urlencode(p)));
            }
            if let Some(t) = args.get("task_id").and_then(|v| v.as_str()) {
                params.push(("task_id", urlencode(t)));
            }
            if let Some(s) = args.get("status").and_then(|v| v.as_str()) {
                params.push(("status", urlencode(s)));
            }
            if let Some(true) = args.get("include_superseded").and_then(|v| v.as_bool()) {
                params.push(("include_superseded", "true".to_string()));
            }
            if args.get("metadata_only").and_then(Value::as_bool) == Some(true) {
                params.push(("metadata_only", "true".into()));
            }
            let qs = params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            let path = if qs.is_empty() {
                "/v1/artifacts".to_string()
            } else {
                format!("/v1/artifacts?{qs}")
            };
            client.get_json(&path).await
        }
        "daruma_artifact_impact" => {
            let artifact_id = resolve_artifact_id(&args, "artifact_id")?;
            let path = match args.get("limit").and_then(|value| value.as_u64()) {
                Some(limit) => format!("/v1/artifacts/{artifact_id}/impact?limit={limit}"),
                None => format!("/v1/artifacts/{artifact_id}/impact"),
            };
            client.get_json(&path).await
        }
        "daruma_role_artifact_propose" => {
            let task_id = resolve_task_id(&args, "task_id")?;
            let role = required_string(&args, "role")?;
            let kind = required_string(&args, "kind")?;
            let mut body = json!({"task_id": task_id, "role": role, "kind": kind});
            if let Some(payload) = args.get("payload") {
                body["payload"] = payload.clone();
            }
            for key in ["title", "supersedes"] {
                if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
                    body[key] = json!(v);
                }
            }
            client.post_json("/v1/role-artifacts", body).await
        }
        "daruma_role_artifact_set_status" => {
            let artifact_id = resolve_artifact_id(&args, "artifact_id")?;
            let status = required_string(&args, "status")?;
            client
                .post_json(
                    &format!("/v1/artifacts/{artifact_id}/role-status"),
                    json!({"status": status}),
                )
                .await
        }
        "daruma_role_artifact_apply_patch" => {
            let artifact_id = resolve_artifact_id(&args, "artifact_id")?;
            let path = required_string(&args, "path")?;
            let content = required_string(&args, "content")?;
            let dry_run = args
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            client
                .post_json(
                    &format!("/v1/artifacts/{artifact_id}/apply-patch"),
                    json!({"path": path, "content": content, "dry_run": dry_run}),
                )
                .await
        }
        "daruma_role_artifact_list" => {
            let task_id = resolve_task_id(&args, "task_id")?;
            let mut params = vec![format!("task_id={}", urlencode(&task_id))];
            if args.get("metadata_only").and_then(Value::as_bool) == Some(true) {
                params.push("metadata_only=true".into());
            }
            for key in ["role", "kind", "status"] {
                if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
                    params.push(format!("{key}={}", urlencode(v)));
                }
            }
            client
                .get_json(&format!("/v1/role-artifacts?{}", params.join("&")))
                .await
        }

        other => anyhow::bail!("unknown tool: {other}"),
    }
}

// ── schema builders ──────────────────────────────────────────────────────────

fn empty_schema() -> Value {
    json!({"type":"object","properties":{}})
}

fn schema_with_id(field: &str) -> Value {
    json!({
        "type":"object",
        "properties": {field: {"type":"string"}},
        "required": [field]
    })
}

/// Advertise an id name the dispatch resolver already accepts for `key`
/// ([`resolve_id`]): `alias` joins the properties and `key` leaves
/// `required`, since either name satisfies the call; a call with neither
/// fails with the accepted names. No prose here — `tools/list` is
/// size-budgeted, and the server instructions state the rule once.
fn with_id_alias(mut schema: Value, key: &str, alias: &str) -> Value {
    schema["properties"][alias] = json!({"type":"string"});
    let object = schema.as_object_mut().expect("tool schema is an object");
    if let Some(required) = object.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|name| name != key);
        if required.is_empty() {
            object.remove("required");
        }
    }
    schema
}

/// `schema_with_id` plus an optional `max_tokens` budget for bounded excerpt
/// reads. Without `max_tokens` the tool returns the full object (unchanged);
/// with it, prose is trimmed to fit and a `truncation` marker is attached.
///
/// When `with_dedup` is set, an optional `dedup` boolean is advertised too
/// (task D session dedup). It is off unless the tool actually implements dedup,
/// so clients that do not understand the `unchanged` marker never see it.
fn schema_bounded_read(field: &str, id_desc: &str) -> Value {
    schema_bounded_read_ext(field, Some(id_desc), false)
}

fn schema_get_task() -> Value {
    let mut schema = schema_bounded_read_ext("id", None, true);
    schema["properties"]["root_task_id"] = json!({"type":"string"});
    schema["properties"]["comments"] = json!({
        "type":"boolean",
        "default": false,
        "description":"Attach the full comment list."
    });
    schema
}

fn schema_bounded_read_ext(field: &str, id_desc: Option<&str>, with_dedup: bool) -> Value {
    let mut props = json!({
        field: match id_desc {
            Some(desc) => json!({"type":"string","description": desc}),
            None => json!({"type":"string"}),
        },
        "max_tokens": {
            "type":"integer",
            "minimum": 1,
            "description":"Token budget for a bounded excerpt; trims prose, `truncation` reports omissions; never trims id/status/priority. Omit for the full object."
        }
    });
    if with_dedup {
        props.as_object_mut().unwrap().insert(
            "dedup".to_string(),
            json!({
                "type":"boolean",
                "default": false,
                "description":"A hit returns `unchanged` with `ref`; re-read without `dedup` for the full object."
            }),
        );
    }
    json!({
        "type":"object",
        "properties": props,
        "required": [field]
    })
}

/// `comment` on `daruma_complete`: the work summary as the shipped
/// next-prompts and client commands passed it. It is an alias of
/// `result_summary` (dropping it silently lost that summary) and is also kept
/// as a task comment, so the summary reads back in the task's comments.
struct CompletionComment {
    body: String,
    kind: &'static str,
}

/// Accepts a string or the `{body, kind?}` object `daruma_set_status` uses;
/// `kind` defaults to `outcome`. A blank comment is no comment.
fn completion_comment(args: &Map<String, Value>) -> anyhow::Result<Option<CompletionComment>> {
    let (body, kind) = match args.get("comment") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(text)) => (text.as_str(), None),
        Some(Value::Object(obj)) => (
            obj.get("body")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("`comment.body` (string) is required"))?,
            obj.get("kind").and_then(Value::as_str),
        ),
        Some(_) => anyhow::bail!("`comment` must be a string or an object with `body`"),
    };
    let body = body.trim();
    if body.is_empty() {
        return Ok(None);
    }
    let kind = match kind {
        Some(raw) => normalise_comment_kind(raw)?,
        None => "outcome",
    };
    Ok(Some(CompletionComment {
        body: body.to_string(),
        kind,
    }))
}

/// Complete a task with an optional completion note. The note fields are all
/// optional and omittable — calling with just `id` is the legacy behaviour.
fn schema_complete() -> Value {
    json!({
        "type":"object",
        "properties": {
            "id": {"type":"string"},
            "reason": {"type":"string","description":"Why the task is done."},
            "result_summary": {"type":"string","description":"Produced outcome."},
            "acceptance_criteria_status": {"type":"string","description":"Acceptance-criteria result."},
            "related_artifacts": {"type":"array","items":{"type":"string"},"description":"Produced paths, URLs, docs, or PRs."}
        },
        "required": ["id"]
    })
}

fn schema_rule_list() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {"type":"string","description":"List rules at this project scope."},
            "plan_id": {"type":"string","description":"List rules at this plan scope."},
            "task_id": {"type":"string","description":"List rules at this task scope."}
        }
    })
}

fn schema_rule_create() -> Value {
    json!({
        "type":"object",
        "properties": {
            "rule": {
                "type":"object",
                "description":"Lifecycle rule (see docs/LIFECYCLE_RULES_SPEC.md).",
                "properties": {
                    "rule_key": {"type":"string","description":"Stable key for inheritance/override, e.g. completion-note."},
                    "title": {"type":"string"},
                    "scope": {"type":"object","description":"{\"kind\":\"tenant\"} | {\"kind\":\"project\",\"id\":...} | plan | task."},
                    "trigger": {"type":"string","enum":["project.created","plan.created","plan.before_approve","task.created","task.before_start","task.before_complete","run.before_execute","run.before_complete"]},
                    "condition": {"type":["object","null"],"description":"Optional targeting: status_from/status_to."},
                    "requirement": {"type":"object","description":"Tagged by `type` (read_artifact, impact_check, completion_note, …; wip_limit {max_in_progress}: task.before_start on tenant/project/plan only)."},
                    "mode": {"type":"string","enum":["off","recommendation","required"]},
                    "message": {"type":"string"},
                    "override_allowed": {"type":"boolean"},
                    "enabled": {"type":"boolean"}
                },
                "required": ["rule_key","title","scope","trigger","requirement"]
            }
        },
        "required": ["rule"]
    })
}

fn schema_rule_update() -> Value {
    json!({
        "type":"object",
        "properties": {
            "id": {"type":"string","description":"Rule identifier."},
            "title": {"type":"string"},
            "condition": {"type":["object","null"]},
            "requirement": {"type":"object"},
            "mode": {"type":"string","enum":["off","recommendation","required"]},
            "message": {"type":"string"},
            "override_allowed": {"type":"boolean"},
            "enabled": {"type":"boolean"}
        },
        "required": ["id"]
    })
}

fn schema_evidence_submit() -> Value {
    json!({
        "type":"object",
        "properties": {
            "evidence": {
                "type":"object",
                "description":"Immutable evidence record.",
                "properties": {
                    "kind": {"type":"string","enum":["document_read_ack","impact_assessment","decision_record","completion_note","artifact_created","owner_assigned","acceptance_criteria_defined","risk_check_completed"]},
                    "scope": {"type":"object","description":"{kind: tenant|project|plan|task} plus `id` for non-tenant scopes."},
                    "target": {"type":"string","description":"Requirement target; omit = any."},
                    "doc_version": {"type":"string","description":"Version for document_read_ack."},
                    "reason": {"type":"string"},
                    "payload": {"description":"Check: runs, passed, env_kind ci|container|host|manual, env_ref."},
                    "project_id": {"type":"string"},
                    "plan_id": {"type":"string"},
                    "task_id": {"type":"string"},
                    "run_id": {"type":"string"},
                    "artifact_id": {"type":"string"},
                    "rule_id": {"type":"string"},
                    "supersedes": {"type":"string","description":"Record this one replaces."}
                },
                "required": ["kind","scope"]
            }
        },
        "required": ["evidence"]
    })
}

fn schema_evidence_list() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {"type":"string","description":"Project scope."},
            "plan_id": {"type":"string","description":"Plan scope."},
            "task_id": {"type":"string","description":"Task scope."},
            "include_superseded": {"type":"boolean","default":false,"description":"Include replaced records."}
        }
    })
}

fn schema_audit_findings() -> Value {
    json!({
        "type":"object",
        "properties": {
            "id":{"type":["string","null"]},
            "project_id": {"type":["string","null"],"description":"Project to list findings for, or `workspace` for workspace-scope findings."},
            "severity": {"type":["string","null"],"enum":["error","warn","info",null]},
            "category": {"type":["string","null"],"description":"Filter by category bucket."},
            "status": {"type":["string","null"],"enum":["open","acknowledged","muted","resolved",null]}
        }
    })
}

fn schema_audit_finding_ack() -> Value {
    json!({
        "type":"object",
        "properties": {
            "reason":{"type":["string","null"],"description":"Critique response or decision basis."},
            "plan_revision":{"type":["string","null"]},
            "evidence_ids":{"type":["array","null"],"items":{"type":"string"}},
            "id": {"type":"string"},
            "status": {"type":"string","enum":["open","acknowledged","muted","resolved"]}
        },
        "required": ["id","status"]
    })
}

fn schema_audit_stuck_tasks() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {"type":"string","description":"Project to inspect."},
            "status": {"type":"string","enum":["inbox","todo","in_progress","in_review","done","cancelled"],"description":"Status to inspect (default in_progress)."},
            "threshold_hours": {"type":"integer","description":"Stuck threshold in hours (default 72)."}
        },
        "required": ["project_id"]
    })
}

fn schema_audit_duplicate_tasks() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {"type":"string","description":"Project to inspect."},
            "threshold": {"type":"number","description":"bm25 threshold; pairs with rank <= this are returned (lower = stronger; default -1.0)."},
            "limit": {"type":"integer","description":"Per-task candidate cap (default 20)."}
        },
        "required": ["project_id"]
    })
}

fn schema_audit_unread_documents() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {"type":"string","description":"Project to inspect."},
            "days": {"type":"integer","description":"Days since last read (default 30); never-read documents always qualify."}
        },
        "required": ["project_id"]
    })
}

fn schema_with_plan_id() -> Value {
    json!({
        "type":"object",
        "properties": {"plan_id": {"type":"string","description":"Plan identifier"}},
        "required": ["plan_id"]
    })
}

fn schema_plan_materialize() -> Value {
    let source_fields = json!({
        "ref":{"type":"string"}, "label":{"type":"string"},
        "occurred_at":{"type":"string"}, "note":{"type":"string"}
    });
    let mut source = json!({"type":"object","properties":source_fields});
    source["properties"]["upstream"] = json!({
        "type":"array","items":{"type":"object","properties":source_fields},"description":"Nearest first."
    });
    json!({
        "type":"object",
        "properties": {
            "client_command_id": {"type":"string","format":"uuid","description":"Replay for 7 days. Incompatible with claim."},
            "plan": {
                "type":"object",
                "description":"Create with title or append by id.",
                "properties": {
                    "id": {"type":"string","description":"Append to this plan. Completed reopens; abandoned/archived refuse."},
                    "separate": {"type":"boolean","description":"New plan beside `plan_choice_required` candidates."},
                    "title": {"type":"string","description":"Required to create."},
                    "description": {"type":"string"},
                    "goal": {"type":"string"},
                    "success_criteria": {"type":"array","items":{"type":"string"}},
                    "parent_plan_id": {"type":"string"},
                    "source_brief": {"type":"string","description":"Original request or trigger; immutable."},
                    "source": source,
                    "git_context": {"type":"object","properties":{
                        "repo":{"type":"string"}, "branch":{"type":"string"},
                        "head_sha":{"type":"string"}, "mr_url":{"type":"string"}
                    }},
                    "project_id": {"type":"string","description":"Repo default."}
                }
            },
            "tasks": {
                "type":"array",
                "minItems": 1,
                "items": {
                    "type":"object",
                    "properties": {
                        "title": {"type":"string"},
                        "description": {"type":"string"},
                        "priority": {"type":"string","enum":["p0","p1","p2","p3"]},
                        "due_at": {"type":"string","description":"RFC3339."},
                        "key": {"type":"string","description":"Required on every graph task."},
                        "depends_on": {"type":"array","items":{"type":"string"},"description":"Prerequisite keys."},
                        "blocks": {"type":"array","items":{"type":"string"},"description":"Blocked keys (global relations)."},
                        "acceptance_criteria": {"type":"array","items":{"type":"string"}},
                        "external_key": {"type":"string","description":"Workspace key; repeats attach the existing task and comment."}
                    },
                    "required":["title"]
                }
            },
            "claim": {
                "type":"object",
                "properties":{
                    "ttl_secs":{"type":"integer"}, "run_id":{"type":"string"}, "session_id":{"type":"string"}
                },
                "description":"Claim next after write; see claim.outcome."
            },
            "scope": {
                "type":"string",
                "description":"Repo scope"
            },
            "project_scope": {
                "type":"string",
                "description":"Repo scope alias"
            },
            "remote_url": {"type":"string"},
            "scope_path": {
                "type":"string",
                "description":"Path; nearest configured scope applies."
            }
        },
        "required":["plan","tasks"]
    })
}

fn schema_update() -> Value {
    json!({
        "type":"object",
        "properties": {
            "id": {"type":"string"},
            "title": {"type":"string"},
            "description": {"type":"string"},
            "due_at": {
                "description":"RFC3339 timestamp to set, or null to clear.",
                "anyOf": [{"type":"string"}, {"type":"null"}]
            },
            "git_context": {"anyOf": [{"type":"object"}, {"type":"null"}]}
        },
        "required":["id"]
    })
}

fn schema_set_status() -> Value {
    json!({
        "type":"object",
        "properties": {
            "id": {"type":"string"},
            "status": {"type":"string","enum":["inbox","todo","in_progress","in_review","done","cancelled"]},
            "force": {
                "type":"boolean",
                "description":"Suppress the soft can_start warning when setting in_progress."
            },
            "override_reason": {
                "type":"string",
                "description":"With `force`: why an overridable rule is bypassed; blank/non-overridable blocks the call. Prefer daruma_evidence_submit."
            },
            "comment": {
                "type":"object",
                "description":"Recorded atomically with the transition (≤4 KiB); dropped if it is rejected.",
                "properties": {
                    "body": {"type":"string"},
                    "kind": {"type":"string","enum":["intent","progress","outcome","blocker","research"]}
                },
                "required":["body"]
            }
        },
        "required":["id","status"]
    })
}

fn schema_set_priority() -> Value {
    json!({
        "type":"object",
        "properties": {
            "id": {"type":"string"},
            "priority": {"type":"string","enum":["p0","p1","p2","p3"]}
        },
        "required":["id","priority"]
    })
}

fn schema_amend_plan_task() -> Value {
    json!({
        "type":"object",
        "properties": {
            "plan_id": {"type":"string"},
            "task_id": {"type":"string"},
            "patch": {
                "type":"object",
                "description":"Sparse patch of plan-owned fields only.",
                "properties": {
                    "title": {"type":"string"},
                    "description": {"type":"string"},
                    "project_id": {
                        "description":"Project id to set, or null to clear.",
                        "anyOf": [{"type":"string"}, {"type":"null"}]
                    }
                }
            }
        },
        "required":["plan_id","task_id","patch"]
    })
}

fn schema_move_project() -> Value {
    json!({
        "type":"object",
        "properties": {
            "id": {"type":"string", "description":"Task id to move."},
            "project_id": {"type":"string", "description":"Destination project id."},
            "scope": {"type":"string", "description":"Destination daruma scope (repo folder name)."},
            "project_scope": {"type":"string", "description":"Destination daruma scope, alias-safe form."},
            "remote_url": {"type":"string"},
            "scope_path": {"type":"string", "description":"Path resolved to the destination daruma scope."}
        },
        "required":["id"]
    })
}

fn schema_split() -> Value {
    json!({
        "type":"object",
        "properties": {
            "parent": {"type":"string"},
            "subtasks": {"type":"array","items":{"type":"object"}}
        },
        "required":["parent","subtasks"]
    })
}

fn schema_bulk_set_status() -> Value {
    json!({
        "type":"object",
        "properties": {
            "ids": {
                "type":"array",
                "items":{"type":"string"},
                "minItems":1,
                "maxItems":50
            },
            "status": {
                "type":"string",
                "enum":["inbox","todo","in_progress","in_review","done","cancelled"]
            }
        },
        "required":["ids","status"]
    })
}

fn schema_bulk_attach_to_plan() -> Value {
    json!({
        "type":"object",
        "properties": {
            "plan_id": {"type":"string"},
            "ids": {
                "type":"array",
                "items":{"type":"string"},
                "minItems":1,
                "maxItems":50,
                "description":"Task ids to attach. Aliased as `task_ids` for backward symmetry."
            }
        },
        "required":["plan_id","ids"]
    })
}

/// §3.8.13: per-tool `use_research_provider` flag. Currently silently
/// ignored by the server (single provider); kept in the public schema
/// so callers can author against the final shape ahead of §3.8.9.
fn use_research_provider_property() -> Value {
    json!({
        "type": "boolean",
        "description": "Opt into a future research-capable provider for this call. Currently a no-op (single provider); accepted for forward-compat with §3.8.9."
    })
}

fn schema_ai_analyze_complexity() -> Value {
    json!({
        "type":"object",
        "properties": {
            "plan_id": {
                "type":"string",
                "description":"Plan whose tasks should be scored. Every task in the plan is included in one batch LLM call."
            },
            "use_research_provider": use_research_provider_property(),
        },
        "required":["plan_id"]
    })
}

fn schema_comment() -> Value {
    json!({
        "type":"object",
        "properties": {
            "task_id": {"type":"string"},
            "body": {"type":"string"},
            "client_command_id": {"type":"string","format":"uuid"},
            // §3.8.8: optional semantic classification. Canonical form is
            // snake_case; the server is lenient about case.
            "kind": {
                "type":"string",
                "enum":["intent","progress","outcome","blocker","research"]
            }
        },
        "required":["task_id","body"]
    })
}

fn schema_inbox_pull() -> Value {
    json!({
        "type":"object",
        "properties": {
            "agent_id": {"type":"string"},
            "long_poll_secs": {"type":"integer","minimum":0,"maximum":60},
            "max": {"type":"integer","minimum":1,"maximum":1000}
        },
        "required":["agent_id"]
    })
}

fn schema_subscribe_project() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {"type":"string"},
            "since_seq": {"type":"integer","minimum":0},
            "limit": {"type":"integer","minimum":1,"maximum":1000}
        }
    })
}

fn schema_list() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {
                "type":"string",
                "description": "Project id, `inbox`, or `all`; omit to infer from the repo."
            },
            "scope": {
                "type":"string",
                "description":"Repo scope"
            },
            "project_scope": {
                "type":"string",
                "description":"Repo scope (alias-safe)"
            },
            "remote_url": {"type":"string"},
            "scope_path": {
                "type":"string",
                "description":"Path; nearest configured scope applies."
            },
            "status": {
                "type":"string",
                "description": "See tool description. Ask before `all`."
            },
            "limit": {
                "type":"integer",
                "minimum":1,
                "maximum":500,
                "default":10
            },
            "cursor": {
                "type":"string",
                "description":"next_cursor; no auto-fetch."
            },
            "view": {
                "type":"string",
                "enum":["summary","detail"],
                "default":"summary",
                "description":"detail = full task rows."
            }
        }
    })
}

fn schema_search() -> Value {
    json!({
        "type":"object",
        "properties": {
            "root_task_id": {"type":"string"},
            "query": {"type":"string"},
            "scope": {
                "type":"string",
                "description":"Comma-separated subset of `tasks`, `comments`, `plans`. Omit for all."
            },
            "project_id": {
                "type":"string",
                "description":"Project id or `all`; omit to infer from the repo."
            },
            "project_scope": {
                "type":"string",
                "description":"Repo scope name (not `scope`, which filters domains)."
            },
            "remote_url": {"type":"string"},
            "scope_path": {
                "type":"string",
                "description":"Path; nearest configured scope applies."
            },
            "limit": {
                "type":"integer",
                "minimum":1,
                "maximum":500,
                "default":10
            },
            "cursor": {
                "type":"string",
                "description":"next_cursor; no auto-fetch."
            },
            "view": {
                "type":"string",
                "enum":["summary","detail"],
                "default":"summary",
                "description":"Compact summaries or full search hits."
            }
        },
        "required":["query"]
    })
}

fn schema_lesson_recall() -> Value {
    json!({
        "type":"object",
        "properties": {
            "query": {
                "type":"string",
                "description":"Optional text immediately after the `lesson:` comment prefix."
            },
            "project_id": {
                "type":"string",
                "description":"Project id, or `all` for every project. Omitted uses the resolved repo project when unambiguous."
            },
            "project_scope": {
                "type":"string",
                "description":"Repo scope (alias-safe)"
            },
            "remote_url": {"type":"string"},
            "scope_path": {
                "type":"string",
                "description":"Path; nearest configured scope applies."
            },
            "limit": {
                "type":"integer",
                "minimum":1,
                "maximum":100,
                "default":20
            }
        }
    })
}

fn schema_project_create() -> Value {
    json!({
        "type":"object",
        "properties": {
            "title": {"type":"string"},
            "description": {"type":"string"}
        },
        "required":["title"]
    })
}

fn schema_project_delete() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {
                "type": "string",
                "description": "Project id to delete."
            },
            "confirm": {
                "type": "string",
                "description": "Must match the project's exact title (case-sensitive). Required on the second call."
            },
            "confirm_token": {
                "type": "string",
                "description": "One-time token issued by the first call. Required on the second call."
            }
        },
        "required": ["id"]
    })
}

fn schema_project_use() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {
                "type": ["string", "null"],
                "description": "Project id; null clears the selected scope."
            },
            "remote_url": {"type":"string"},
            "scope_path": {
                "type": "string",
                "description": "Workspace/repo path; relative to DARUMA_WORKSPACE or CWD."
            }
        },
        "required":["project_id"]
    })
}

fn urlencode(raw: &str) -> String {
    // Tiny percent-encoder — adequate for our id alphabet (UUIDs, prefixed
    // hex, the literal `inbox`/`all`). Avoids pulling in a full url crate.
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Default page of `daruma_events_since`. The REST `/v1/events` keeps its own
/// default for device sync; only the agent-facing tool is kept small, since a
/// 100-event page was the p95 oversized result in usage audits.
const EVENTS_SINCE_DEFAULT_LIMIT: u64 = 25;

fn events_since_path(args: &Map<String, Value>) -> String {
    let since = args.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(EVENTS_SINCE_DEFAULT_LIMIT);
    format!("/v1/events?since={since}&limit={limit}")
}

fn schema_events_since() -> Value {
    json!({
        "type":"object",
        "properties": {
            "seq":   {"type":"integer","minimum":0},
            "limit": {"type":"integer","minimum":1,"maximum":1000,"default":EVENTS_SINCE_DEFAULT_LIMIT}
        }
    })
}

// ── Plan schemas (W3.2) ──────────────────────────────────────────────────────

fn schema_plan_create() -> Value {
    json!({
        "type":"object",
        "properties": {
            "title":            {"type":"string"},
            "project_id":       {"type":"string"},
            "description":      {"type":"string"},
            "goal":             {"type":"string"},
            "parent_plan_id":   {"type":"string"},
            "success_criteria": {"type":"array","items":{"type":"string"}},
            "source_brief":     {"type":"string"},
            "source":           {"type":"object","description":"{ref, label, upstream[]}"},
            "git_context":      {"type":"object"}
        },
        "required":["title","project_id"]
    })
}

fn schema_plan_update() -> Value {
    json!({
        "type":"object",
        "properties": {
            "id": {"type":"string"},
            "patch": {
                "type":"object",
                "properties": {
                    "title":            {"type":"string"},
                    "description":      {"type":"string"},
                    "goal":             {"type":"string"},
                    "success_criteria": {"type":"array","items":{"type":"string"}},
                    "parent_plan_id": {
                        "type": ["string", "null"],
                        "description": "Set parent plan id; null to unparent (drop to root); omit to keep current."
                    }
                }
            }
        },
        "required":["id","patch"]
    })
}

fn schema_plan_set_status() -> Value {
    json!({
        "type":"object",
        "properties": {
            "plan_id": {"type":"string"},
            "status":  {"type":"string","enum":["draft","active","completed","abandoned"]},
            "force": {
                "type":"boolean",
                "description":"With override_reason, bypass an overridable plan.before_approve rule; alone does nothing."
            },
            "override_reason": {
                "type":"string",
                "description":"With `force`: why an overridable rule is bypassed; blank/non-overridable blocks the call. Prefer daruma_evidence_submit."
            }
        },
        "required":["plan_id","status"]
    })
}

fn schema_plan_get() -> Value {
    json!({
        "type":"object",
        "properties": {
            "root_task_id": {"type":"string"},
            "id": {"type":"string"},
            "view": {
                "type":"string",
                "enum":["progress","detail","tasks"],
                "default":"progress",
                "description":"progress: counts and top 5 tasks; detail: full plan (root_task_id for linked reads); tasks: ordered members and blockers."
            },
            "max_tokens": {
                "type":"integer",
                "minimum": 1,
                "description":"Token budget for detail; trims prose, adds `truncation`; never trims id/status/priority. Omit for the full object."
            },
            "dedup": {
                "type":"boolean",
                "default": false,
                "description":"Session dedup for detail; a hit returns `unchanged` with `ref`; re-read without `dedup` for the full object."
            }
        },
        "required":["id"]
    })
}

fn schema_plan_list() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {
                "type":"string",
                "description":"Project id or `all`; omit to infer from the repo."
            },
            "scope": {
                "type":"string",
                "description":"Repo scope"
            },
            "project_scope": {
                "type":"string",
                "description":"Repo scope (alias-safe)"
            },
            "remote_url": {"type":"string"},
            "scope_path": {
                "type":"string",
                "description":"Path; nearest configured scope applies."
            },
            "status": {
                "type":"string",
                "description": "See tool description. Ask before `all`."
            },
            "limit": {
                "type":"integer",
                "minimum":1,
                "maximum":500,
                "default":10
            },
            "cursor": {
                "type":"string",
                "description":"next_cursor; no auto-fetch."
            },
            "view": {
                "type":"string",
                "enum":["summary","detail"],
                "default":"summary",
                "description":"summary: id/title/status/project; detail: full plan rows."
            },
            "sort": {
                "type":"string",
                "enum":["created","updated"],
                "description":"updated: newest first."
            },
            "source": {"type":"string","description":"Source URI anywhere in the chain."},
            "channel": {"type":"string","description":"Scheme of the nearest source."}
        }
    })
}

fn schema_plan_add_task() -> Value {
    json!({
        "type":"object",
        "properties": {
            "plan_id":  {"type":"string"},
            "task_id":  {"type":"string"},
            "position": {"type":"integer","minimum":0},
            "depends_on": {"type":"array","items":{"type":"string"}}
        },
        "required":["plan_id","task_id"]
    })
}

fn schema_plan_task_ref() -> Value {
    json!({
        "type":"object",
        "properties": {
            "plan_id": {"type":"string"},
            "task_id": {"type":"string"}
        },
        "required":["plan_id","task_id"]
    })
}

fn schema_plan_reorder() -> Value {
    json!({
        "type":"object",
        "properties": {
            "plan_id": {"type":"string"},
            "order":   {"type":"array","items":{"type":"string"}}
        },
        "required":["plan_id","order"]
    })
}

fn schema_plan_next_task() -> Value {
    json!({
        "type":"object",
        "properties": {
            "id":             {"type":"string","description":"Plan id"},
            "run_id":         {"type":"string","description":"Run UUID; omit for a server-generated id."},
            "claim_ttl_secs": {"type":"integer","minimum":0}
        },
        "required":["id"]
    })
}

fn schema_plan_progress() -> Value {
    json!({
        "type":"object",
        "properties": {
            "plan_id": {"type":"string", "description":"Plan id"},
            "session_id": {"type":"string"}
        },
        "required":["plan_id"]
    })
}

fn schema_plan_drain_next() -> Value {
    json!({
        "type":"object",
        "properties": {
            "plan_id": {"type":"string","description":"Plan id"},
            "run_id": {"type":"string","format":"uuid","description":"Run UUID; omit for a server-generated id."},
            "claim_ttl_secs": {"type":"integer","minimum":1,"description":"Claim TTL seconds; default 300."},
            "expected_task_id": {"type":"string"},
            "session_id": {"type":"string"}
        },
        "required":["plan_id"]
    })
}

fn schema_can_start() -> Value {
    json!({
        "type":"object",
        "properties": {
            "task_id": {"type":"string","description":"Task checked for blockers and lifecycle rules."},
            "session_id": {"type":"string"}
        },
        "required":["task_id"]
    })
}

fn schema_expected_version() -> Value {
    json!({"type":"string","description":"Pinned version the caller expects; resolution becomes stale when the current version differs"})
}

fn schema_workspacegraph_context() -> Value {
    json!({
        "type":"object",
        "properties": {
            "node_id": {"type":"string","description":"Graph node id (e.g. `task:<uuid>`, `plan:<uuid>`)"},
            "view": {"type":"string","enum":["detail","summary","linked"]},
            "cursor": {"type":"string"},
            "expected_version": schema_expected_version(),
            "budget": {"type":"integer","minimum":1024,"maximum":65536,"default":8192},
            "limit": {"type":"integer","minimum":1,"maximum":100,"default":20}
        },
        "required":["node_id"]
    })
}

fn schema_workspacegraph_related() -> Value {
    json!({
        "type":"object",
        "properties": {
            "node_id": {"type":"string","description":"Graph node id to expand from"},
            "depth": {"type":"integer","minimum":1,"maximum":5,"default":2},
            "limit": {"type":"integer","minimum":1,"maximum":100,"default":20}
        },
        "required":["node_id"]
    })
}

fn schema_workspacegraph_search() -> Value {
    json!({
        "type":"object",
        "properties": {
            "query": {"type":"string"},
            "project_id": {
                "type":"string",
                "description":"Project id, or `all` for every project. Omitted uses the resolved repo project when unambiguous."
            },
            "scope": {
                "type":"string",
                "description":"Repo scope"
            },
            "project_scope": {
                "type":"string",
                "description":"Repo scope (alias-safe)"
            },
            "remote_url": {"type":"string"},
            "scope_path": {
                "type":"string",
                "description":"Path; nearest configured scope applies."
            },
            "limit": {"type":"integer","minimum":1,"maximum":100,"default":20}
        },
        "required":["query"]
    })
}

fn schema_workspacegraph_impact() -> Value {
    json!({
        "type":"object",
        "properties": {
            "node_id": {"type":"string","description":"Graph node id to analyze downstream impact from"},
            "limit": {"type":"integer","minimum":1,"maximum":100,"default":20}
        },
        "required":["node_id"]
    })
}

// ── Run schemas (W3.2) ───────────────────────────────────────────────────────

/// Non-empty `agent_id` argument, if the caller passed one.
fn optional_agent_id(args: &Map<String, Value>) -> Option<String> {
    args.get("agent_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn schema_run_start() -> Value {
    json!({
        "type":"object",
        "properties": {
            "plan_id":       {"type":"string"},
            "agent_id":      {"type":"string"},
            "parent_run_id": {"type":"string"}
        },
        "required":["plan_id"]
    })
}

fn schema_run_step() -> Value {
    json!({
        "type":"object",
        "properties": {
            "run_id":  {"type":"string"},
            "task_id": {"type":"string"}
        },
        "required":["run_id","task_id"]
    })
}

fn schema_run_finish_step() -> Value {
    json!({
        "type":"object",
        "properties": {
            "run_id":  {"type":"string"},
            "task_id": {"type":"string"},
            "outcome": {
                "type":"object",
                "properties": {
                    "kind": {
                        "type":"string",
                        "enum":["done","skipped","failed","superseded"]
                    },
                    "stage": {"type":"string"},
                    "attempt": {"type":"integer","minimum":1,"maximum":4294967295u64},
                    "cost_metrics": {"type":"object","properties":{"calls_reserved":{"type":"integer","minimum":0,"maximum":4294967295u64}},"required":["calls_reserved"]},
                    "error_code": {"enum":["timeout","auth","balance","parse","llm","unavailable","budget","unknown_outcome"]},
                    "reason": {
                        "type":"string",
                        "description":"Required with kind=failed: the first line of the real error (build/test/tool output), not a paraphrase — repeated identical reasons are how the server detects a stuck loop."
                    }
                },
                "required":["kind"]
            }
        },
        "required":["run_id","task_id","outcome"]
    })
}

fn schema_run_abort() -> Value {
    json!({
        "type":"object",
        "properties": {
            "run_id": {"type":"string"},
            "reason": {"type":"string"}
        },
        "required":["run_id"]
    })
}

// ── Run-note schemas (§3.8.2) ────────────────────────────────────────────────

fn schema_run_note_append() -> Value {
    json!({
        "type":"object",
        "properties": {
            "run_id": {"type":"string"},
            "body":   {"type":"string","maxLength":4096,"minLength":1}
        },
        "required":["run_id","body"]
    })
}

fn schema_run_log() -> Value {
    json!({
        "type":"object",
        "properties": {
            "run_id": {"type":"string"},
            "level": {
                "type":"string",
                "enum":["debug","info","warn","error"],
                "default":"info"
            },
            "body": {"type":"string","maxLength":4096,"minLength":1}
        },
        "required":["run_id","body"]
    })
}

fn schema_run_notes_list() -> Value {
    json!({
        "type":"object",
        "properties": {
            "run_id": {"type":"string"},
            "limit":  {"type":"integer","minimum":1,"maximum":500},
            "after":  {"type":"string","description":"Cursor: id of last note from previous page"}
        },
        "required":["run_id"]
    })
}

// ── Claim schemas (W3.2) ─────────────────────────────────────────────────────

fn schema_claim() -> Value {
    json!({
        "type":"object",
        "properties": {
            "agent_id": {"type":"string","format":"uuid","description":"Default: token's agent."},
            "task_id":  {"type":"string"},
            "ttl_secs": {"type":"integer","minimum":1,"maximum":86400},
            "session_id": {"type":"string"}
        },
        "required":["task_id"]
    })
}

fn schema_release() -> Value {
    json!({
        "type":"object",
        "properties": {
            "agent_id": {"type":"string","format":"uuid","description":"Default: token's agent."},
            "task_id":  {"type":"string"},
            "claim_id": {"type":"string"}
        },
        "required":["task_id"]
    })
}

// ── Work-lease schemas (parallel-agent file coordination) ───────────────────

fn schema_work_unit_create() -> Value {
    json!({
        "type":"object",
        "properties": {
            "task_id": {"type":"string"},
            "title": {"type":"string"},
            "description": {"type":"string"},
            "stage_plan_id": {"type":"string","description":"Optional stage (plan with parent_plan_id)."},
            "priority": {"type":"string","enum":["p0","p1","p2","p3"]},
            "capability_tags": {"type":"array","items":{"type":"string"}},
            "artifact_refs": {"type":"array","items":{"type":"string"},"description":"Resource URIs leased exclusively on claim."},
            "acceptance": {"type":"array","items":{"type":"string"}}
        },
        "required":["task_id","title"]
    })
}

fn schema_work_unit_drain() -> Value {
    json!({
        "type":"object",
        "properties": {
            "task_id": {"type":"string"},
            "ttl_secs": {"type":"integer","minimum":1,"maximum":86400,"description":"Claim + lease TTL (default 300)."}
        },
        "required":["task_id"]
    })
}

fn schema_work_unit_complete() -> Value {
    json!({
        "type":"object",
        "properties": {
            "id": {"type":"string"},
            "outcome": {"type":"string"},
            "produced_artifacts": {"type":"array","items":{"type":"string"}},
            "next_suggested_units": {"type":"array","items":{"type":"string"},"description":"Follow-up unit ids the completer suggests dispatching next (advisory)."}
        },
        "required":["id"]
    })
}

fn schema_handoff_request() -> Value {
    json!({
        "type":"object",
        "properties": {
            "from_work_unit_id": {"type":"string","description":"The producing unit handing work over."},
            "to_work_unit_id":   {"type":"string","description":"The consuming unit gated on this handoff."},
            "required_artifact_ids": {"type":"array","items":{"type":"string"},"description":"Artifact URIs the consumer needs."},
            "required_state": {"type":"string","enum":["draft","reviewed","approved","implemented","verified"],"description":"State the artifacts must reach (advisory until the artifact-registry integration)."},
            "checklist": {"type":"array","items":{"type":"string"},"description":"Acceptance checklist shown to the accepting side."}
        },
        "required":["from_work_unit_id","to_work_unit_id"]
    })
}

fn schema_handoff_respond() -> Value {
    json!({
        "type":"object",
        "properties": {
            "handoff_id": {"type":"string"},
            "decision":   {"type":"string","enum":["accept","reject"]},
            "notes":      {"type":"string","description":"Optional acceptance notes."},
            "reason":     {"type":"string","description":"Required when rejecting."},
            "required_changes": {"type":"array","items":{"type":"string"},"description":"Changes required before a re-request (reject only)."}
        },
        "required":["handoff_id","decision"]
    })
}

fn schema_source_extend() -> Value {
    let node = json!({
        "type":"object",
        "properties": {
            "ref": {"type":"string","description":"URI; omit for a server-issued note:<id>."},
            "label": {"type":"string","description":"Human name; required without ref."},
            "occurred_at": {"type":"string","description":"RFC 3339 or YYYY-MM-DD."},
            "note": {"type":"string"}
        }
    });
    json!({
        "type":"object",
        "properties": {
            "plan_id": {"type":"string"},
            "ref": {"type":"string","description":"Top node of an existing chain."},
            "source": node.clone(),
            "upstream": {"type":"array","items": node,"description":"Nodes above, nearest first."}
        }
    })
}

fn schema_project_settings_update() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {"type":"string"},
            "interview": {"type":"boolean","description":"Auto-append agent activity to the Interview document."},
            "human_log": {"type":"boolean","description":"Auto-append human milestones to the Human Log document."},
            "intake_source": {"anyOf":[{"type":"object"},{"type":"null"}],"description":"Plan-source policy {mode: off|warn|enforce, default_ref, derive:[{from:\"branch\",pattern,ref}], channels:[{scheme,pattern,label,note_required}]}; null removes."},
            "audit": {"anyOf":[{"type":"object"},{"type":"null"}],"description":"Audit thresholds, replaced whole (keys absent from the object fall back to defaults), e.g. {usage_p95_bytes:32768, usage_retention:{...}}; null removes. Keys: docs/audit-checks-catalog.md §7."}
        },
        "required":["project_id"]
    })
}

fn schema_artifact_register() -> Value {
    json!({
        "type": "object",
        "properties": {
            "uri":         {"type":"string","description":"Canonical resource URI — artifact://, file://, contract://, or env://."},
            "title":       {"type":"string","description":"Short human-readable name."},
            "description": {"type":"string","description":"Optional longer description."},
            "task_id":     {"type":"string","description":"Task that produces this artifact (creates a Produces edge)."},
            "project_id":  {"type":"string","description":"Project scope (creates a Contains edge)."}
        },
        "required": ["uri","title"]
    })
}

fn schema_artifact_update() -> Value {
    json!({
        "type": "object",
        "properties": {
            "artifact_id": {"type":"string","description":"Artifact id."},
            "title":       {"type":"string","description":"New non-empty title."},
            "description": {"type":"string","description":"New description; pass an empty string to clear it."}
        },
        "required": ["artifact_id"]
    })
}

fn schema_artifact_commit_write() -> Value {
    json!({
        "type": "object",
        "properties": {
            "artifact_id":  {"type":"string","description":"Artifact id."},
            "fencing_token": {"type":"integer","description":"Current live lease fencing token for the artifact URI."},
            "version":       {"type":"string","description":"Optional committed version."}
        },
        "required": ["artifact_id", "fencing_token"]
    })
}

fn schema_artifact_relation() -> Value {
    json!({
        "type": "object",
        "properties": {
            "from": {"type":"string","description":"Source artifact id."},
            "to":   {"type":"string","description":"Target artifact id."},
            "kind": {
                "type":"string",
                "enum":["depends_on","implements","tests","documents","supersedes","conflicts_with"]
            }
        },
        "required": ["from", "to", "kind"]
    })
}

fn schema_artifact_list() -> Value {
    json!({
        "type": "object",
        "properties": {
            "metadata_only":{"type":"boolean"},
            "project_id": {"type":"string","description":"Scope to a project."},
            "task_id":    {"type":"string","description":"Scope to a task."},
            "status":     {
                "type":"string",
                "enum":["pending","active","committed","deprecated"],
                "description":"Filter by lifecycle status."
            },
            "include_superseded": {"type":"boolean","default":false,"description":"Include deprecated records."}
        }
    })
}

fn schema_artifact_deprecate() -> Value {
    json!({
        "type": "object",
        "properties": {
            "artifact_id": {"type":"string","description":"Artifact id."},
            "reason":      {"type":"string","description":"Why it is retired; optional when a supersedes relation exists."}
        },
        "required": ["artifact_id"]
    })
}

fn schema_role_artifact_propose() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id":    {"type":"string","description":"Task the result belongs to."},
            "role":       {"type":"string","description":"Workflow role that produced it: draft, scout, builder, reviewer, research, …  [A-Za-z0-9_.-]."},
            "kind":       {"type":"string","description":"Result kind, e.g. patch, review, plan, findings. [A-Za-z0-9_.-]."},
            "payload":    {"description":"Structured result (any JSON). Draft patches use context anchors, not line numbers (ADR-0011 п.6)."},
            "title":      {"type":"string","description":"Optional title; defaults to `<role> <kind> #<generation>`."},
            "supersedes": {"type":"string","description":"Id of an earlier proposed artifact of the same (task, role, kind) to mark superseded."}
        },
        "required": ["task_id","role","kind"]
    })
}

fn schema_role_artifact_set_status() -> Value {
    json!({
        "type": "object",
        "properties": {
            "artifact_id": {"type":"string","description":"Role artifact id."},
            "status":      {"type":"string","enum":["applied","rejected","superseded"],"description":"New role status; only a proposed artifact can move."}
        },
        "required": ["artifact_id","status"]
    })
}

fn schema_role_artifact_apply_patch() -> Value {
    json!({
        "type": "object",
        "properties": {
            "artifact_id": {"type":"string","description":"Proposed role artifact with kind=patch."},
            "path":        {"type":"string","description":"File being changed; must equal the patch's path."},
            "content":     {"type":"string","description":"Current file content, read right before applying (may be empty)."},
            "dry_run":     {"type":"boolean","description":"Only revalidate; keep the artifact proposed."}
        },
        "required": ["artifact_id","path","content"]
    })
}

fn schema_role_artifact_list() -> Value {
    json!({
        "type": "object",
        "properties": {
            "metadata_only":{"type":"boolean"},
            "task_id": {"type":"string","description":"Task whose role artifacts to list."},
            "role":    {"type":"string","description":"Filter by role."},
            "kind":    {"type":"string","description":"Filter by kind."},
            "status":  {"type":"string","enum":["proposed","superseded","applied","rejected"],"description":"Filter by role status."}
        },
        "required": ["task_id"]
    })
}

fn schema_artifact_impact() -> Value {
    json!({
        "type": "object",
        "properties": {
            "artifact_id": {"type":"string","description":"Artifact id to analyze downstream dependents from."},
            "limit":       {"type":"integer","minimum":1,"maximum":100,"default":20}
        },
        "required": ["artifact_id"]
    })
}

fn schema_workspace_resolve() -> Value {
    json!({
        "type":"object",
        "properties": {
            "scope_path": {"type":"string","description":"Filesystem root to resolve (defaults to this session's workspace key). Relative paths resolve from the workspace key."},
            "create": {"type":"boolean","description":"Create-and-bind a logical workspace + default project for an unknown root (default true)."},
            "workspace_id": {"type":"string","description":"Bind the root into this existing workspace instead of deriving one from the folder name."}
        }
    })
}

fn schema_project_move_workspace() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {"type":"string"},
            "workspace_id": {"type":"string","description":"Destination logical workspace id."},
            "root_path": {"type":"string","description":"Optional filesystem root to bind to the project."}
        },
        "required":["project_id","workspace_id"]
    })
}

fn schema_reserve_files() -> Value {
    json!({
        "type":"object",
        "properties": {
            "agent_id":   {"type":"string"},
            "task_id":    {"type":"string"},
            "project_id": {"type":"string", "description":"Scope leases to a project so identical paths in different repos don't collide."},
            "paths":      {
                "type":"array",
                "items": {"type":"string"},
                "description":"Repo-relative path globs to reserve (dirs or files; `*` matches one segment, `**` matches the rest)."
            },
            "targets":    {
                "type":"array",
                "items": {"type":"string"},
                "description":"Resource URIs to reserve: file://<glob>, artifact://<kind>/<name>, contract://<name>[@version], env://<name>. Merged with `paths`."
            },
            "mode":       {
                "type":"string",
                "enum":["exclusive","shared_read","review","intent"],
                "description":"Lease mode (default exclusive). shared_read/review coexist; intent is advisory and never blocks."
            },
            "ttl_secs":   {"type":"integer","minimum":1,"maximum":86400,"description":"Lease lifetime in seconds (default 300). Re-call to refresh."}
        },
        "required":["agent_id","task_id"]
    })
}

fn schema_release_files() -> Value {
    json!({
        "type":"object",
        "properties": {
            "agent_id": {"type":"string"},
            "task_id":  {"type":"string"}
        },
        "required":["agent_id","task_id"]
    })
}

fn schema_active_work() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {"type":"string", "description":"Optional project scope; omit to list leases across all projects."}
        }
    })
}

fn schema_ready() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {"type":"string", "description":"Project to list the ready pool for."},
            "session_id": {"type":"string"}
        },
        "required":["project_id"]
    })
}

fn schema_ready_drain() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id":     {"type":"string", "description":"Project to claim the next ready task from."},
            "claim_ttl_secs": {"type":"integer","minimum":1,"maximum":86400,"description":"Claim lifetime in seconds (default 300)."}
        },
        "required":["project_id"]
    })
}

fn schema_doctor() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {"type":"string", "description":"Project to reconcile."}
        },
        "required":["project_id"]
    })
}

fn schema_suggest_files() -> Value {
    json!({
        "type":"object",
        "properties": {
            "task_id": {"type":"string", "description":"Task whose title/description is mined for path-like tokens."}
        },
        "required":["task_id"]
    })
}

// ── Session schemas (W3.2 / Linear B.1) ─────────────────────────────────────

fn schema_session_start() -> Value {
    json!({
        "type":"object",
        "properties": {
            "agent_id":        {
                "type":"string",
                "description":"Defaults to daruma_workspace_info.mcp_agent_id (the token-bound identity), so session_list finds the session without passing it."
            },
            "parent_agent_id": {"type":"string"},
            "metadata":        {
                "type":"object",
                "description":"Traceability payload. Recommended keys: client, model, chat_id, transcript_path, workspace_path. Env defaults: DARUMA_CLIENT, DARUMA_MODEL, DARUMA_CHAT_ID, DARUMA_TRANSCRIPT_PATH.",
                "properties": {
                    "client": {"type":"string", "description":"IDE client, e.g. cursor, codex, claude-code"},
                    "model": {"type":"string", "description":"Model display name or id"},
                    "chat_id": {"type":"string", "description":"Opaque conversation id in the client"},
                    "transcript_path": {"type":"string", "description":"Absolute path to chat transcript jsonl if known"},
                    "workspace_path": {"type":"string", "description":"Repo or workspace root"},
                    "git_work_context": {
                        "type":"object",
                        "description":"Client-observed Git snapshot. Local stdio captures omitted context; hosted MCP requires caller-provided values. Null means unknown; this is provenance, not authorization.",
                        "properties": {
                            "repo_root": {"type":["string","null"]},
                            "worktree_path": {"type":"string"},
                            "head_sha": {"type":["string","null"]},
                            "branch_ref": {"type":["string","null"]},
                            "merge_request_id": {"type":["string","null"]},
                            "observed_at": {"type":"string"}
                        }
                    }
                }
            }
        },
        "required":[]
    })
}

fn schema_session_list() -> Value {
    json!({
        "type":"object",
        "properties": {
            "agent_id": {
                "type":"string",
                "description":"Defaults to daruma_workspace_info.mcp_agent_id, the same default as daruma_session_start."
            }
        },
        "required":[]
    })
}

fn schema_session_set_plan() -> Value {
    json!({
        "type":"object",
        "properties": {
            "id": {"type":"string","description":"Session id"},
            "steps": {
                "type":"array",
                "items": {
                    "type":"object",
                    "properties": {
                        "content": {"type":"string"},
                        "status": {"type":"string","enum":["pending","in_progress","done","skipped"]}
                    },
                    "required":["content","status"]
                },
                "maxItems": 100
            }
        },
        "required":["id","steps"]
    })
}

fn schema_session_artifact() -> Value {
    json!({
        "type":"object",
        "properties": {
            "session_id": {"type":"string","description":"Agent session id"},
            "kind": {"type":"string","enum":["file","url","diff"]},
            "ref": {"type":"string","minLength":1,"description":"File path, URL, or diff reference"},
            "metadata": {"type":"object"}
        },
        "required":["session_id","kind","ref"]
    })
}

// ── Relation schemas (§3.2 W3.2) ────────────────────────────────────────────

fn schema_link() -> Value {
    json!({
        "type":"object",
        "properties": {
            "from": {"type":"string","description":"Source task id"},
            "to":   {"type":"string","description":"Target task id"},
            "kind": {
                "type":"string",
                "enum":["blocks","relates_to","duplicates"],
                "description":"Relation kind"
            },
            "client_command_id": {
                "type":"string",
                "description":"Optional idempotency key (UUID)"
            }
        },
        "required":["from","to","kind"]
    })
}

fn schema_unlink() -> Value {
    json!({
        "type":"object",
        "properties": {
            "relation_id": {"type":"string","description":"Relation id to delete"}
        },
        "required":["relation_id"]
    })
}

fn schema_relations() -> Value {
    json!({
        "type":"object",
        "properties": {
            "task_id": {"type":"string","description":"Task id to fetch relations for"}
        },
        "required":["task_id"]
    })
}

// ── Signal schemas (W3.2 / Linear B.5) ──────────────────────────────────────

fn schema_signal_send() -> Value {
    json!({
        "type":"object",
        "properties": {
            "run_id": {"type":"string"},
            "kind": {
                "type":"object",
                "description":"Signal payload — e.g. {\"kind\":\"stop\"} or {\"kind\":\"elicit\",\"prompt\":\"...\",\"choices\":[]}",
                "properties": {
                    "kind": {"type":"string","enum":["stop","elicit","auth_required","intervention_accepted"]}
                },
                "required":["kind"]
            }
        },
        "required":["run_id","kind"]
    })
}

fn schema_signal_respond() -> Value {
    json!({
        "type":"object",
        "properties": {
            "run_id": {"type":"string"},
            "choice": {"type":"string","description":"Human's response to the elicitation prompt"}
        },
        "required":["run_id","choice"]
    })
}

// ── Document schemas (PR1 §7) ────────────────────────────────────────────────

fn schema_doc_create() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id": {"type":"string"},
            "kind":       {"type":"string","enum":["interview","human_log"]},
            "title":      {"type":"string"},
            "content":    {"type":"string","description":"Initial markdown body. Defaults to empty when omitted."},
            "status":     {"type":"string","enum":["draft","active","outdated","archived"],"description":"Initial lifecycle status. Defaults to `active`."},
            "task_id":    {"type":"string","description":"Task this document is an artifact of. Required — a document must be anchored to a task at creation (canon daruma invariant 5: \"живой документ ⇔ живой якорь\")."},
            "trigger_kind": {"type":"string","description":"What triggered the document's creation (free-form, e.g. `before_start_rule`)."},
            "consumer":   {"type":"string","description":"Who/what is expected to consume the document (free-form, e.g. `reviewer`)."}
        },
        "required":["project_id","kind","title","task_id"]
    })
}

fn schema_doc_set_status() -> Value {
    json!({
        "type":"object",
        "properties": {
            "document_id": {"type":"string"},
            "status":      {"type":"string","enum":["draft","active","outdated","archived"]}
        },
        "required":["document_id","status"]
    })
}

fn schema_doc_link_task() -> Value {
    json!({
        "type":"object",
        "properties": {
            "document_id": {"type":"string"},
            "task_id":     {"type":["string","null"],"description":"Task to bind the document to; pass null to unlink. When omitted, a generic `id` beside `document_id` names the task; omit both to unlink."}
        },
        "required":["document_id"]
    })
}

fn schema_doc_append() -> Value {
    json!({
        "type":"object",
        "properties": {
            "document_id": {"type":"string"},
            "content":     {"type":"string","description":"Markdown chunk to append."}
        },
        "required":["document_id","content"]
    })
}

fn schema_doc_replace() -> Value {
    json!({
        "type":"object",
        "properties": {
            "document_id": {"type":"string"},
            "content":     {"type":"string","description":"Full markdown body replacing the existing content."}
        },
        "required":["document_id","content"]
    })
}

fn schema_doc_rename() -> Value {
    json!({
        "type":"object",
        "properties": {
            "document_id": {"type":"string"},
            "title":       {"type":"string"}
        },
        "required":["document_id","title"]
    })
}

fn schema_doc_list() -> Value {
    json!({
        "type":"object",
        "properties": {
            "project_id":       {
                "type":"string",
                "description":"Project id. When omitted, the resolved repo project is used only if unambiguous."
            },
            "scope": {"type":"string", "description":"Repo scope"},
            "project_scope": {"type":"string", "description":"Repo scope (alias-safe)"},
            "remote_url": {"type":"string"},
            "scope_path": {"type":"string", "description":"Path; nearest configured scope applies."},
            "kind":             {"type":"string","enum":["interview","human_log"]},
            "metadata_only":{"type":"boolean"},
            "include_archived": {"type":"boolean","default":false}
        }
    })
}

fn schema_history_entity() -> Value {
    json!({
        "type":"object",
        "properties": {
            "entity_type": {"type":"string","enum":["task","document"]},
            "entity_id":   {"type":"string"},
            "limit":       {"type":"integer","minimum":1,"maximum":200,"default":50}
        },
        "required":["entity_type","entity_id"]
    })
}

fn schema_history_compare() -> Value {
    json!({
        "type":"object",
        "properties": {
            "entity_type": {"type":"string","enum":["task","document"]},
            "entity_id":   {"type":"string"},
            "from":        {"type":"integer","minimum":1},
            "to":          {"type":"integer","minimum":1}
        },
        "required":["entity_type","entity_id","from","to"]
    })
}

fn schema_history_latest() -> Value {
    json!({
        "type":"object",
        "properties": {
            "limit": {"type":"integer","minimum":1,"maximum":200,"default":50}
        }
    })
}

// ── helpers ──────────────────────────────────────────────────────────────────

async fn resolve_project_filter(
    client: &ApiClient,
    args: &Map<String, Value>,
    allow_all: bool,
    allow_null_inbox: bool,
    allow_scope_alias: bool,
) -> anyhow::Result<ProjectFilter> {
    if let Some(value) = args.get("project_id") {
        return match value {
            Value::Null if allow_null_inbox => Ok(ProjectFilter::None),
            Value::Null => anyhow::bail!("`project_id` cannot be null for this tool"),
            Value::String(pid) if pid == "all" && allow_all => Ok(ProjectFilter::All),
            Value::String(pid) if pid == "all" => {
                anyhow::bail!("`project_id: all` is not valid for this tool")
            }
            Value::String(pid) => Ok(ProjectFilter::Project(pid.clone())),
            other => anyhow::bail!("`project_id` must be a string or null, got {other}"),
        };
    }

    if let Some(remote) = args.get("remote_url").filter(|v| !v.is_null()) {
        let remote = remote
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("remote_url must be a string"))?;
        let path = args
            .get("scope_path")
            .map(|v| {
                v.as_str()
                    .ok_or_else(|| anyhow::anyhow!("scope_path must be a string"))
            })
            .transpose()?;
        let view = workspace::ScopeView::fetch(client).await?;
        return Ok(ProjectFilter::Project(
            view.project_for_remote(remote, path)?,
        ));
    }

    // ponytail: one GET /v1/repo-scopes per unscoped call; add a process
    // cache if the extra round-trip ever shows up in latency.
    let view = workspace::ScopeView::fetch_or_empty(client).await;

    if let Some(project_scope) = args.get("project_scope").and_then(|v| v.as_str()) {
        return resolve_named_scope(&view, project_scope);
    }
    if allow_scope_alias {
        if let Some(scope) = args.get("scope").and_then(|v| v.as_str()) {
            return resolve_named_scope(&view, scope);
        }
    }
    if let Some(scope_path) = args.get("scope_path").and_then(|v| v.as_str()) {
        // Resolve once and provision under the same canonical key, or a
        // Windows client would re-provision on every spelling of its path.
        let scope_path = view.resolve_path(scope_path)?;
        if let Some(project_id) = view.project_for_path(&scope_path)? {
            return Ok(ProjectFilter::Project(project_id));
        }
        // Unbound path: lazily provision a project when the server has the
        // feature on (default off → None, and we fall through to the error).
        if let Some(project_id) = client.provision_repo_scope(&scope_path).await {
            return Ok(ProjectFilter::Project(project_id));
        }
        anyhow::bail!("no daruma scope configured for path `{scope_path}`");
    }

    view.inferred_project().map(|p| match p {
        Some(project_id) => ProjectFilter::Project(project_id),
        None => ProjectFilter::None,
    })
}

fn resolve_named_scope(view: &workspace::ScopeView, scope: &str) -> anyhow::Result<ProjectFilter> {
    view.project_for_scope(scope)?
        .map(ProjectFilter::Project)
        .ok_or_else(|| anyhow::anyhow!("unknown daruma scope `{scope}`"))
}

async fn project_selection_response(
    client: &ApiClient,
    tool: &str,
    requested_status: &str,
) -> anyhow::Result<Value> {
    let projects = client.get_json("/v1/projects").await?;
    let projects = projects
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|project| {
                    json!({
                        "id": project.get("id").cloned().unwrap_or(Value::Null),
                        "title": project.get("title").cloned().unwrap_or(Value::Null),
                        "slug": project.get("slug").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut projects = Value::Array(projects);
    mark_possible_duplicates(&mut projects);
    let rows = if tool == "daruma_plan_list" {
        "plan"
    } else {
        "task"
    };
    Ok(json!({
        "needs_project_selection": true,
        "reason": format!("No default Daruma project is resolved for this MCP workspace. To avoid a token-heavy all-project {rows} listing, choose a project first."),
        "requested_status": requested_status,
        "projects": projects,
        // `scope_path` is always absolute: a hosted session has no workspace
        // key to resolve a relative one against, and a parent folder with
        // several bound repos cannot pick the scope by itself — exactly the
        // situations that land here.
        "next_step": format!("Suggested flow: the user picks a project; daruma_project_use binds it with that project_id and the absolute path of the repository root as scope_path. {tool} is then retried with the same status and the same absolute scope_path (or that project_id); later calls pass one of them too, since a hosted or parent-folder session has no default project to fall back on."),
        "next_tool": {
            "name": "daruma_project_use",
            "arguments": {
                "project_id": "<selected_project_id>",
                "scope_path": "<absolute_repo_root_path>"
            }
        }
    }))
}

/// Flags projects that look like one project registered twice. A repo bound
/// again before cloud-side slug adoption landed got a fresh project with a
/// `-1` slug, so its tasks split across two ids and an agent bound to one id
/// silently missed the other half. Grouping is by title with separators and
/// case dropped (`Corporate game` == `corporate-game`) — the same equivalence
/// the gateway applies to `project_slug`, extended to non-ASCII titles.
/// Purely a hint: nothing is merged.
fn mark_possible_duplicates(projects: &mut Value) {
    let Some(items) = projects.as_array_mut() else {
        return;
    };
    let key = |project: &Value| {
        project
            .get("title")
            .and_then(Value::as_str)
            .map(|title| {
                title
                    .chars()
                    .filter(|c| c.is_alphanumeric())
                    .flat_map(char::to_lowercase)
                    .collect::<String>()
            })
            .filter(|key| !key.is_empty())
    };
    let keys: Vec<Option<String>> = items.iter().map(key).collect();
    let refs: Vec<Value> = items
        .iter()
        .map(|project| {
            json!({
                "id": project.get("id").cloned().unwrap_or(Value::Null),
                "slug": project.get("slug").cloned().unwrap_or(Value::Null),
                "title": project.get("title").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    for (i, item) in items.iter_mut().enumerate() {
        let Some(own) = keys[i].as_deref() else {
            continue;
        };
        let others: Vec<Value> = keys
            .iter()
            .enumerate()
            .filter(|(j, other)| *j != i && other.as_deref() == Some(own))
            .map(|(j, _)| refs[j].clone())
            .collect();
        if let (false, Some(obj)) = (others.is_empty(), item.as_object_mut()) {
            obj.insert("possible_duplicates".into(), Value::Array(others));
        }
    }
}

fn view_arg(args: &Map<String, Value>, default: &str, allowed: &[&str]) -> anyhow::Result<String> {
    let view = args
        .get("view")
        .and_then(|v| v.as_str())
        .unwrap_or(default)
        .trim();
    if allowed.contains(&view) {
        Ok(view.to_string())
    } else {
        anyhow::bail!(
            "unknown view: {view:?} (expected one of: {})",
            allowed.join(", ")
        )
    }
}

fn mcp_collection_limit(args: &Map<String, Value>) -> usize {
    match args.get("limit").and_then(Value::as_u64) {
        Some(raw) => usize::try_from(raw)
            .unwrap_or(MCP_MAX_COLLECTION_LIMIT)
            .clamp(1, MCP_MAX_COLLECTION_LIMIT),
        None => MCP_DEFAULT_COLLECTION_LIMIT,
    }
}

fn mcp_page_by_id(value: Value, cursor: Option<&str>, limit: usize) -> Value {
    let Value::Array(rows) = value else {
        return value;
    };
    let total = rows.len();
    let start = match cursor {
        Some(cursor) => rows
            .iter()
            .position(|row| row.get("id").and_then(Value::as_str) == Some(cursor))
            .map(|idx| idx + 1)
            .unwrap_or(total),
        None => 0,
    };
    mcp_page_rows(
        rows,
        start,
        limit,
        |offset, page| {
            page.last()
                .and_then(|row| row.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| Some((offset + page.len()).to_string()))
        },
        total,
    )
}

/// `daruma_plan_list sort=updated`: the server lists plans oldest-created
/// first, so the latest-updated plan can sit past the first page. Ordering
/// before paging lets `limit=1` answer "the most recently updated plan".
fn sort_rows_recently_updated(value: &mut Value) {
    let Value::Array(rows) = value else {
        return;
    };
    let key = |row: &Value| {
        (
            row.get("updated_at")
                .and_then(Value::as_str)
                .map(rfc3339_utc_sort_key)
                .unwrap_or_default(),
            row.get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        )
    };
    rows.sort_by_cached_key(|row| std::cmp::Reverse(key(row)));
}

/// chrono writes 0, 3, 6 or 9 fractional digits (`…:07Z`, `…:07.5Z`), which
/// do not compare as strings: pad the fraction to nanoseconds for UTC values.
fn rfc3339_utc_sort_key(raw: &str) -> String {
    let Some(body) = raw.strip_suffix('Z') else {
        return raw.to_owned();
    };
    let (whole, fraction) = body.split_once('.').unwrap_or((body, ""));
    if whole.len() != 19 || fraction.len() > 9 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return raw.to_owned();
    }
    format!("{whole}.{fraction:0<9}")
}

fn mcp_page_by_offset(value: Value, cursor: Option<&str>, limit: usize) -> Value {
    let Value::Array(rows) = value else {
        return value;
    };
    let total = rows.len();
    let start = cursor
        .and_then(|cursor| cursor.parse::<usize>().ok())
        .unwrap_or(0);
    mcp_page_rows(
        rows,
        start,
        limit,
        |offset, page| Some((offset + page.len()).to_string()),
        total,
    )
}

/// Rough token estimate from a byte count. Real tokenisation varies by model;
/// `bytes / 4` is the usual order-of-magnitude heuristic and is documented as
/// approximate wherever it surfaces (see `docs/mcp/TOKEN-ECONOMY.md`).
const BYTES_PER_TOKEN_ESTIMATE: u64 = 4;

/// Serialized byte length of a JSON value — the same measure the server uses
/// for `result_bytes` telemetry (`serde_json::to_vec(...).len()`).
fn json_bytes(value: &Value) -> u64 {
    serde_json::to_vec(value)
        .map(|b| b.len() as u64)
        .unwrap_or(0)
}

/// A reusable handle describing content that was withheld from a response so
/// the caller can decide whether to hydrate the rest *without* a blind
/// `daruma_get` / `daruma_plan_get`. Shared by list pagination (task B) and
/// single-object bounded excerpts (task C).
#[derive(Debug, Clone, PartialEq, Serialize)]
struct TruncationMarker {
    /// How to hydrate the rest: a pagination cursor for a list, or the object
    /// id for a single-object excerpt.
    pointer: String,
    /// Serialized bytes of the withheld content.
    remaining_bytes: u64,
    /// Rough token estimate for the withheld content (`remaining_bytes / 4`).
    /// Approximate — see `docs/mcp/TOKEN-ECONOMY.md`.
    remaining_tokens_estimate: u64,
    /// One human-readable line summarising what was withheld.
    summary: String,
}

impl TruncationMarker {
    fn new(pointer: impl Into<String>, remaining_bytes: u64, summary: impl Into<String>) -> Self {
        Self {
            pointer: pointer.into(),
            remaining_bytes,
            remaining_tokens_estimate: remaining_bytes / BYTES_PER_TOKEN_ESTIMATE,
            summary: summary.into(),
        }
    }

    /// Marker for a paginated list tail: `remaining_items` more rows are
    /// reachable via `pointer` (a cursor).
    fn for_list_tail(
        pointer: impl Into<String>,
        remaining_items: usize,
        remaining_bytes: u64,
    ) -> Self {
        let pointer = pointer.into();
        let summary = format!(
            "{remaining_items} more item(s) available, ~{remaining_bytes} bytes (~{} tokens); paginate with the cursor",
            remaining_bytes / BYTES_PER_TOKEN_ESTIMATE
        );
        Self::new(pointer, remaining_bytes, summary)
    }

    /// Marker for a single-object excerpt: prose was trimmed to fit a token
    /// budget; re-read `pointer` (the object id) without a budget for the
    /// full object.
    fn for_object_excerpt(pointer: impl Into<String>, remaining_bytes: u64, what: &str) -> Self {
        let pointer = pointer.into();
        let summary = format!(
            "{what} trimmed to fit token budget, ~{remaining_bytes} bytes (~{} tokens) withheld; re-read id {pointer} without `max_tokens` for the full object",
            remaining_bytes / BYTES_PER_TOKEN_ESTIMATE
        );
        Self::new(pointer, remaining_bytes, summary)
    }

    fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Prose fields eligible for trimming in a bounded excerpt. Disjoint from
/// [`PROTECTED_SUMMARY_FIELDS`] by construction — protected structural handles
/// are never listed here, so they are never trimmed.
const PROSE_FIELDS: &[&str] = &[
    "description",
    "content",
    "body",
    "snippet",
    "goal",
    "text",
    "note",
    "notes",
];

/// Room reserved in the byte budget for the appended [`TruncationMarker`], so
/// the final serialized excerpt (content + marker) still fits the budget.
const EXCERPT_MARKER_RESERVE_BYTES: u64 = 320;

/// The `… [truncated]` sentinel appended to a shortened prose string.
const PROSE_ELLIPSIS: &str = "… [truncated]";

/// Bound a single object to a byte budget by trimming its prose fields, and
/// mark what was withheld with a [`TruncationMarker`] (task B form).
///
/// Full reads are unchanged: this is only invoked when the caller passes an
/// explicit `max_tokens`. Protected fields (task A) are never trimmed; only
/// [`PROSE_FIELDS`] are shortened, longest first, until the object fits.
///
/// Edge case — if the protected/structural bytes alone exceed the budget
/// (nothing trimmable), the full object is returned **unmarked and over
/// budget**: protected fields win, and there is no truncation to mark. Budget
/// is therefore best-effort. See `docs/mcp/TOKEN-ECONOMY.md`.
///
/// Also returns whether content was actually withheld (`true` exactly when the
/// `truncation` marker was attached) — session dedup must not record an excerpt.
fn bounded_excerpt_flagged(
    mut value: Value,
    budget_bytes: u64,
    pointer: &str,
    what: &str,
) -> (Value, bool) {
    let full = json_bytes(&value);
    if full <= budget_bytes {
        return (value, false);
    }
    // Leave room for the marker we will append so the final response fits.
    let content_budget = budget_bytes.saturating_sub(EXCERPT_MARKER_RESERVE_BYTES);
    loop {
        let current = json_bytes(&value);
        if current <= content_budget {
            break;
        }
        let overshoot = current - content_budget;
        let trimmed = match longest_prose_mut(&mut value) {
            Some(s) => shrink_prose(s, overshoot),
            None => false,
        };
        if !trimmed {
            break;
        }
    }
    let excerpt = json_bytes(&value);
    if excerpt >= full {
        // Nothing could be trimmed — no truncation to mark.
        return (value, false);
    }
    let remaining = full - excerpt;
    let marker = TruncationMarker::for_object_excerpt(pointer, remaining, what).to_value();
    if let Value::Object(map) = &mut value {
        map.insert("truncation".to_string(), marker);
    }
    (value, true)
}

/// [`bounded_excerpt_flagged`] without the flag.
#[cfg(test)]
fn bounded_excerpt(value: Value, budget_bytes: u64, pointer: &str, what: &str) -> Value {
    bounded_excerpt_flagged(value, budget_bytes, pointer, what).0
}

/// If the caller passed a positive `max_tokens`, return a bounded excerpt;
/// otherwise return the full object unchanged (legacy behaviour).
fn maybe_bounded(value: Value, args: &Map<String, Value>, pointer: &str, what: &str) -> Value {
    maybe_bounded_flagged(value, args, pointer, what).0
}

/// [`maybe_bounded`] plus whether the emitted response is only an excerpt.
fn maybe_bounded_flagged(
    value: Value,
    args: &Map<String, Value>,
    pointer: &str,
    what: &str,
) -> (Value, bool) {
    match args.get("max_tokens").and_then(Value::as_u64) {
        Some(max_tokens) if max_tokens > 0 => {
            let budget = max_tokens.saturating_mul(BYTES_PER_TOKEN_ESTIMATE);
            bounded_excerpt_flagged(value, budget, pointer, what)
        }
        _ => (value, false),
    }
}

/// Whether the caller opted in to session dedup (task D). Off unless the client
/// explicitly passed `dedup: true`, so existing clients that don't understand
/// the `unchanged`/`ref` contract keep getting full objects.
fn dedup_requested(args: &Map<String, Value>) -> bool {
    args.get("dedup").and_then(Value::as_bool).unwrap_or(false)
}

/// Dedup version of one read: the object's `updated_at` plus a fingerprint of
/// the whole returned payload. `updated_at` alone is not enough — claim CAS
/// does not bump a task's `updated_at`, and a plan's detail carries progress,
/// `latest_activity_at` and `source_chain` that change when a task is added to
/// or moves inside the plan while `plan.updated_at` stays put. Hashing what the
/// caller actually receives makes `unchanged` mean "byte-identical".
fn dedup_version(value: &Value, updated_at: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.to_string().hash(&mut hasher);
    format!("{updated_at}|{:016x}", hasher.finish())
}

/// The object body carrying the protected fields: tasks/documents hold `id`
/// at the top level; the plan-detail response nests the object under `plan`.
fn dedup_body(value: &Value) -> &Value {
    if value.get("id").is_some() {
        value
    } else {
        value.get("plan").unwrap_or(value)
    }
}

/// Compact "unchanged since" marker (task D). Carries the human-readable `ref`
/// (the object id — this codebase's ids already *are* short human ids, no hash),
/// the `since` stamp, and the protected structural fields (`id`/`status`/
/// `priority`) so a client can act without hydrating. To get the full object,
/// re-read `ref` via the same tool WITHOUT `dedup`.
fn unchanged_marker(value: &Value, id: &str, since: &str) -> Value {
    let mut out = Map::new();
    out.insert("unchanged".to_string(), json!(true));
    out.insert("ref".to_string(), json!(id));
    out.insert("since".to_string(), json!(since));
    let body = dedup_body(value);
    for key in ["id", "status", "priority"] {
        if let Some(v) = body.get(key) {
            out.insert(key.to_string(), v.clone());
        }
    }
    Value::Object(out)
}

/// Session dedup entry point (task D). Only engages when the caller opted in
/// with `dedup: true` and the object carries an `updated_at`:
///
/// * cache HIT (same [`dedup_version`] already emitted *in full* this
///   session) → return the compact `unchanged` marker;
/// * cache MISS (new, changed, or previously only excerpted) → emit the normal
///   full/bounded response, and record the stamp only when that response is
///   the complete object. A `max_tokens` excerpt is never recorded: the caller
///   did not receive the full text, so a later read must not claim it did.
///
/// Without opt-in (or without an `updated_at`) this is exactly `maybe_bounded`.
fn maybe_dedup(
    client: &ApiClient,
    value: Value,
    args: &Map<String, Value>,
    id: &str,
    what: &str,
    updated_at: Option<&str>,
) -> Value {
    let stamp = updated_at
        .filter(|_| dedup_requested(args))
        .map(|since| (dedup_version(&value, since), since));
    if let Some((version, _)) = &stamp {
        if let Some(since) = client.dedup_lookup(id, version) {
            return unchanged_marker(&value, id, &since);
        }
    }
    let (out, truncated) = maybe_bounded_flagged(value, args, id, what);
    if let (Some((version, since)), false) = (stamp, truncated) {
        client.dedup_record(id, &version, since);
    }
    out
}

/// Mutable reference to the longest prose-keyed string anywhere in the tree,
/// or `None` if there is no trimmable prose. Strings under non-prose keys
/// (e.g. `title`) are never returned.
fn longest_prose_mut(value: &mut Value) -> Option<&mut String> {
    match value {
        Value::Object(map) => {
            let mut best: Option<&mut String> = None;
            for (key, child) in map.iter_mut() {
                let candidate = if PROSE_FIELDS.contains(&key.as_str()) {
                    match child {
                        Value::String(s) => Some(s),
                        other => longest_prose_mut(other),
                    }
                } else {
                    longest_prose_mut(child)
                };
                best = pick_longer(best, candidate);
            }
            best
        }
        Value::Array(items) => {
            let mut best: Option<&mut String> = None;
            for child in items.iter_mut() {
                best = pick_longer(best, longest_prose_mut(child));
            }
            best
        }
        _ => None,
    }
}

fn pick_longer<'a>(a: Option<&'a mut String>, b: Option<&'a mut String>) -> Option<&'a mut String> {
    match (a, b) {
        (Some(a), Some(b)) => {
            if b.len() > a.len() {
                Some(b)
            } else {
                Some(a)
            }
        }
        (Some(a), None) => Some(a),
        (None, b) => b,
    }
}

/// Shorten a prose string by roughly `shed_bytes`, keeping a char-boundary
/// prefix and appending [`PROSE_ELLIPSIS`]. Returns `false` if the string
/// could not be made shorter (already tiny), so callers can stop.
fn shrink_prose(s: &mut String, shed_bytes: u64) -> bool {
    if s.is_empty() {
        return false;
    }
    let want_keep = (s.len() as u64)
        .saturating_sub(shed_bytes)
        .saturating_sub(PROSE_ELLIPSIS.len() as u64) as usize;
    let mut keep = want_keep.min(s.len());
    while keep > 0 && !s.is_char_boundary(keep) {
        keep -= 1;
    }
    let mut next = s[..keep].to_string();
    next.push_str(PROSE_ELLIPSIS);
    if next.len() >= s.len() {
        // Trimming would not actually shrink the value (or would inflate it).
        return false;
    }
    *s = next;
    true
}

fn mcp_page_rows<F>(
    rows: Vec<Value>,
    start: usize,
    limit: usize,
    next_cursor: F,
    total: usize,
) -> Value
where
    F: Fn(usize, &[Value]) -> Option<String>,
{
    let mut tail = rows.into_iter().skip(start).collect::<Vec<_>>();
    let truncated = tail.len() > limit;
    // Split off the withheld remainder so its size can be measured.
    let rest = if truncated {
        tail.split_off(limit)
    } else {
        Vec::new()
    };
    let page = tail;
    let next_cursor = if truncated {
        next_cursor(start, &page)
    } else {
        None
    };
    let truncation = if truncated {
        let remaining_bytes = json_bytes(&Value::Array(rest.clone()));
        let pointer = next_cursor.clone().unwrap_or_default();
        Some(TruncationMarker::for_list_tail(pointer, rest.len(), remaining_bytes).to_value())
    } else {
        None
    };
    let returned = page.len();
    json!({
        "items": page,
        "next_cursor": next_cursor,
        "has_more": truncated,
        "truncated": truncated,
        "returned": returned,
        "total": total,
        "truncation": truncation,
    })
}

/// No-compress contract (see `docs/mcp/TOKEN-ECONOMY.md`).
///
/// Fields that any `view=summary` / excerpt / truncated response MUST keep
/// intact. These are the short structural handles a caller needs to decide
/// what to hydrate next — short ids, lifecycle status, priority, error
/// signals, and every FK-style reference already used by the per-view
/// allowlists. Only *prose* (`description`, comment `body`, `snippet`, …)
/// may ever be dropped or truncated; these never may.
///
/// `error`/`last_error` are reserved: the domain `Task`/run/plan projections
/// do not carry such a field today, but if one lands it must be exempt from
/// summarisation from day one rather than silently compressed away.
const PROTECTED_SUMMARY_FIELDS: &[&str] = &[
    "id",
    "status",
    "priority",
    "project_id",
    "task_id",
    "plan_id",
    "parent_plan_id",
    "owner_ref",
    "owner_link",
    "is_foreign",
    "access_via",
    "provenance",
    "source_event_seq",
    "error",
    "last_error",
];

/// Union a per-view allowlist with [`PROTECTED_SUMMARY_FIELDS`], preserving
/// the local order first (so existing output ordering is unchanged) and
/// appending any protected key not already present.
///
/// This guarantees the no-compress contract even if a future view forgets to
/// list `id`/`status`/`priority`/`*_id` explicitly. Because [`keep_keys`]
/// only copies keys that are actually present on a row, appending protected
/// keys that a given row does not have is a no-op — so behaviour for the
/// existing list/search/plan_list views is byte-for-byte identical.
fn summary_keys(local: &[&'static str]) -> Vec<&'static str> {
    let mut keys: Vec<&'static str> = local.to_vec();
    for protected in PROTECTED_SUMMARY_FIELDS {
        if !keys.contains(protected) {
            keys.push(protected);
        }
    }
    keys
}

/// [`summarize_rows`] with the no-compress contract enforced: the caller
/// supplies only the view-specific keys and the protected set is unioned in
/// automatically.
fn summarize_rows_protected(value: Value, local: &[&'static str]) -> Value {
    summarize_rows(value, &summary_keys(local))
}

fn summarize_rows(value: Value, keys: &[&str]) -> Value {
    match value {
        Value::Array(rows) => {
            Value::Array(rows.into_iter().map(|row| keep_keys(&row, keys)).collect())
        }
        Value::Object(mut obj) if obj.get("items").and_then(Value::as_array).is_some() => {
            let items = obj
                .remove("items")
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            obj.insert(
                "items".to_string(),
                Value::Array(items.into_iter().map(|row| keep_keys(&row, keys)).collect()),
            );
            Value::Object(obj)
        }
        other => keep_keys(&other, keys),
    }
}

fn keep_keys(value: &Value, keys: &[&str]) -> Value {
    let Some(obj) = value.as_object() else {
        return value.clone();
    };
    let mut out = Map::new();
    for key in keys {
        if let Some(v) = obj.get(*key) {
            out.insert((*key).to_string(), v.clone());
        }
    }
    Value::Object(out)
}

fn plan_progress_view(plan_resp: Value, graph: Value) -> Value {
    let plan = keep_keys(
        plan_resp.get("plan").unwrap_or(&Value::Null),
        &[
            "id",
            "title",
            "status",
            "project_id",
            "parent_plan_id",
            "updated_at",
        ],
    );
    let progress = plan_resp.get("progress").cloned().unwrap_or(Value::Null);
    let nodes = graph
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let status_by_id: HashMap<String, String> = nodes
        .iter()
        .filter_map(|node| {
            Some((
                node.get("task_id")?.as_str()?.to_string(),
                node.get("status")?.as_str()?.to_string(),
            ))
        })
        .collect();

    let mut active = Vec::new();
    let mut blocked = Vec::new();
    let mut next = Vec::new();
    for node in &nodes {
        let status = node.get("status").and_then(Value::as_str).unwrap_or("");
        if matches!(status, "done" | "cancelled") {
            continue;
        }
        let summary = keep_keys(node, &["task_id", "title", "status", "position"]);
        if matches!(status, "in_progress" | "in_review") {
            active.push(summary.clone());
        }
        if node_is_blocked(node, graph.get("edges"), &status_by_id) {
            blocked.push(summary.clone());
        } else if matches!(status, "inbox" | "todo") {
            next.push(summary);
        }
    }

    let mut view = json!({
        "plan": plan,
        "progress": progress,
        "active_count": active.len(),
        "blocked_count": blocked.len(),
        "next_count": next.len(),
        "counts_scope": "plan_graph_nodes",
        "next_semantics": "graph_preview",
        "content_policy": "not_evaluated",
        "active": active.into_iter().take(5).collect::<Vec<_>>(),
        "blocked": blocked.into_iter().take(5).collect::<Vec<_>>(),
        "next": next.into_iter().take(5).collect::<Vec<_>>(),
    });
    if let Some(chain) = plan_resp.get("source_chain") {
        view["source_chain"] = chain.clone();
    }
    view
}

/// Every plan task in plan order — the full-list counterpart of
/// [`plan_progress_view`], which caps each group at five open tasks.
fn plan_tasks_view(plan_resp: Value, graph: Value) -> Value {
    let mut view = plan_progress_view(plan_resp, graph.clone());
    let nodes = graph
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let status_by_id: HashMap<String, String> = nodes
        .iter()
        .filter_map(|node| {
            Some((
                node.get("task_id")?.as_str()?.to_string(),
                node.get("status")?.as_str()?.to_string(),
            ))
        })
        .collect();
    let mut tasks: Vec<Value> = nodes
        .iter()
        .map(|node| {
            let mut row = keep_keys(
                node,
                &[
                    "task_id",
                    "title",
                    "status",
                    "priority",
                    "position",
                    "depends_on",
                ],
            );
            if row.get("priority").is_none() {
                row["priority"] = json!("p2");
            }
            row["blocked_by"] = json!(node_blockers(node, graph.get("edges"), &status_by_id));
            row
        })
        .collect();
    tasks.sort_by_key(|row| {
        row.get("position")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX)
    });
    let obj = view
        .as_object_mut()
        .expect("plan_progress_view returns an object");
    for key in ["active", "blocked", "next"] {
        obj.remove(key);
    }
    obj.insert("tasks".into(), Value::Array(tasks));
    view
}

/// Ids of unfinished tasks holding `node` back: plan `depends_on` entries
/// plus active `blocks` relations pointing at it. Empty for done/cancelled.
fn node_blockers(
    node: &Value,
    edges: Option<&Value>,
    status_by_id: &HashMap<String, String>,
) -> Vec<String> {
    let status = node.get("status").and_then(Value::as_str).unwrap_or("");
    if matches!(status, "done" | "cancelled") {
        return Vec::new();
    }
    let Some(task_id) = node.get("task_id").and_then(Value::as_str) else {
        return Vec::new();
    };
    let unfinished = |id: &str| status_by_id.get(id).map(|s| s != "done").unwrap_or(true);
    let mut out: Vec<String> = node
        .get("depends_on")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|dep| unfinished(dep))
        .map(str::to_string)
        .collect();
    for edge in edges.and_then(Value::as_array).into_iter().flatten() {
        if edge.get("kind").and_then(Value::as_str) != Some("blocks")
            || edge.get("to").and_then(Value::as_str) != Some(task_id)
        {
            continue;
        }
        if let Some(from) = edge.get("from").and_then(Value::as_str) {
            if unfinished(from) && !out.iter().any(|id| id == from) {
                out.push(from.to_string());
            }
        }
    }
    out
}

fn node_is_blocked(
    node: &Value,
    edges: Option<&Value>,
    status_by_id: &HashMap<String, String>,
) -> bool {
    let Some(task_id) = node.get("task_id").and_then(Value::as_str) else {
        return false;
    };
    let deps_block = node
        .get("depends_on")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|dep| status_by_id.get(dep).map(|s| s != "done").unwrap_or(true));
    let relations_block = edges
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|edge| {
            edge.get("kind").and_then(Value::as_str) == Some("blocks")
                && edge.get("to").and_then(Value::as_str) == Some(task_id)
                && edge
                    .get("from")
                    .and_then(Value::as_str)
                    .and_then(|from| status_by_id.get(from))
                    .map(|s| s != "done")
                    .unwrap_or(true)
        });
    deps_block || relations_block
}

fn required_string(args: &serde_json::Map<String, Value>, key: &str) -> anyhow::Result<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("`{key}` (string) is required"))
}

/// Missing optional string argument falls back to `default`.
fn string_or_default(args: &serde_json::Map<String, Value>, key: &str, default: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(default)
        .to_string()
}

/// Entity kinds an MCP id argument can name (plan 01a06cfc: one resolver per
/// kind instead of a per-tool `required_string(.., "id")`, which agents hit
/// by mixing up `id` / `task_id` / `plan_id`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdKind {
    Task,
    Plan,
    Doc,
    Run,
    Session,
    Rule,
    WorkUnit,
    Artifact,
    Relation,
}

impl IdKind {
    const ALL: [IdKind; 9] = [
        IdKind::Task,
        IdKind::Plan,
        IdKind::Doc,
        IdKind::Run,
        IdKind::Session,
        IdKind::Rule,
        IdKind::WorkUnit,
        IdKind::Artifact,
        IdKind::Relation,
    ];

    fn label(self) -> &'static str {
        match self {
            IdKind::Task => "task",
            IdKind::Plan => "plan",
            IdKind::Doc => "document",
            IdKind::Run => "run",
            IdKind::Session => "session",
            IdKind::Rule => "rule",
            IdKind::WorkUnit => "work unit",
            IdKind::Artifact => "artifact",
            IdKind::Relation => "relation",
        }
    }

    /// `daruma_shared` id prefixes of this kind. Relations cover both task
    /// links (`rel_`) and artifact relations (`artrel_`).
    fn prefixes(self) -> &'static [&'static str] {
        use daruma_shared::{
            AgentSessionId, ArtifactId, ArtifactRelationId, DocumentId, PlanId, RelationId, RuleId,
            RunId, TaskId, WorkUnitId,
        };
        const TASK: [&str; 1] = [TaskId::prefix()];
        const PLAN: [&str; 1] = [PlanId::prefix()];
        const DOC: [&str; 1] = [DocumentId::prefix()];
        const RUN: [&str; 1] = [RunId::prefix()];
        const SESSION: [&str; 1] = [AgentSessionId::prefix()];
        const RULE: [&str; 1] = [RuleId::prefix()];
        const WORK_UNIT: [&str; 1] = [WorkUnitId::prefix()];
        const ARTIFACT: [&str; 1] = [ArtifactId::prefix()];
        const RELATION: [&str; 2] = [RelationId::prefix(), ArtifactRelationId::prefix()];
        match self {
            IdKind::Task => &TASK,
            IdKind::Plan => &PLAN,
            IdKind::Doc => &DOC,
            IdKind::Run => &RUN,
            IdKind::Session => &SESSION,
            IdKind::Rule => &RULE,
            IdKind::WorkUnit => &WORK_UNIT,
            IdKind::Artifact => &ARTIFACT,
            IdKind::Relation => &RELATION,
        }
    }

    /// Argument names that carry this kind; the generic `id` comes last.
    fn keys(self) -> &'static [&'static str] {
        match self {
            IdKind::Task => &["task_id", "id"],
            IdKind::Plan => &["plan_id", "id"],
            IdKind::Doc => &["doc_id", "document_id", "id"],
            IdKind::Run => &["run_id", "id"],
            IdKind::Session => &["session_id", "id"],
            IdKind::Rule => &["rule_id", "id"],
            IdKind::WorkUnit => &["work_unit_id", "id"],
            IdKind::Artifact => &["artifact_id", "id"],
            IdKind::Relation => &["relation_id", "id"],
        }
    }
}

/// Label of the entity a prefixed id names (`pln_…` → "plan"), when the
/// value is `<known prefix>_<id-like rest>`. Bare UUIDs and slugs such as
/// `rule_engine` are not discriminated.
fn id_prefix_label(value: &str) -> Option<&'static str> {
    use daruma_shared::{AgentId, ClaimId, CommentId, EvidenceId, ProjectId};
    let (prefix, rest) = value.split_once('_')?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return None;
    }
    if let Some(kind) = IdKind::ALL.iter().find(|k| k.prefixes().contains(&prefix)) {
        return Some(kind.label());
    }
    [
        (ProjectId::prefix(), "project"),
        (ClaimId::prefix(), "claim"),
        (CommentId::prefix(), "comment"),
        (AgentId::prefix(), "agent"),
        (EvidenceId::prefix(), "evidence"),
    ]
    .into_iter()
    .find(|(p, _)| *p == prefix)
    .map(|(_, label)| label)
}

/// Non-empty string value of `name`; a non-string value is an error.
fn id_value<'a>(args: &'a Map<String, Value>, name: &str) -> anyhow::Result<Option<&'a str>> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim())),
        Some(_) => Err(anyhow::anyhow!("`{name}` must be a string id")),
    }
}

/// Reject an id whose prefix names another entity kind.
fn check_id_kind(name: &str, value: &str, kind: IdKind) -> anyhow::Result<()> {
    match id_prefix_label(value) {
        Some(label) if label != kind.label() => Err(anyhow::anyhow!(
            "`{name}` = \"{value}\" is a {label} id, but this tool needs a {} id",
            kind.label()
        )),
        _ => Ok(()),
    }
}

/// Resolve the `kind` id a tool expects under `key` (its schema name).
/// Also accepted: the kind's own name (`task_id`, `plan_id`, …) and `id`.
/// A value with another kind's prefix fails with a hint, and so do two
/// different values under two names; a missing id names every accepted
/// argument and any other-kind id the caller sent instead.
fn resolve_id(args: &Map<String, Value>, kind: IdKind, key: &str) -> anyhow::Result<String> {
    let mut names = vec![key];
    names.extend(kind.keys().iter().copied().filter(|n| *n != key));
    let mut found: Option<(&str, &str)> = None;
    for name in &names {
        let Some(value) = id_value(args, name)? else {
            continue;
        };
        match found {
            None => {
                check_id_kind(name, value, kind)?;
                found = Some((name, value));
            }
            // A generic `id` beside an explicit one may name something else.
            Some(_) if *name == "id" => {}
            Some((first, first_value)) if first_value != value => {
                return Err(anyhow::anyhow!(
                    "conflicting {} ids: `{first}` = \"{first_value}\", `{name}` = \"{value}\"",
                    kind.label()
                ));
            }
            Some(_) => {}
        }
    }
    if let Some((_, value)) = found {
        return Ok(value.to_string());
    }
    let aliases: Vec<String> = names[1..].iter().map(|n| format!("`{n}`")).collect();
    let mut msg = format!(
        "`{key}` (string) is required ({}: {})",
        if aliases.len() == 1 {
            "alias"
        } else {
            "aliases"
        },
        aliases.join(", ")
    );
    for other in IdKind::ALL.iter().filter(|k| **k != kind) {
        let name = other.keys()[0];
        if names.contains(&name) || !args.contains_key(name) {
            continue;
        }
        msg.push_str(&format!(
            "; got `{name}`, which names a {}, not a {}",
            other.label(),
            kind.label()
        ));
    }
    Err(anyhow::anyhow!(msg))
}

fn resolve_task_id(args: &Map<String, Value>, key: &str) -> anyhow::Result<String> {
    resolve_id(args, IdKind::Task, key)
}

fn resolve_plan_id(args: &Map<String, Value>, key: &str) -> anyhow::Result<String> {
    resolve_id(args, IdKind::Plan, key)
}

fn resolve_doc_id(args: &Map<String, Value>, key: &str) -> anyhow::Result<String> {
    resolve_id(args, IdKind::Doc, key)
}

fn resolve_run_id(args: &Map<String, Value>, key: &str) -> anyhow::Result<String> {
    resolve_id(args, IdKind::Run, key)
}

/// Agent id for `daruma_session_start` / `daruma_session_list`: the caller's
/// `agent_id`, else the same identity `daruma_workspace_info` reports as
/// `mcp_agent_id`. A stdio client's process id differs from that token-bound
/// id, so defaulting to it made a session unfindable by the advertised id.
/// When the identity lookup is unavailable `workspace_info` fails too and no
/// `mcp_agent_id` exists to disagree with, so the process id stays the fallback.
async fn session_agent_id(client: &ApiClient, args: &Map<String, Value>) -> String {
    if let Some(agent_id) = args
        .get("agent_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return agent_id.to_string();
    }
    client
        .authenticated_agent_id()
        .await
        .unwrap_or_else(|_| client.agent_id().to_string())
}

fn resolve_session_id(args: &Map<String, Value>, key: &str) -> anyhow::Result<String> {
    resolve_id(args, IdKind::Session, key)
}

fn resolve_rule_id(args: &Map<String, Value>, key: &str) -> anyhow::Result<String> {
    resolve_id(args, IdKind::Rule, key)
}

fn resolve_work_unit_id(args: &Map<String, Value>, key: &str) -> anyhow::Result<String> {
    resolve_id(args, IdKind::WorkUnit, key)
}

fn resolve_artifact_id(args: &Map<String, Value>, key: &str) -> anyhow::Result<String> {
    resolve_id(args, IdKind::Artifact, key)
}

fn resolve_relation_id(args: &Map<String, Value>, key: &str) -> anyhow::Result<String> {
    resolve_id(args, IdKind::Relation, key)
}

/// Optional `session_id` of a claim. Exact key only: `id` on these tools is
/// the plan or task, not the session.
fn forward_claim_session(args: &Map<String, Value>, body: &mut Value) -> anyhow::Result<()> {
    if args.get("session_id").is_some_and(|value| !value.is_null()) {
        body["session_id"] = json!(resolve_exact_id(args, IdKind::Session, "session_id")?);
    }
    Ok(())
}

/// The `kind` id under exactly `key`, for a tool that takes two ids of one
/// kind (`from_work_unit_id` + `to_work_unit_id`) where aliases would be
/// ambiguous. A value with another kind's prefix fails like [`resolve_id`].
fn resolve_exact_id(args: &Map<String, Value>, kind: IdKind, key: &str) -> anyhow::Result<String> {
    let value =
        id_value(args, key)?.ok_or_else(|| anyhow::anyhow!("`{key}` (string) is required"))?;
    check_id_kind(key, value, kind)?;
    Ok(value.to_string())
}

/// Task ids of a bulk tool: an array (or one string) under `key`,
/// `task_ids` or `ids`, else a single `task_id`. Every entry is checked
/// like [`resolve_task_id`]; an empty list is an error.
fn resolve_task_ids(args: &Map<String, Value>, key: &str) -> anyhow::Result<Vec<String>> {
    let mut names = vec![key];
    names.extend(["task_ids", "ids"].into_iter().filter(|n| *n != key));
    for name in &names {
        let ids: Vec<&Value> = match args.get(*name) {
            None | Some(Value::Null) => continue,
            Some(Value::Array(items)) => items.iter().collect(),
            Some(single @ Value::String(_)) => vec![single],
            Some(_) => {
                return Err(anyhow::anyhow!(
                    "`{name}` must be an array of task id strings"
                ))
            }
        };
        if ids.is_empty() {
            return Err(anyhow::anyhow!("`{name}` must list at least one task id"));
        }
        return ids
            .into_iter()
            .enumerate()
            .map(|(ix, item)| {
                let value = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("`{name}[{ix}]` must be a task id string"))?;
                check_id_kind(&format!("{name}[{ix}]"), value, IdKind::Task)?;
                Ok(value.to_string())
            })
            .collect();
    }
    if let Some(single) = id_value(args, "task_id")? {
        check_id_kind("task_id", single, IdKind::Task)?;
        return Ok(vec![single.to_string()]);
    }
    let aliases: Vec<String> = names[1..].iter().map(|n| format!("`{n}`")).collect();
    Err(anyhow::anyhow!(
        "`{key}` (array of task ids) is required (aliases: {}, `task_id`)",
        aliases.join(", ")
    ))
}

/// Task side of `daruma_doc_link_task`. `task_id` wins when its key is
/// present (`null` = unlink). Without the key, a generic `id` beside an
/// explicit `doc_id` / `document_id` names the task, as on the other two-id
/// tools; dropping it would unlink silently. An `id` that is the document
/// itself (the only id sent, or equal to it) leaves the task side empty.
fn doc_link_task_id<'a>(
    args: &'a Map<String, Value>,
    doc_id: &str,
) -> anyhow::Result<Option<&'a str>> {
    if args.contains_key("task_id") {
        return id_value(args, "task_id");
    }
    let explicit_doc = ["doc_id", "document_id"]
        .into_iter()
        .any(|name| matches!(id_value(args, name), Ok(Some(_))));
    match id_value(args, "id")? {
        Some(id) if explicit_doc && id != doc_id => {
            check_id_kind("id", id, IdKind::Task)?;
            Ok(Some(id))
        }
        _ => Ok(None),
    }
}

/// `(plan_id, task_id)` of a plan-membership tool; see [`resolve_id_pair`].
fn resolve_plan_and_task_ids(args: &Map<String, Value>) -> anyhow::Result<(String, String)> {
    resolve_id_pair(args, IdKind::Plan, IdKind::Task)
}

/// Ids of a tool that takes two different kinds under their own names
/// (`plan_id` + `task_id`, `run_id` + `task_id`). A generic `id` fills the
/// missing side: by prefix when it has one (`pln_…` / `tsk_…`), otherwise
/// only when exactly one side is missing.
fn resolve_id_pair(
    args: &Map<String, Value>,
    first: IdKind,
    second: IdKind,
) -> anyhow::Result<(String, String)> {
    let (first_key, second_key) = (first.keys()[0], second.keys()[0]);
    let mut a = id_value(args, first_key)?;
    let mut b = id_value(args, second_key)?;
    if let Some(value) = a {
        check_id_kind(first_key, value, first)?;
    }
    if let Some(value) = b {
        check_id_kind(second_key, value, second)?;
    }
    if let Some(id) = id_value(args, "id")? {
        let label = id_prefix_label(id);
        match (a, b) {
            (None, _) if label == Some(first.label()) => a = Some(id),
            (_, None) if label == Some(second.label()) => b = Some(id),
            (None, Some(_)) if label.is_none() => a = Some(id),
            (Some(_), None) if label.is_none() => b = Some(id),
            _ => {}
        }
    }
    match (a, b) {
        (Some(a), Some(b)) => Ok((a.to_string(), b.to_string())),
        (a, b) => {
            let missing: Vec<String> = [(first_key, a), (second_key, b)]
                .into_iter()
                .filter(|(_, v)| v.is_none())
                .map(|(n, _)| format!("`{n}`"))
                .collect();
            Err(anyhow::anyhow!(
                "{} (string) required; `id` is accepted for one of them \
                 (a `{}_`/`{}_` prefix picks which)",
                missing.join(" and "),
                first.prefixes()[0],
                second.prefixes()[0]
            ))
        }
    }
}

fn required_i64(args: &serde_json::Map<String, Value>, key: &str) -> anyhow::Result<i64> {
    args.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow::anyhow!("`{key}` is required and must be an integer"))
}

fn optional_u32(args: &serde_json::Map<String, Value>, key: &str) -> Option<u32> {
    args.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

/// Canonical snake_case form for a `CommentKind` (§3.8.8).
///
/// Mirrors `daruma_domain::CommentKind::FromStr`: accepts the
/// snake_case canonical form (`"research"`), the PascalCase Rust
/// variant name (`"Research"`), and tolerates surrounding whitespace
/// and case. The mcp crate doesn't depend on `daruma-domain`, so
/// we inline the closed variant list here.
fn normalise_comment_kind(raw: &str) -> anyhow::Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "intent" => Ok("intent"),
        "progress" => Ok("progress"),
        "outcome" => Ok("outcome"),
        "blocker" => Ok("blocker"),
        "research" => Ok("research"),
        other => {
            let hint = match other {
                "handoff" | "summary" | "result" | "done" | "complete" | "completed" => {
                    " — did you mean \"outcome\"?"
                }
                "note" | "update" | "status" | "info" => " — did you mean \"progress\"?",
                "plan" | "start" | "planning" => " — did you mean \"intent\"?",
                "blocked" | "block" | "failure" | "failed" => " — did you mean \"blocker\"?",
                "review" | "finding" | "analysis" => " — did you mean \"research\"?",
                _ => "",
            };
            Err(anyhow::anyhow!(
                "unknown comment kind: {other:?} (expected one of: intent, progress, outcome, blocker, research){hint}"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── mutation-response projection ────────────────────────────────────────

    #[test]
    fn events_since_defaults_to_small_page() {
        assert_eq!(
            events_since_path(&Map::new()),
            "/v1/events?since=0&limit=25"
        );
        assert_eq!(
            events_since_path(json!({"seq": 7, "limit": 500}).as_object().unwrap()),
            "/v1/events?since=7&limit=500"
        );
        let schema = schema_events_since();
        assert_eq!(schema["properties"]["limit"]["default"], json!(25));
    }

    #[test]
    fn projection_strips_long_echo_but_keeps_short_enum_strings() {
        let long_echo = "a long comment body the client sent and the server echoed back";
        let args = json!({"body": long_echo, "status": "in_progress"})
            .as_object()
            .unwrap()
            .clone();
        let response = json!({
            "success": true,
            "data": {
                "note": long_echo,
                "payload": {"from": "todo", "to": "in_progress"}
            }
        });
        let projected = strip_request_echo(response, &args);
        assert!(
            projected["data"]["note"].is_null(),
            "long echoed prose must be stripped: {projected}"
        );
        assert_eq!(
            projected["data"]["payload"]["to"], "in_progress",
            "short enum-like strings are never echo — the transition target must stay: {projected}"
        );
    }

    #[test]
    fn projection_preserves_critique_when_findings_overlap_request_arguments() {
        let findings = json!([{"lens": "reuse", "title": "Review shared implementation"}]);
        let args = json!({"findings": findings, "mode": "unknown"});
        let report = json!({"findings": findings, "test_execution": "unknown"});
        let projected = strip_request_echo(json!({"critique": report}), args.as_object().unwrap());
        assert_eq!(projected["critique"], report);
    }

    #[test]
    fn projection_keeps_protected_key_subtree_verbatim() {
        let quoted = "a long input fragment the server quoted inside an error detail";
        let args = json!({"body": quoted}).as_object().unwrap().clone();
        let response = json!({
            "success": true,
            "data": {
                "note": quoted,
                "errors": [{"detail": quoted}]
            }
        });
        let projected = strip_request_echo(response, &args);
        assert!(
            projected["data"]["note"].is_null(),
            "unprotected echo must be stripped: {projected}"
        );
        assert_eq!(
            projected["data"]["errors"][0]["detail"], quoted,
            "a protected result field keeps its whole subtree: {projected}"
        );
    }

    // ── §3.8.8: comment kind normalisation ──────────────────────────────────

    #[test]
    fn normalise_comment_kind_accepts_snake_case() {
        for canonical in ["intent", "progress", "outcome", "blocker", "research"] {
            assert_eq!(normalise_comment_kind(canonical).unwrap(), canonical);
        }
    }

    #[test]
    fn normalise_comment_kind_accepts_pascal_case_and_uppercase() {
        // Task spec calls the tool with kind="Research".
        assert_eq!(normalise_comment_kind("Research").unwrap(), "research");
        assert_eq!(normalise_comment_kind("BLOCKER").unwrap(), "blocker");
        assert_eq!(normalise_comment_kind("  intent  ").unwrap(), "intent");
    }

    #[test]
    fn normalise_comment_kind_rejects_unknown() {
        let err = normalise_comment_kind("bogus").unwrap_err().to_string();
        assert!(err.contains("unknown comment kind"));
    }

    #[test]
    fn normalise_comment_kind_suggests_nearest_for_common_mistakes() {
        for (bad, want) in [
            ("handoff", "outcome"),
            ("note", "progress"),
            ("blocked", "blocker"),
        ] {
            let err = normalise_comment_kind(bad).unwrap_err().to_string();
            assert!(err.contains(&format!("did you mean \"{want}\"")), "{err}");
        }
        let err = normalise_comment_kind("bogus").unwrap_err().to_string();
        assert!(!err.contains("did you mean"), "{err}");
    }

    #[test]
    fn schema_comment_advertises_kind_field() {
        let schema = schema_comment();
        let props = schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("properties");
        assert!(props.contains_key("kind"), "schema must expose `kind`");
        // `kind` must NOT be required.
        let required = schema
            .get("required")
            .and_then(|v| v.as_array())
            .expect("required");
        assert!(
            !required.iter().any(|v| v.as_str() == Some("kind")),
            "`kind` must remain optional"
        );
    }

    #[test]
    fn plan_status_override_schema_matches_task_status() {
        let task = schema_set_status();
        let plan = schema_plan_set_status();
        assert_eq!(
            plan["properties"]["override_reason"], task["properties"]["override_reason"],
            "override_reason must keep the task status contract"
        );
        assert_eq!(
            plan["properties"]["force"]["description"],
            "With override_reason, bypass an overridable plan.before_approve rule; alone does nothing."
        );
    }

    #[test]
    fn token_safe_schemas_advertise_view_defaults() {
        for (schema, field, default) in [
            (schema_list(), "view", "summary"),
            (schema_search(), "view", "summary"),
            (schema_plan_list(), "view", "summary"),
            (schema_plan_get(), "view", "progress"),
        ] {
            assert_eq!(
                schema["properties"][field]["default"], default,
                "{field} default"
            );
        }
        for schema in [schema_list(), schema_search(), schema_plan_list()] {
            assert_eq!(schema["properties"]["limit"]["default"], 10);
            assert_eq!(schema["properties"]["limit"]["maximum"], 500);
        }
    }

    #[test]
    fn summary_rows_keep_only_whitelisted_fields() {
        let rows = json!([{
            "id": "tsk_1",
            "title": "Ship it",
            "status": "todo",
            "priority": "p1",
            "description": "large body"
        }]);
        let summary = summarize_rows(rows, &["id", "title", "status", "priority"]);
        assert_eq!(
            summary,
            json!([{"id":"tsk_1","title":"Ship it","status":"todo","priority":"p1"}])
        );
    }

    #[test]
    fn summary_rows_preserve_pagination_envelope() {
        let page = json!({
            "items": [{
                "id": "tsk_1",
                "title": "Ship it",
                "status": "todo",
                "description": "large body"
            }],
            "next_cursor": "tsk_1",
            "has_more": true
        });
        let summary = summarize_rows(page, &["id", "title", "status"]);
        assert_eq!(
            summary,
            json!({
                "items": [{"id":"tsk_1","title":"Ship it","status":"todo"}],
                "next_cursor": "tsk_1",
                "has_more": true
            })
        );
    }

    // ── Task A: no-compress contract ────────────────────────────────────────

    #[test]
    fn summary_keys_always_include_protected_fields() {
        // Even a view that only asks for `title` must retain the structural
        // handles: id/status/priority + every FK-style reference.
        let keys = summary_keys(&["title"]);
        for protected in PROTECTED_SUMMARY_FIELDS {
            assert!(
                keys.contains(protected),
                "protected field {protected:?} must be unioned in"
            );
        }
        // Local key preserved and comes first (output ordering unchanged).
        assert_eq!(keys[0], "title");
    }

    #[test]
    fn summary_keys_do_not_duplicate_already_listed_keys() {
        // list view already names id/status/priority/project_id — union must
        // not double them.
        let keys = summary_keys(&["id", "title", "status", "priority", "project_id"]);
        let id_count = keys.iter().filter(|k| **k == "id").count();
        assert_eq!(id_count, 1, "id must appear exactly once");
        let status_count = keys.iter().filter(|k| **k == "status").count();
        assert_eq!(status_count, 1, "status must appear exactly once");
    }

    #[test]
    fn protected_summary_drops_prose_but_keeps_handles() {
        // A row carrying prose + handles: a summary view that (buggily) only
        // lists `title` still must not shed id/status/priority/refs, but must
        // shed the prose `description`/`snippet`.
        let rows = json!([{
            "id": "tsk_1",
            "task_id": "tsk_1",
            "plan_id": "pln_9",
            "project_id": "prj_7",
            "owner_ref": "user_7",
            "owner_link": {"kind":"task","id":"tsk_1"},
            "is_foreign": false,
            "access_via": {"root":"tsk_1","relation":"PlanContains"},
            "source_event_seq": 92,
            "status": "in_progress",
            "priority": "p0",
            "title": "Ship it",
            "description": "a very long prose body that should be dropped",
            "snippet": "prose excerpt"
        }]);
        let summary = summarize_rows_protected(rows, &["title"]);
        let row = &summary[0];
        // Protected handles survive.
        assert_eq!(row["id"], "tsk_1");
        assert_eq!(row["task_id"], "tsk_1");
        assert_eq!(row["plan_id"], "pln_9");
        assert_eq!(row["project_id"], "prj_7");
        assert_eq!(row["status"], "in_progress");
        assert_eq!(row["priority"], "p0");
        assert_eq!(row["title"], "Ship it");
        assert_eq!(row["owner_ref"], "user_7");
        assert_eq!(row["owner_link"], json!({"kind":"task","id":"tsk_1"}));
        assert_eq!(row["is_foreign"], false);
        assert_eq!(
            row["access_via"],
            json!({"root":"tsk_1","relation":"PlanContains"})
        );
        assert_eq!(row["source_event_seq"], 92);
        // Prose is compressed away.
        assert!(row.get("description").is_none(), "description is prose");
        assert!(row.get("snippet").is_none(), "snippet is prose");
    }

    #[test]
    fn protected_summary_preserves_existing_view_output() {
        // The three real views must be byte-for-byte identical to the old
        // hard-coded `summarize_rows` output (union is a no-op for present
        // keys, absent protected keys are skipped by keep_keys).
        let list_row = json!([{
            "id":"tsk_1","title":"T","status":"todo","priority":"p2",
            "project_id":"prj_1","updated_at":"2026-01-01","description":"drop me"
        }]);
        let via_protected = summarize_rows_protected(
            list_row.clone(),
            &[
                "id",
                "title",
                "status",
                "priority",
                "project_id",
                "updated_at",
            ],
        );
        let via_plain = summarize_rows(
            list_row,
            &[
                "id",
                "title",
                "status",
                "priority",
                "project_id",
                "updated_at",
            ],
        );
        assert_eq!(via_protected, via_plain);

        // Search rows: `snippet` (prose) must still be present here because
        // the search view explicitly lists it — protection is a floor, not a
        // ceiling.
        let search_row = json!([{
            "kind":"task","id":"tsk_1","title":"T","snippet":"hit ...",
            "task_id":"tsk_1","plan_id":"pln_1","project_id":"prj_1"
        }]);
        let searched = summarize_rows_protected(
            search_row,
            &[
                "kind",
                "id",
                "title",
                "snippet",
                "task_id",
                "plan_id",
                "project_id",
            ],
        );
        assert_eq!(searched[0]["snippet"], "hit ...");
        assert_eq!(searched[0]["task_id"], "tsk_1");
    }

    // ── Task B: truncation markers ──────────────────────────────────────────

    #[test]
    fn page_truncation_marker_populated_when_truncated() {
        let rows = Value::Array(
            (0..15)
                .map(|i| json!({"id": format!("tsk_{i:02}"), "title": "row", "status": "todo"}))
                .collect(),
        );
        let page = mcp_page_by_id(rows, None, 10);
        assert_eq!(page["truncated"], true);
        assert_eq!(page["returned"], 10);

        let marker = &page["truncation"];
        assert!(marker.is_object(), "truncation marker must be present");
        // pointer equals the pagination cursor — how to hydrate the rest.
        assert_eq!(marker["pointer"], page["next_cursor"]);
        assert_eq!(marker["pointer"], "tsk_09");
        // remaining_bytes is a real, non-zero measure of the withheld tail.
        let remaining_bytes = marker["remaining_bytes"]
            .as_u64()
            .expect("remaining_bytes u64");
        assert!(
            remaining_bytes > 0,
            "5 withheld rows must have non-zero bytes"
        );
        // token estimate is bytes/4.
        assert_eq!(
            marker["remaining_tokens_estimate"].as_u64().unwrap(),
            remaining_bytes / 4
        );
        // human-readable, non-empty, and mentions the withheld count.
        let summary = marker["summary"].as_str().expect("summary string");
        assert!(
            !summary.is_empty(),
            "summary must be non-empty when truncated"
        );
        assert!(summary.contains("5 more item"), "summary: {summary}");
    }

    #[test]
    fn page_has_no_truncation_marker_when_within_limit() {
        let rows = Value::Array(
            (0..3)
                .map(|i| json!({"id": format!("tsk_{i}"), "status": "todo"}))
                .collect(),
        );
        let page = mcp_page_by_id(rows, None, 10);
        assert_eq!(page["truncated"], false);
        assert!(page["truncation"].is_null(), "no marker when not truncated");
        assert!(page["next_cursor"].is_null());
    }

    #[test]
    fn truncation_marker_object_excerpt_summary_is_actionable() {
        let marker = TruncationMarker::for_object_excerpt("tsk_42", 1200, "task description");
        let v = marker.to_value();
        assert_eq!(v["pointer"], "tsk_42");
        assert_eq!(v["remaining_bytes"], 1200);
        assert_eq!(v["remaining_tokens_estimate"], 300);
        let summary = v["summary"].as_str().unwrap();
        assert!(
            summary.contains("tsk_42"),
            "summary must name the id to re-read"
        );
        assert!(
            summary.contains("max_tokens"),
            "summary must hint how to get full"
        );
    }

    // ── Task C: bounded excerpt reads ───────────────────────────────────────

    fn task_with_long_description(desc_len: usize) -> Value {
        json!({
            "id": "tsk_1",
            "project_id": "prj_7",
            "status": "in_progress",
            "priority": "p0",
            "title": "A task",
            "description": "x".repeat(desc_len),
        })
    }

    #[test]
    fn bounded_excerpt_fits_budget_and_marks_prose() {
        let value = task_with_long_description(4000);
        let full = json_bytes(&value);
        let budget = 800u64;
        let out = bounded_excerpt(value, budget, "tsk_1", "task description");

        // Final serialized response fits the budget (marker reserve accounted).
        assert!(
            json_bytes(&out) <= budget,
            "excerpt must fit budget: {} > {budget}",
            json_bytes(&out)
        );
        // Protected fields survive intact.
        assert_eq!(out["id"], "tsk_1");
        assert_eq!(out["status"], "in_progress");
        assert_eq!(out["priority"], "p0");
        assert_eq!(out["project_id"], "prj_7");
        assert_eq!(out["title"], "A task");
        // Prose was trimmed.
        let desc = out["description"].as_str().unwrap();
        assert!(desc.len() < 4000, "description must be shortened");
        assert!(desc.ends_with(PROSE_ELLIPSIS), "trim sentinel expected");
        // Truncation marker points back at the id and reports withheld bytes.
        let marker = &out["truncation"];
        assert_eq!(marker["pointer"], "tsk_1");
        let remaining = marker["remaining_bytes"].as_u64().unwrap();
        assert!(remaining > 0, "must report non-zero withheld bytes");
        assert!(remaining < full, "withheld < full object");
        assert!(!marker["summary"].as_str().unwrap().is_empty());
    }

    #[test]
    fn bounded_excerpt_noop_when_within_budget() {
        let value = task_with_long_description(20);
        let out = bounded_excerpt(value.clone(), 10_000, "tsk_1", "task description");
        // Identical to input, no marker.
        assert_eq!(out, value);
        assert!(out.get("truncation").is_none());
    }

    #[test]
    fn bounded_excerpt_keeps_protected_fields_under_tiny_budget() {
        // Budget too small even for the protected structural fields: protected
        // fields win (never dropped), prose is emptied, and the response is
        // explicitly marked even though it overshoots. Documented edge case.
        let value = task_with_long_description(500);
        let out = bounded_excerpt(value, 8, "tsk_1", "task description");
        assert_eq!(out["id"], "tsk_1");
        assert_eq!(out["status"], "in_progress");
        assert_eq!(out["priority"], "p0");
        assert!(out.get("truncation").is_some(), "trim still marked");
    }

    #[test]
    fn maybe_bounded_is_full_read_without_budget() {
        let value = task_with_long_description(4000);
        // No max_tokens → unchanged full object, no marker (regression guard).
        let args = json!({"id":"tsk_1"}).as_object().unwrap().clone();
        let out = maybe_bounded(value.clone(), &args, "tsk_1", "task description");
        assert_eq!(out, value);
        assert!(out.get("truncation").is_none());

        // max_tokens=0 is treated as "no budget".
        let args0 = json!({"id":"tsk_1","max_tokens":0})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(maybe_bounded(value.clone(), &args0, "tsk_1", "x"), value);

        // A positive budget engages the excerpt path.
        let args_budget = json!({"id":"tsk_1","max_tokens":200})
            .as_object()
            .unwrap()
            .clone();
        let bounded = maybe_bounded(value, &args_budget, "tsk_1", "task description");
        assert!(bounded.get("truncation").is_some());
        assert!(json_bytes(&bounded) <= 200 * 4);
    }

    // ── Task D: session dedup (`unchanged`/`ref`) ───────────────────────────

    fn dedup_client() -> ApiClient {
        // No network is used by `maybe_dedup`; the client is just the session
        // boundary that owns the dedup cache.
        ApiClient::new("http://127.0.0.1:1", "test-token")
    }

    #[test]
    fn maybe_dedup_first_hit_returns_full_then_unchanged_marker() {
        let client = dedup_client();
        let value = json!({
            "id": "tsk_1",
            "status": "in_progress",
            "priority": "p0",
            "title": "A task",
            "description": "x".repeat(400),
            "updated_at": "2026-01-01T00:00:00Z",
        });
        let args = json!({"id":"tsk_1","dedup":true})
            .as_object()
            .unwrap()
            .clone();

        // First read → cache miss → full object, no `unchanged`.
        let first = maybe_dedup(
            &client,
            value.clone(),
            &args,
            "tsk_1",
            "task",
            Some("2026-01-01T00:00:00Z"),
        );
        assert!(first.get("unchanged").is_none());
        assert_eq!(first["description"].as_str().unwrap().len(), 400);

        // Second read, same `updated_at` → hit → compact marker with protected fields.
        let second = maybe_dedup(
            &client,
            value,
            &args,
            "tsk_1",
            "task",
            Some("2026-01-01T00:00:00Z"),
        );
        assert_eq!(second["unchanged"], json!(true));
        assert_eq!(second["ref"], "tsk_1");
        assert_eq!(second["since"], "2026-01-01T00:00:00Z");
        assert_eq!(second["id"], "tsk_1");
        assert_eq!(second["status"], "in_progress");
        assert_eq!(second["priority"], "p0");
        assert!(second.get("description").is_none(), "payload withheld");
    }

    #[test]
    fn maybe_dedup_returns_full_when_updated_at_changes() {
        let client = dedup_client();
        let args = json!({"id":"tsk_1","dedup":true})
            .as_object()
            .unwrap()
            .clone();
        let v1 = json!({"id":"tsk_1","status":"todo","updated_at":"2026-01-01T00:00:00Z","description":"a"});
        let v2 = json!({"id":"tsk_1","status":"done","updated_at":"2026-01-02T00:00:00Z","description":"b"});

        // Prime the cache with v1.
        let _ = maybe_dedup(
            &client,
            v1,
            &args,
            "tsk_1",
            "task",
            Some("2026-01-01T00:00:00Z"),
        );
        // A newer `updated_at` is a miss → full object again (and re-primes cache).
        let out = maybe_dedup(
            &client,
            v2.clone(),
            &args,
            "tsk_1",
            "task",
            Some("2026-01-02T00:00:00Z"),
        );
        assert!(out.get("unchanged").is_none());
        assert_eq!(out["status"], "done");
        // The refreshed stamp now dedups on repeat.
        let again = maybe_dedup(
            &client,
            v2,
            &args,
            "tsk_1",
            "task",
            Some("2026-01-02T00:00:00Z"),
        );
        assert_eq!(again["unchanged"], json!(true));
        assert_eq!(again["since"], "2026-01-02T00:00:00Z");
    }

    #[test]
    fn maybe_dedup_without_optin_never_dedups() {
        let client = dedup_client();
        let value = json!({"id":"tsk_1","status":"todo","updated_at":"2026-01-01T00:00:00Z","description":"a"});
        // No `dedup` arg → identical repeated reads always return the full object.
        let args = json!({"id":"tsk_1"}).as_object().unwrap().clone();
        let first = maybe_dedup(
            &client,
            value.clone(),
            &args,
            "tsk_1",
            "task",
            Some("2026-01-01T00:00:00Z"),
        );
        let second = maybe_dedup(
            &client,
            value.clone(),
            &args,
            "tsk_1",
            "task",
            Some("2026-01-01T00:00:00Z"),
        );
        assert_eq!(first, value);
        assert_eq!(second, value, "no dedup without opt-in (regression guard)");

        // `dedup:false` is also a no-op.
        let args_false = json!({"id":"tsk_1","dedup":false})
            .as_object()
            .unwrap()
            .clone();
        let third = maybe_dedup(
            &client,
            value.clone(),
            &args_false,
            "tsk_1",
            "task",
            Some("2026-01-01T00:00:00Z"),
        );
        assert_eq!(third, value);
    }

    #[test]
    fn maybe_dedup_plan_detail_reads_nested_updated_at_and_fields() {
        let client = dedup_client();
        let args = json!({"id":"pln_1","view":"detail","dedup":true})
            .as_object()
            .unwrap()
            .clone();
        let value = json!({
            "plan": {"id":"pln_1","status":"active","title":"P","goal":"g"},
            "progress": {"tasks_total": 2}
        });
        // First read primes; second returns the plan-shaped marker.
        let _ = maybe_dedup(
            &client,
            value.clone(),
            &args,
            "pln_1",
            "plan detail",
            Some("2026-03-03T00:00:00Z"),
        );
        let marker = maybe_dedup(
            &client,
            value,
            &args,
            "pln_1",
            "plan detail",
            Some("2026-03-03T00:00:00Z"),
        );
        assert_eq!(marker["unchanged"], json!(true));
        assert_eq!(marker["ref"], "pln_1");
        assert_eq!(marker["id"], "pln_1", "id pulled from nested plan body");
        assert_eq!(marker["status"], "active");
        assert!(marker.get("progress").is_none(), "full payload withheld");
    }

    #[test]
    fn maybe_dedup_plan_membership_change_without_updated_at_bump_is_full() {
        // Regression: adding a task to a plan changes its detail (progress,
        // latest_activity_at) but not `plan.updated_at`; the stamp-only check
        // answered `unchanged` for a payload the session had never seen.
        let client = dedup_client();
        let args = json!({"id":"pln_1","view":"detail","dedup":true})
            .as_object()
            .unwrap()
            .clone();
        let stamp = Some("2026-03-03T00:00:00Z");
        let before = json!({
            "plan": {"id":"pln_1","status":"active","updated_at":"2026-03-03T00:00:00Z"},
            "progress": {"tasks_total": 1, "tasks_done": 0},
            "latest_activity_at": "2026-03-03T00:00:00Z"
        });
        let after = json!({
            "plan": {"id":"pln_1","status":"active","updated_at":"2026-03-03T00:00:00Z"},
            "progress": {"tasks_total": 2, "tasks_done": 0},
            "latest_activity_at": "2026-03-04T00:00:00Z"
        });
        let _ = maybe_dedup(&client, before, &args, "pln_1", "plan detail", stamp);
        let out = maybe_dedup(&client, after.clone(), &args, "pln_1", "plan detail", stamp);
        assert_eq!(out, after, "changed summary is delivered in full");
        let again = maybe_dedup(&client, after, &args, "pln_1", "plan detail", stamp);
        assert_eq!(again["unchanged"], json!(true));
        assert_eq!(again["since"], "2026-03-03T00:00:00Z");
    }

    #[test]
    fn maybe_dedup_task_claim_change_without_updated_at_bump_is_full() {
        // Claim CAS does not bump `updated_at`; the payload fingerprint still
        // sees the new `current_claim`, and `since` stays the plain timestamp.
        let client = dedup_client();
        let args = json!({"id":"tsk_1","dedup":true})
            .as_object()
            .unwrap()
            .clone();
        let stamp = Some("2026-01-01T00:00:00Z");
        let free = json!({"id":"tsk_1","status":"todo","updated_at":"2026-01-01T00:00:00Z"});
        let claimed = json!({
            "id":"tsk_1","status":"todo","updated_at":"2026-01-01T00:00:00Z",
            "current_claim": {"claim_id":"clm_1","is_mine":true}
        });
        let _ = maybe_dedup(&client, free, &args, "tsk_1", "task", stamp);
        let out = maybe_dedup(&client, claimed.clone(), &args, "tsk_1", "task", stamp);
        assert_eq!(out, claimed);
        let again = maybe_dedup(&client, claimed, &args, "tsk_1", "task", stamp);
        assert_eq!(again["unchanged"], json!(true));
        assert_eq!(again["since"], "2026-01-01T00:00:00Z");
    }

    #[test]
    fn maybe_dedup_missing_updated_at_falls_through_to_full() {
        let client = dedup_client();
        let args = json!({"id":"tsk_1","dedup":true})
            .as_object()
            .unwrap()
            .clone();
        let value = json!({"id":"tsk_1","status":"todo","description":"no stamp"});
        // No `updated_at` → cannot prove unchanged → always full, no marker.
        let first = maybe_dedup(&client, value.clone(), &args, "tsk_1", "task", None);
        let second = maybe_dedup(&client, value.clone(), &args, "tsk_1", "task", None);
        assert_eq!(first, value);
        assert_eq!(second, value);
    }

    #[test]
    fn maybe_dedup_excerpt_is_not_recorded_as_received() {
        // Regression: a `max_tokens` excerpt used to record the stamp before
        // truncation, so the next `dedup` read answered `unchanged` even though
        // the session never got the full description.
        let client = dedup_client();
        let value = task_with_long_description(4000);
        let stamp = "2026-01-01T00:00:00Z";
        let bounded_args = json!({"id":"tsk_1","dedup":true,"max_tokens":200})
            .as_object()
            .unwrap()
            .clone();
        let excerpt = maybe_dedup(
            &client,
            value.clone(),
            &bounded_args,
            "tsk_1",
            "task description",
            Some(stamp),
        );
        assert!(
            excerpt.get("truncation").is_some(),
            "first read is an excerpt"
        );

        // Same version again: still a (bounded) payload, never `unchanged`.
        let again = maybe_dedup(
            &client,
            value.clone(),
            &bounded_args,
            "tsk_1",
            "task description",
            Some(stamp),
        );
        assert!(again.get("unchanged").is_none(), "excerpt is not delivery");
        assert!(again.get("truncation").is_some());

        // An unbounded dedup read is a miss and returns the full object…
        let full_args = json!({"id":"tsk_1","dedup":true})
            .as_object()
            .unwrap()
            .clone();
        let full = maybe_dedup(
            &client,
            value.clone(),
            &full_args,
            "tsk_1",
            "task description",
            Some(stamp),
        );
        assert_eq!(full, value, "full object after only excerpts were seen");
        // …and only now is the session credited with the full text.
        let marker = maybe_dedup(
            &client,
            value.clone(),
            &bounded_args,
            "tsk_1",
            "task description",
            Some(stamp),
        );
        assert_eq!(marker["unchanged"], true);
        assert_eq!(marker["ref"], "tsk_1");
    }

    #[test]
    fn maybe_dedup_untrimmed_bounded_read_counts_as_full_delivery() {
        // A `max_tokens` read whose object already fits (no `truncation`
        // marker) delivered everything, so it is recorded like a full read.
        let client = dedup_client();
        let value = json!({
            "id": "tsk_1",
            "status": "todo",
            "priority": "p2",
            "description": "short",
            "updated_at": "2026-01-01T00:00:00Z",
        });
        let args = json!({"id":"tsk_1","dedup":true,"max_tokens":500})
            .as_object()
            .unwrap()
            .clone();
        let stamp = Some("2026-01-01T00:00:00Z");
        let first = maybe_dedup(&client, value.clone(), &args, "tsk_1", "task", stamp);
        assert_eq!(first, value);
        let second = maybe_dedup(&client, value.clone(), &args, "tsk_1", "task", stamp);
        assert_eq!(second["unchanged"], true);
    }

    #[test]
    fn bounded_excerpt_never_trims_non_prose_strings() {
        // A long value under a NON-prose key (here `title`) must not be
        // trimmed — only PROSE_FIELDS are eligible.
        let value = json!({
            "id": "tsk_1",
            "status": "todo",
            "priority": "p2",
            "title": "T".repeat(2000),
            "description": "d".repeat(2000),
        });
        let out = bounded_excerpt(value, 600, "tsk_1", "task description");
        // title is preserved in full; description is what got cut.
        assert_eq!(out["title"].as_str().unwrap().len(), 2000);
        assert!(out["description"].as_str().unwrap().len() < 2000);
    }

    #[test]
    fn selection_explanation_legacy_next_has_preview_counts() {
        let nodes: Vec<Value> = (0..7).map(|i| json!({"task_id": format!("t{i}"), "position": i, "title": "T", "status": "todo", "depends_on": []})).collect();
        let view = plan_progress_view(
            json!({"plan": {"id": "p"}}),
            json!({"nodes": nodes, "edges": []}),
        );
        assert_eq!(view["next"].as_array().unwrap().len(), 5);
        assert_eq!(view["next"][0]["task_id"], "t0");
        assert_eq!(view["next_count"], 7);
        assert_eq!(view["next_semantics"], "graph_preview");
        assert_eq!(view["counts_scope"], "plan_graph_nodes");
        assert_eq!(view["content_policy"], "not_evaluated");
    }

    #[test]
    fn plan_progress_view_keeps_counts_and_task_titles() {
        let plan = json!({
            "plan": {
                "id": "pln_1",
                "title": "Plan",
                "status": "active",
                "goal": "large goal",
                "success_criteria": ["large criteria"]
            },
            "progress": {"tasks_total": 3, "tasks_done": 1, "completion_pct": 33.3}
        });
        let graph = json!({
            "nodes": [
                {"task_id":"done","position":0,"title":"Done","status":"done","depends_on":[]},
                {"task_id":"active","position":1,"title":"Active","status":"in_progress","depends_on":[]},
                {"task_id":"blocked","position":2,"title":"Blocked","status":"todo","depends_on":["active"]},
                {"task_id":"next","position":3,"title":"Next","status":"todo","depends_on":["done"]}
            ],
            "edges": []
        });
        let view = plan_progress_view(plan, graph);

        assert_eq!(
            view["plan"],
            json!({"id":"pln_1","title":"Plan","status":"active"})
        );
        assert_eq!(view["progress"]["tasks_total"], 3);
        assert_eq!(view["active"][0]["title"], "Active");
        assert_eq!(view["blocked"][0]["title"], "Blocked");
        assert_eq!(view["next"][0]["title"], "Next");
        assert!(view["plan"].get("goal").is_none());
        assert!(view["plan"].get("success_criteria").is_none());
    }

    #[test]
    fn plan_tasks_view_lists_every_task_with_priority_and_blockers() {
        let plan = json!({
            "plan": {"id": "pln_1", "title": "Plan", "status": "active", "goal": "g"},
            "progress": {"tasks_total": 8, "tasks_done": 1}
        });
        // Seven open todo tasks: more than the progress view's 5-per-group cap.
        let mut nodes = vec![
            json!({"task_id":"done","position":0,"title":"Done","status":"done","priority":"p1","depends_on":[]}),
        ];
        for i in 1..=7 {
            nodes.push(json!({
                "task_id": format!("t{i}"), "position": i, "title": format!("T{i}"),
                "status": "todo", "priority": "p3", "depends_on": ["done"]
            }));
        }
        // An older server omits priority; the last node is held back twice.
        nodes.push(json!({
            "task_id":"held","position":8,"title":"Held","status":"todo",
            "depends_on":["t1","done"]
        }));
        nodes.reverse();
        let graph = json!({
            "nodes": nodes,
            "edges": [{"from":"t2","to":"held","kind":"blocks"}]
        });
        let view = plan_tasks_view(plan, graph);

        assert_eq!(view["plan"]["id"], "pln_1");
        assert!(view["plan"].get("goal").is_none());
        assert_eq!(view["progress"]["tasks_total"], 8);
        for capped in ["active", "blocked", "next"] {
            assert!(view.get(capped).is_none(), "{capped} replaced by tasks");
        }
        let tasks = view["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 9, "done task and >5 open tasks all listed");
        assert_eq!(tasks[0]["task_id"], "done", "sorted by plan position");
        assert_eq!(tasks[0]["status"], "done");
        assert_eq!(tasks[0]["priority"], "p1");
        assert_eq!(tasks[0]["blocked_by"], json!([]));
        assert_eq!(tasks[7]["priority"], "p3");
        assert_eq!(
            tasks[7]["blocked_by"],
            json!([]),
            "done dependency is satisfied"
        );
        assert_eq!(
            tasks[8]["priority"], "p2",
            "missing priority defaults to p2"
        );
        assert_eq!(tasks[8]["depends_on"], json!(["t1", "done"]));
        assert_eq!(tasks[8]["blocked_by"], json!(["t1", "t2"]));
    }

    #[test]
    fn catalogue_includes_required_tools() {
        let names: Vec<&str> = tool_definitions().iter().map(|t| t.name).collect();
        assert!(
            names.len() >= 10,
            "AC-7: must expose ≥10 tools (got {})",
            names.len()
        );
        for required in [
            "daruma_subscribe_project",
            "daruma_inbox_pull",
            "daruma_comment",
            "daruma_reopen",
            "daruma_project_list",
            "daruma_project_create",
            "daruma_project_use",
            "daruma_move_project",
            "daruma_artifact_update",
            "daruma_artifact_commit_write",
            "daruma_artifact_deprecate",
            "daruma_artifact_relation_add",
            "daruma_artifact_relation_remove",
        ] {
            assert!(
                names.contains(&required),
                "missing required tool: {required}"
            );
        }
    }

    #[test]
    fn catalogue_includes_plan_run_tools() {
        let names: Vec<&str> = tool_definitions().iter().map(|t| t.name).collect();
        assert!(
            names.len() >= 44,
            "W3.2: catalogue must have ≥44 tools (got {})",
            names.len()
        );
        for required in [
            // Plan tools
            "daruma_plan_create",
            "daruma_plan_update",
            "daruma_plan_get",
            "daruma_plan_list",
            "daruma_plan_add_task",
            "daruma_plan_remove_task",
            "daruma_plan_reorder",
            "daruma_plan_archive",
            "daruma_plan_delete",
            "daruma_plan_next_task",
            // Run tools
            "daruma_run_start",
            "daruma_run_start_step",
            "daruma_run_finish_step",
            "daruma_run_complete",
            "daruma_run_abort",
            // Claim tools
            "daruma_claim",
            "daruma_release",
            // Work-lease tools
            "daruma_reserve_files",
            "daruma_release_files",
            "daruma_active_work",
            // Project-wide ready pool
            "daruma_ready",
            "daruma_ready_drain",
            // Doctor + file suggestion
            "daruma_doctor",
            "daruma_suggest_files",
            // Session tools (Linear B.1)
            "daruma_session_start",
            "daruma_session_get",
            "daruma_session_list",
            "daruma_session_end",
            "daruma_session_set_plan",
            "daruma_session_artifact",
            "daruma_session_artifacts_list",
            // Signal tools (Linear B.5)
            "daruma_signal_send",
            "daruma_signal_respond",
            // Relation tools (§3.2 W3.2 / AC-9)
            "daruma_link",
            "daruma_unlink",
            "daruma_relations",
        ] {
            assert!(names.contains(&required), "missing W3.2 tool: {required}");
        }
    }

    #[test]
    fn catalogue_includes_document_tools() {
        let names: Vec<&str> = tool_definitions().iter().map(|t| t.name).collect();
        for required in [
            "daruma_doc_create",
            "daruma_doc_get",
            "daruma_doc_append",
            "daruma_doc_replace",
            "daruma_doc_rename",
            "daruma_doc_archive",
            "daruma_doc_list",
        ] {
            assert!(names.contains(&required), "missing PR1 tool: {required}");
        }
    }

    #[test]
    fn catalogue_includes_ai_analyze_complexity() {
        let names: Vec<&str> = tool_definitions().iter().map(|t| t.name).collect();
        assert!(
            names.contains(&"daruma_ai_analyze_complexity"),
            "§3.8.3: missing tool daruma_ai_analyze_complexity in {names:?}"
        );
    }

    #[test]
    fn schemas_are_valid_json() {
        for tool in tool_definitions() {
            let s = serde_json::to_string(&tool.input_schema).unwrap();
            let _: Value = serde_json::from_str(&s).unwrap();
        }
    }

    #[test]
    fn frequently_misused_ids_explain_uuid_sources() {
        let tools = tool_definitions();
        let claim = tools
            .iter()
            .find(|tool| tool.name == "daruma_claim")
            .unwrap();
        let drain = tools
            .iter()
            .find(|tool| tool.name == "daruma_plan_drain_next")
            .unwrap();
        let update = tools
            .iter()
            .find(|tool| tool.name == "daruma_update")
            .unwrap();

        assert_eq!(
            claim.input_schema["properties"]["agent_id"]["format"],
            "uuid"
        );
        assert!(claim.description.contains("daruma_workspace_info"));
        assert_eq!(drain.input_schema["properties"]["run_id"]["format"], "uuid");
        assert!(drain.description.contains("Omit run_id"));
        assert!(update.description.contains("plan-owned"));
        // Agents read tools/list before they ever see an error, so a false
        // hint here costs more than a false error message. There is no Amend*
        // command, no HTTP route and no MCP tool — ADR-0007 specified the path
        // and it was never built. Drop this assert only with the command that
        // makes the advice true.
        assert!(
            !update.description.contains("amended through the plan"),
            "daruma_update advertises a non-existent amend path"
        );
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn full_profile_is_a_superset_of_default() {
        let full: Vec<&str> = tool_definitions_for(ToolProfile::Full)
            .iter()
            .map(|t| t.name)
            .collect();
        let default: Vec<&str> = tool_definitions_for(ToolProfile::Default)
            .iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(full.len(), tool_definitions().len());
        assert!(default.len() < full.len());
        for name in &default {
            assert!(full.contains(name), "default tool {name} missing from full");
        }
    }

    #[test]
    fn default_profile_is_compact_and_workflow_first() {
        let default: Vec<&str> = tool_definitions_for(ToolProfile::Default)
            .iter()
            .map(|t| t.name)
            .collect();
        // Compact: meaningfully smaller than the full catalogue, but still a
        // complete capture→plan→execute→close workflow.
        // assert_eq, not <=: the documented number is what drifted. PROFILES.md
        // claimed 31 while the catalogue held 30 (healthz is listed twice in
        // that table, by section), and nothing machine-checked it. Pinning both
        // directions means removing a tool also forces the doc edit.
        assert_eq!(
            default.len(),
            35,
            "default profile is {} tools — PROFILES.md documents 35; changing \
             the set needs a deliberate budget decision and a doc edit, not a \
             guard bump",
            default.len()
        );
        for required in [
            "daruma_plan_materialize",
            "daruma_list",
            "daruma_get",
            "daruma_search",
            "daruma_comment",
            "daruma_set_status",
            "daruma_complete",
            "daruma_plan_create",
            "daruma_plan_get",
            "daruma_plan_drain_next",
            "daruma_claim",
            "daruma_release",
            "daruma_run_start",
            "daruma_run_complete",
            "daruma_link",
            "daruma_amend_plan_task",
        ] {
            assert!(default.contains(&required), "default must keep {required}");
        }
        // Advanced/destructive surfaces stay out of default.
        for excluded in [
            "daruma_delete",
            "daruma_project_delete",
            "daruma_plan_delete",
            "daruma_history_rollback",
            "daruma_workspacegraph_search",
            "daruma_session_start",
        ] {
            assert!(
                !default.contains(&excluded),
                "{excluded} must not be in the default profile"
            );
        }
    }

    #[test]
    fn every_tool_has_title_metadata_and_unique_name() {
        let tools = tool_definitions();
        let mut seen = std::collections::HashSet::new();
        for t in &tools {
            assert!(!t.title.is_empty(), "{} missing title", t.name);
            assert!(!t.description.is_empty(), "{} missing description", t.name);
            assert!(seen.insert(t.name), "duplicate tool name {}", t.name);
        }
    }

    #[test]
    fn annotations_are_coherent() {
        for t in tool_definitions() {
            if t.annotations.read_only_hint {
                assert!(
                    !t.annotations.destructive_hint,
                    "{} cannot be read-only and destructive",
                    t.name
                );
            }
        }
        let destructive: Vec<&str> = tool_definitions()
            .iter()
            .filter(|t| t.annotations.destructive_hint)
            .map(|t| t.name)
            .collect();
        for expected in [
            "daruma_delete",
            "daruma_project_delete",
            "daruma_plan_archive",
            "daruma_plan_delete",
            "daruma_doc_archive",
            "daruma_unlink",
            "daruma_history_rollback",
        ] {
            assert!(
                destructive.contains(&expected),
                "{expected} must be destructive"
            );
        }
        let open_world: Vec<&str> = tool_definitions()
            .iter()
            .filter(|t| t.annotations.open_world_hint)
            .map(|t| t.name)
            .collect();
        for expected in ["daruma_ai_analyze_complexity"] {
            assert!(
                open_world.contains(&expected),
                "{expected} must be open-world"
            );
        }
    }

    #[test]
    fn serialized_tool_matches_mcp_shape() {
        let tools = tool_definitions();
        let sample = tools.iter().find(|t| t.name == "daruma_list").unwrap();
        let v = serde_json::to_value(sample).unwrap();
        assert!(v.get("inputSchema").is_some(), "inputSchema key");
        assert!(v.get("title").is_some(), "title key");
        let ann = v.get("annotations").expect("annotations key");
        for key in [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ] {
            assert!(ann.get(key).is_some(), "annotations.{key}");
        }
        // Internal catalogue metadata must not leak to clients.
        assert!(v.get("domain").is_none());
        assert!(v.get("profile").is_none());
    }

    #[test]
    fn hidden_tools_are_not_callable_in_default_profile() {
        assert!(tool_hidden_in_profile(
            "daruma_delete",
            ToolProfile::Default
        ));
        assert!(!tool_hidden_in_profile("daruma_list", ToolProfile::Default));
        assert!(!tool_hidden_in_profile("daruma_delete", ToolProfile::Full));
        // Unknown names fall through to the normal unknown-tool error.
        assert!(!tool_hidden_in_profile("frobnicate", ToolProfile::Default));
    }

    #[test]
    fn profile_parse_and_env_resolution() {
        let _guard = crate::test_support::env_lock();
        assert_eq!(ToolProfile::parse("default"), Some(ToolProfile::Default));
        assert_eq!(ToolProfile::parse("FULL"), Some(ToolProfile::Full));
        assert_eq!(ToolProfile::parse("compat"), Some(ToolProfile::Full));
        assert_eq!(ToolProfile::parse("nope"), None);

        std::env::remove_var("DARUMA_MCP_PROFILE");
        assert_eq!(ToolProfile::from_env(), ToolProfile::Default);
        std::env::set_var("DARUMA_MCP_PROFILE", "full");
        assert_eq!(ToolProfile::from_env(), ToolProfile::Full);
        std::env::set_var("DARUMA_MCP_PROFILE", "garbage");
        assert_eq!(ToolProfile::from_env(), ToolProfile::Default);
        std::env::remove_var("DARUMA_MCP_PROFILE");
    }
}

#[cfg(test)]
mod resolver_tests {
    use super::*;

    const TASK: &str = "tsk_01a06cfc-eeb3-7d81-bf24-04b006fe955a";
    const PLAN: &str = "pln_01a06cfc-eeb3-7d81-bf24-04a6a9c527fc";
    const BARE: &str = "01a06cfc-eeb3-7d81-bf24-04b006fe955a";

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    fn err<T: std::fmt::Debug>(r: anyhow::Result<T>) -> String {
        r.unwrap_err().to_string()
    }

    #[test]
    fn task_id_accepts_schema_key_kind_key_and_id() {
        for a in [
            json!({"task_id": TASK}),
            json!({"id": TASK}),
            json!({"id": TASK, "task_id": TASK}),
        ] {
            assert_eq!(resolve_task_id(&args(a.clone()), "task_id").unwrap(), TASK);
            assert_eq!(resolve_task_id(&args(a), "id").unwrap(), TASK);
        }
        // Bare uuids and surrounding whitespace pass through untouched.
        assert_eq!(
            resolve_task_id(&args(json!({"task_id": format!(" {BARE} ")})), "task_id").unwrap(),
            BARE
        );
    }

    #[test]
    fn foreign_prefix_is_rejected_with_its_kind() {
        assert_eq!(
            err(resolve_task_id(&args(json!({"id": PLAN})), "id")),
            format!("`id` = \"{PLAN}\" is a plan id, but this tool needs a task id")
        );
        assert_eq!(
            err(resolve_plan_id(
                &args(json!({"plan_id": "tsk_1"})),
                "plan_id"
            )),
            "`plan_id` = \"tsk_1\" is a task id, but this tool needs a plan id"
        );
        assert!(err(resolve_task_id(
            &args(json!({"task_id": "prj_1"})),
            "task_id"
        ))
        .contains("is a project id"));
        // Slugs that merely start with a prefix word are not ids.
        assert_eq!(
            resolve_doc_id(&args(json!({"doc_id": "rule_engine"})), "doc_id").unwrap(),
            "rule_engine"
        );
    }

    #[test]
    fn generic_id_beside_an_explicit_id_is_ignored() {
        // `id` may name another entity (e.g. a comment) next to `task_id`.
        let a = args(json!({"task_id": TASK, "id": "cmt_1"}));
        assert_eq!(resolve_task_id(&a, "task_id").unwrap(), TASK);
    }

    #[test]
    fn conflicting_explicit_ids_fail() {
        let a = args(json!({"id": "tsk_1", "task_id": "tsk_2"}));
        assert_eq!(
            err(resolve_task_id(&a, "id")),
            "conflicting task ids: `id` = \"tsk_1\", `task_id` = \"tsk_2\""
        );
    }

    #[test]
    fn missing_id_names_aliases_and_the_wrong_kind_sent() {
        assert_eq!(
            err(resolve_plan_id(&args(json!({})), "plan_id")),
            "`plan_id` (string) is required (alias: `id`)"
        );
        assert_eq!(
            err(resolve_doc_id(&args(json!({})), "doc_id")),
            "`doc_id` (string) is required (aliases: `document_id`, `id`)"
        );
        assert_eq!(
            err(resolve_task_id(
                &args(json!({"plan_id": PLAN, "id": ""})),
                "id"
            )),
            "`id` (string) is required (alias: `task_id`); \
             got `plan_id`, which names a plan, not a task"
        );
        assert_eq!(
            err(resolve_run_id(&args(json!({"run_id": 7})), "run_id")),
            "`run_id` must be a string id"
        );
    }

    #[test]
    fn every_kind_has_its_resolver_and_prefix() {
        type Resolver = fn(&Map<String, Value>, &str) -> anyhow::Result<String>;
        let cases: [(Resolver, &str, &str); 9] = [
            (resolve_task_id, "task_id", "tsk_1"),
            (resolve_plan_id, "plan_id", "pln_1"),
            (resolve_doc_id, "doc_id", "doc_1"),
            (resolve_run_id, "run_id", "run_1"),
            (resolve_session_id, "session_id", "ags_1"),
            (resolve_rule_id, "rule_id", "rule_1"),
            (resolve_work_unit_id, "work_unit_id", "wu_1"),
            (resolve_artifact_id, "artifact_id", "art_1"),
            (resolve_relation_id, "relation_id", "artrel_1"),
        ];
        for (resolve, key, value) in cases {
            assert_eq!(resolve(&args(json!({key: value})), key).unwrap(), value);
            assert_eq!(resolve(&args(json!({"id": value})), key).unwrap(), value);
            let foreign = if key == "task_id" { "pln_1" } else { "tsk_1" };
            assert!(
                err(resolve(&args(json!({key: foreign})), key)).contains("but this tool needs"),
                "{key}"
            );
        }
        assert_eq!(
            resolve_relation_id(&args(json!({"relation_id": "rel_1"})), "relation_id").unwrap(),
            "rel_1"
        );
    }

    #[test]
    fn task_ids_accept_array_single_string_and_task_id() {
        assert_eq!(
            resolve_task_ids(&args(json!({"task_ids": ["tsk_1", BARE]})), "task_ids").unwrap(),
            vec!["tsk_1".to_string(), BARE.to_string()]
        );
        assert_eq!(
            resolve_task_ids(&args(json!({"ids": "tsk_1"})), "task_ids").unwrap(),
            vec!["tsk_1".to_string()]
        );
        assert_eq!(
            resolve_task_ids(&args(json!({"task_id": "tsk_1"})), "task_ids").unwrap(),
            vec!["tsk_1".to_string()]
        );
        assert_eq!(
            err(resolve_task_ids(
                &args(json!({"task_ids": ["tsk_1", "pln_2"]})),
                "task_ids"
            )),
            "`task_ids[1]` = \"pln_2\" is a plan id, but this tool needs a task id"
        );
        assert_eq!(
            err(resolve_task_ids(&args(json!({"task_ids": []})), "task_ids")),
            "`task_ids` must list at least one task id"
        );
        assert_eq!(
            err(resolve_task_ids(&args(json!({})), "task_ids")),
            "`task_ids` (array of task ids) is required (aliases: `ids`, `task_id`)"
        );
    }

    #[test]
    fn plan_and_task_ids_discriminate_generic_id_by_prefix() {
        let both = |v: Value| resolve_plan_and_task_ids(&args(v));
        let pair = (PLAN.to_string(), TASK.to_string());
        assert_eq!(
            both(json!({"plan_id": PLAN, "task_id": TASK})).unwrap(),
            pair
        );
        assert_eq!(both(json!({"id": PLAN, "task_id": TASK})).unwrap(), pair);
        assert_eq!(both(json!({"plan_id": PLAN, "id": TASK})).unwrap(), pair);
        // A bare `id` fills the only missing side.
        assert_eq!(
            both(json!({"plan_id": PLAN, "id": BARE})).unwrap(),
            (PLAN.to_string(), BARE.to_string())
        );
        assert_eq!(
            err(both(json!({"id": PLAN}))),
            "`task_id` (string) required; `id` is accepted for one of them \
             (a `pln_`/`tsk_` prefix picks which)"
        );
        assert!(err(both(json!({"plan_id": TASK, "task_id": TASK}))).contains("is a task id"));
    }

    #[test]
    fn run_and_task_pair_uses_the_same_rules() {
        let pair = |v: Value| resolve_id_pair(&args(v), IdKind::Run, IdKind::Task);
        let want = ("run_1".to_string(), "tsk_1".to_string());
        assert_eq!(
            pair(json!({"run_id": "run_1", "task_id": "tsk_1"})).unwrap(),
            want
        );
        assert_eq!(
            pair(json!({"id": "run_1", "task_id": "tsk_1"})).unwrap(),
            want
        );
        assert_eq!(
            pair(json!({"run_id": "run_1", "id": "tsk_1"})).unwrap(),
            want
        );
        assert_eq!(
            err(pair(json!({}))),
            "`run_id` and `task_id` (string) required; `id` is accepted for one of them \
             (a `run_`/`tsk_` prefix picks which)"
        );
        assert!(err(pair(json!({"run_id": "tsk_1", "task_id": "tsk_2"}))).contains("is a task id"));
    }

    #[test]
    fn exact_id_takes_no_alias_but_checks_the_kind() {
        let exact = |v: Value| resolve_exact_id(&args(v), IdKind::WorkUnit, "from_work_unit_id");
        assert_eq!(exact(json!({"from_work_unit_id": "wu_1"})).unwrap(), "wu_1");
        assert_eq!(
            err(exact(json!({"id": "wu_1", "work_unit_id": "wu_1"}))),
            "`from_work_unit_id` (string) is required"
        );
        assert!(err(exact(json!({"from_work_unit_id": "tsk_1"}))).contains("is a task id"));
    }
}
