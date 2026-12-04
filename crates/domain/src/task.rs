use daruma_shared::{time, EventId, ProjectId, TaskId, Timestamp};
use serde::{Deserialize, Serialize};

use crate::agent::Actor;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Inbox,
    Todo,
    InProgress,
    /// Work is staged for review/QA but not yet accepted. Non-terminal —
    /// the next transition is typically back to `InProgress` (rework) or
    /// forward to `Done`.
    InReview,
    Done,
    /// Terminal: the work was abandoned (e.g. a `Duplicates` relation
    /// auto-cancels the duplicate side per §3.2/§3.7.2). Distinct from
    /// `Done` so completion metrics don't conflate "shipped" with
    /// "won't do".
    Cancelled,
}

impl Status {
    pub fn is_terminal(self) -> bool {
        matches!(self, Status::Done | Status::Cancelled)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Status::Inbox => "inbox",
            Status::Todo => "todo",
            Status::InProgress => "in_progress",
            Status::InReview => "in_review",
            Status::Done => "done",
            Status::Cancelled => "cancelled",
        }
    }

    /// Parse a stable status discriminant (the `as_str` form). `None` for an
    /// unknown string.
    pub fn parse_str(s: &str) -> Option<Self> {
        Some(match s {
            "inbox" => Status::Inbox,
            "todo" => Status::Todo,
            "in_progress" => Status::InProgress,
            "in_review" => Status::InReview,
            "done" => Status::Done,
            "cancelled" => Status::Cancelled,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    /// Urgent.
    P0,
    /// High.
    P1,
    /// Medium (default).
    #[default]
    P2,
    /// Low.
    P3,
}

impl Priority {
    pub fn as_str(self) -> &'static str {
        match self {
            Priority::P0 => "p0",
            Priority::P1 => "p1",
            Priority::P2 => "p2",
            Priority::P3 => "p3",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageState {
    #[default]
    Pending,
    Accepted,
    Rejected,
}

impl TriageState {
    pub fn as_str(self) -> &'static str {
        match self {
            TriageState::Pending => "pending",
            TriageState::Accepted => "accepted",
            TriageState::Rejected => "rejected",
        }
    }
}

/// Canonical task entity — a projection of the event log.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub project_id: Option<ProjectId>,
    pub title: String,
    pub description: String,
    pub status: Status,
    pub priority: Priority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_state: Option<TriageState>,
    pub due_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// Set on the first non-terminal-to-`InProgress` transition. Stays set
    /// across subsequent reopens (records the original start moment).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Timestamp>,
    /// Set on terminal transition (`TaskClosed`), cleared on `TaskReopened`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<Timestamp>,
    /// Actor who created this task (from `TaskCreated` envelope).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<Actor>,
    /// Actor who last completed/closed this task (from `TaskCompleted`/`TaskClosed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_by: Option<Actor>,
    /// Actor from the last event that changed this task projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<Actor>,
    /// Source event id for the last event that changed this task projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_event_id: Option<EventId>,
    /// Global event sequence for the last event that changed this task projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_event_seq: Option<u64>,
    /// §3.8.10 provenance: id of the upstream event that produced this
    /// task (e.g. the `PlanCreated` event for a plan-derived task, or
    /// an AI-tool envelope). Opaque blob; the producer chooses what to
    /// store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_event_id: Option<EventId>,
    /// Opaque idempotency key from an external source (webhook / importer).
    /// When set, it is unique within the workspace: a repeat `CreateTask` or
    /// plan materialisation carrying the same `external_key` reuses the
    /// existing task instead of spawning a duplicate. `None` for tasks with
    /// no external origin. Serialised as omitted (not `null`) when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_key: Option<String>,
    /// Where the work for this task lives in Git, as reported by the agent
    /// or person doing it (branch, head commit, merge request, repository).
    /// Execution-owned like `due_at`: set through `update_task`, replaced
    /// whole, cleared with `null`. Client-reported provenance, not verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_context: Option<GitContext>,
}

/// Git work context of a task. Every field is optional so a caller can pin
/// just a branch, just a merge request, or the full set; an all-empty
/// context is rejected at validation. `head_sha` is the code anchor when
/// branch names change; `mr_url` is the review surface (PR/MR page).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GitContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mr_url: Option<String>,
}

impl GitContext {
    /// Trim fields, drop empties, and reject shapes that cannot be a Git
    /// context: nothing set, oversized values, control characters, a
    /// `head_sha` that is not 7–64 hex chars, or an `mr_url` that is not an
    /// absolute http(s) URL.
    pub fn normalized(mut self) -> Result<Self, String> {
        fn clean(value: Option<String>, name: &str, max: usize) -> Result<Option<String>, String> {
            let Some(value) = value else { return Ok(None) };
            let value = value.trim();
            if value.is_empty() {
                return Ok(None);
            }
            if value.chars().count() > max {
                return Err(format!(
                    "git_context.{name} is longer than {max} characters"
                ));
            }
            if value.chars().any(char::is_control) {
                return Err(format!("git_context.{name} contains control characters"));
            }
            Ok(Some(value.to_string()))
        }
        self.repo = clean(self.repo, "repo", 512)?;
        self.branch = clean(self.branch, "branch", 256)?;
        self.head_sha = clean(self.head_sha, "head_sha", 64)?;
        self.mr_url = clean(self.mr_url, "mr_url", 2048)?;
        if let Some(sha) = &self.head_sha {
            if sha.len() < 7 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("git_context.head_sha must be 7–64 hex characters".into());
            }
            self.head_sha = Some(sha.to_ascii_lowercase());
        }
        if let Some(url) = &self.mr_url {
            let ok = (url.starts_with("https://") || url.starts_with("http://"))
                && !url.contains(char::is_whitespace);
            if !ok {
                return Err("git_context.mr_url must be an absolute http(s) URL".into());
            }
        }
        if self.repo.is_none()
            && self.branch.is_none()
            && self.head_sha.is_none()
            && self.mr_url.is_none()
        {
            return Err(
                "git_context must set at least one of repo, branch, head_sha, mr_url".into(),
            );
        }
        Ok(self)
    }
}

impl Task {
    /// Build a [`Task`] from a [`NewTask`], filling defaults.
    pub fn from_new(input: NewTask) -> Self {
        let now = time::now();
        Self {
            id: input.id.unwrap_or_default(),
            project_id: input.project_id,
            title: input.title,
            description: input.description.unwrap_or_default(),
            status: input.status.unwrap_or_default(),
            priority: input.priority.unwrap_or_default(),
            triage_state: input.triage_state,
            due_at: input.due_at,
            created_at: now,
            updated_at: now,
            started_at: None,
            completed_at: None,
            created_by: None,
            completed_by: None,
            updated_by: None,
            updated_event_id: None,
            updated_event_seq: None,
            source_event_id: input.source_event_id,
            external_key: input.external_key,
            git_context: None,
        }
    }
}

/// Input for creating a task. Most fields optional.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NewTask {
    /// Request-local names, consumed before materialization emits TaskCreated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<String>,
    /// Structured task-scoped criteria recorded on intake.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptance_criteria: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<TaskId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_state: Option<TriageState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<Timestamp>,
    /// Optional external idempotency key (see [`Task::external_key`]). When
    /// present on `CreateTask` or a task in `MaterializePlan`, a task already
    /// carrying the same key in this workspace is reused (context appended as
    /// a comment) rather than duplicated. Fully optional — omitting it
    /// preserves legacy behaviour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_key: Option<String>,
    /// §3.8.10 provenance (ADR-0007 Q5): the upstream event that produced this
    /// task. `MaterializePlan` sets this to the `PlanCreated` event id so a
    /// plan-derived task points back at its plan's creation; `SplitTask` sets
    /// it to the `TaskSplitGenerated` event id on each child. `None` for other
    /// tasks. The `TaskCreated` projection carries it onto
    /// [`Task::source_event_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_event_id: Option<EventId>,
}

impl NewTask {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            key: None,
            depends_on: Vec::new(),
            blocks: Vec::new(),
            id: None,
            project_id: None,
            title: title.into(),
            description: None,
            status: None,
            priority: None,
            triage_state: None,
            due_at: None,
            external_key: None,
            acceptance_criteria: Vec::new(),
            source_event_id: None,
        }
    }
}

/// Sparse update for an existing task.
///
/// Field semantics:
/// - `None` outer = no change.
/// - `Some(Some(v))` = set to v.
/// - `Some(None)` (for nullable fields) = clear.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TaskPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    /// Three-way: absent = no change, `null` = clear, value = set. Without
    /// the double-option deserializer a stored `null` reads back as "absent"
    /// and an event-log replay would keep the cleared triage value.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::plan::deserialize_double_option"
    )]
    pub triage_state: Option<Option<TriageState>>,
    /// Three-way: absent = no change, `null` = clear, value = set.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::plan::deserialize_double_option"
    )]
    pub due_at: Option<Option<Timestamp>>,
    /// Three-way like `triage_state`: `null` = move to the inbox (no project).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::plan::deserialize_double_option"
    )]
    pub project_id: Option<Option<ProjectId>>,
    /// Replaced whole (`Some(Some(ctx))`) or cleared (`Some(None)`); on the
    /// wire absent = no change, `null` = clear.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::plan::deserialize_double_option"
    )]
    pub git_context: Option<Option<GitContext>>,
    /// ADR-0011 п.2: new pipeline position, stored in the task's
    /// `metadata_json` (not a [`Task`] field). Set only by the
    /// `advance_pipeline` command; `update_task` rejects it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_position: Option<crate::pipeline::PipelinePosition>,
}

impl TaskPatch {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.description.is_none()
            && self.status.is_none()
            && self.priority.is_none()
            && self.triage_state.is_none()
            && self.due_at.is_none()
            && self.project_id.is_none()
            && self.git_context.is_none()
            && self.pipeline_position.is_none()
    }

    pub fn apply(self, task: &mut Task) {
        if let Some(t) = self.title {
            task.title = t;
        }
        if let Some(d) = self.description {
            task.description = d;
        }
        if let Some(s) = self.status {
            task.status = s;
        }
        if let Some(p) = self.priority {
            task.priority = p;
        }
        if let Some(t) = self.triage_state {
            task.triage_state = t;
        }
        if let Some(d) = self.due_at {
            task.due_at = d;
        }
        if let Some(p) = self.project_id {
            task.project_id = p;
        }
        if let Some(g) = self.git_context {
            task.git_context = g;
        }
        task.updated_at = time::now();
    }
}

/// Optional, human- or agent-supplied note attached to a `CompleteTask`
/// command. Backward compatible: omitted by legacy clients, in which case
/// `TaskCompleted` carries `completion_note: None` exactly as before.
///
/// The `actor` triple distinguishes a human-verified completion (`kind="user"`)
/// from an agent self-reported one (`kind="agent"`) at zero extra cost — it is
/// projected from the command's [`Actor`](crate::Actor) by the handler, so the
/// audit trail can tell the two apart (task risk note). Every field is
/// optional so a caller can supply just a `reason`, just a `result_summary`,
/// or the full set.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionNote {
    /// Who recorded the completion — user vs agent (filled by the handler).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<crate::ActorRef>,
    /// Why the task is considered done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What was produced / the outcome summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    /// Free-form acceptance-criteria status (e.g. "3/3 met", "AC2 waived").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_criteria_status: Option<String>,
    /// References to artifacts produced (paths, URLs, doc refs, PR links).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_artifacts: Vec<String>,
}

impl CompletionNote {
    /// True when the note carries nothing beyond a possibly-filled actor — a
    /// caller passed an empty note. Used to avoid persisting noise.
    pub fn is_substantive(&self) -> bool {
        self.reason.is_some()
            || self.result_summary.is_some()
            || self.acceptance_criteria_status.is_some()
            || !self.related_artifacts.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_terminal_covers_done_and_cancelled() {
        // The resolver and relation enforcement rely on this set being
        // exactly {Done, Cancelled}. If you add a new terminal Status,
        // update this test deliberately.
        assert!(!Status::Inbox.is_terminal());
        assert!(!Status::Todo.is_terminal());
        assert!(!Status::InProgress.is_terminal());
        assert!(!Status::InReview.is_terminal());
        assert!(Status::Done.is_terminal());
        assert!(Status::Cancelled.is_terminal());
    }

    #[test]
    fn status_serde_uses_snake_case() {
        // Wire-format contract: serde_json renders snake_case, which is
        // what the storage parse_status and the AI parse_status expect.
        let pairs = [
            (Status::Inbox, "\"inbox\""),
            (Status::Todo, "\"todo\""),
            (Status::InProgress, "\"in_progress\""),
            (Status::InReview, "\"in_review\""),
            (Status::Done, "\"done\""),
            (Status::Cancelled, "\"cancelled\""),
        ];
        for (status, expected) in pairs {
            assert_eq!(serde_json::to_string(&status).unwrap(), expected);
        }
    }

    /// Event-log contract: a patch that clears a nullable field serialises as
    /// `null` and must read back as a clear (`Some(None)`), never as "field
    /// unchanged" (`None`) — otherwise a replay resurrects the cleared value.
    #[test]
    fn patch_clears_survive_serde_roundtrip() {
        let clear = TaskPatch {
            triage_state: Some(None),
            due_at: Some(None),
            project_id: Some(None),
            git_context: Some(None),
            ..TaskPatch::default()
        };
        let json = serde_json::to_value(&clear).unwrap();
        for field in ["triage_state", "due_at", "project_id", "git_context"] {
            assert_eq!(json[field], serde_json::Value::Null, "{field} on the wire");
        }
        let back: TaskPatch = serde_json::from_value(json).unwrap();
        assert_eq!(back, clear);
        assert!(!back.is_empty());

        // Absent stays "no change"; a value stays a set.
        let empty: TaskPatch = serde_json::from_str("{}").unwrap();
        assert!(empty.is_empty());
        let set: TaskPatch = serde_json::from_str(r#"{"triage_state":"accepted"}"#).unwrap();
        assert_eq!(set.triage_state, Some(Some(TriageState::Accepted)));

        let mut task = Task::from_new(NewTask::new("t"));
        task.triage_state = Some(TriageState::Accepted);
        task.project_id = Some(ProjectId::new());
        back.apply(&mut task);
        assert!(task.triage_state.is_none());
        assert!(task.project_id.is_none());
    }
}
