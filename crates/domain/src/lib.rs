//! Pure domain entities. No I/O, no async.

pub mod activity;
pub mod agent;
pub mod artifact;
pub mod audit_finding;
pub mod comment;
pub mod complexity;
pub mod device;
pub mod document;
pub mod draft_patch;
pub mod evidence;
pub mod external_ref;
pub mod field_ownership;
pub mod handoff;
pub mod pipeline;
pub mod plan;
pub mod project;
pub mod project_settings;
pub mod relation;
pub mod rule;
pub mod run;
pub mod session;
pub mod signal;
pub mod source;
pub mod task;
pub mod work_lease;
pub mod work_unit;

pub use activity::{Activity, Verb};
pub use agent::{Actor, AgentAction, AgentActionKind};
pub use artifact::{
    Artifact, ArtifactRelation, ArtifactRelationKind, ArtifactStatus, NewArtifact, RoleArtifact,
    RoleArtifactStatus,
};
pub use audit_finding::{
    AuditFinding, FindingEntity, FindingSeverity, FindingSource, FindingStatus, NewFinding,
};
pub use comment::{Comment, CommentKind, CommentPatch, NewComment, TransitionComment};
pub use complexity::{ComplexityHint, TaskBrief};
pub use device::Device;
pub use document::{
    ContentLink, ContentState, Document, DocumentKind, DocumentStatus, NewDocument,
};
pub use draft_patch::{AnchorMismatch, AnchoredEdit, DraftPatch, DRAFT_PATCH_KIND};
pub use evidence::{ActorRef, Evidence, EvidenceKind, EvidenceReach, NewEvidence};
pub use external_ref::ExternalRef;
pub use field_ownership::{plan_owned_patch_fields, FieldOwner, TaskField};
pub use handoff::{HandoffContract, HandoffStatus, NewHandoffContract};
pub use pipeline::{
    canonical_status, direct_status_write_allowed, fan_in_blocks, FanIn, PipelinePosition,
    MAX_STAGE_FANOUT, PIPELINE_POSITION_KEY,
};
pub use plan::{
    deserialize_double_option, normalize_source_ref, CanStart, CanStartBlocker, CanStartRule,
    NewPlan, Plan, PlanFanoutWave, PlanGraph, PlanGraphEdge, PlanGraphNode, PlanPatch,
    PlanProgress, PlanProgressSummary, PlanStatus, PlanTask,
};
pub use project::{slugify_title, Project, DEFAULT_TENANT_ID};
pub use project_settings::{
    AutoAppendPatch, AutoAppendSettings, IntakeSourceMode, IntakeSourcePolicy, SourceChannel,
    SourceDeriveRule,
};
pub use relation::{Relation, RelationKind, TaskRelations};
pub use rule::{
    Condition, NewRule, Requirement, Rule, RuleMode, RulePatch, RuleScope, RuleTrigger,
};
pub use run::{Run, RunNote, RunOutcome, RunStatus, RunStep};
pub use session::{
    AgentSession, AgentSessionPlanStep, SessionArtifact, SessionArtifactKind, SessionStepStatus,
};
pub use signal::SignalKind;
pub use source::{SourceInput, SourceNode, SOURCE_CHAIN_MAX};
pub use task::{
    CompletionNote, GitContext, NewTask, Priority, Status, Task, TaskPatch, TriageState,
};
pub use work_lease::{canonical_target_uri, targets_overlap, LeaseMode, WorkLease};
pub use work_unit::{NewWorkUnit, WorkUnit, WorkUnitStatus};
