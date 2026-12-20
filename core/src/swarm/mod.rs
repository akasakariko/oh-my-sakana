//! Frontend-agnostic `/swarm` orchestration.
//!
//! Multi-worker planning, serialized overlapping writes, fresh independent
//! review, verification checks, bounded repair rounds, per-role model routing,
//! cost presets, and shared message board.

pub mod benchmark;
pub mod board;
pub mod config;
pub mod events;
pub mod orchestrator;
pub mod workspace;

#[cfg(test)]
mod tests;

pub use board::{BoardEntry, BoardEntryKind, MessageBoard, NewBoardEntry};
pub use config::{
    parse_swarm_slash_args, resolve_limits, resolve_role_assignments,
    resolve_role_assignments_with_providers, ModelPricing, PauseReason, PresetLimits,
    ResolvedAssignments, RoleAssignment, RoleModelsConfig, RoleUsage, SwarmPreset, SwarmRole,
    SwarmRunOverrides, SwarmSlashAction, SwarmUserConfig, UsageSummary,
};
pub use events::{
    CheckRecord, CheckStatus, FindingSeverity, PlannedCheck, PlannedTask, ReviewFinding,
    ReviewVerdict, RosterEntry, SwarmEvent, SwarmOutcome, SwarmPlan, SwarmReport, TaskRecord,
    TaskStatus, WorkerState,
};
pub use orchestrator::{
    is_inside_swarm, run_swarm_to_completion, start_swarm, start_swarm_with_backend,
    AgentSwarmBackend, BackendError, BoxFuture, CallUsage, PlanOutput, ReviewInput, ReviewOutput,
    StepError, SwarmBackend, SwarmHandle, SwarmRequest, SwarmSnapshot, VerifyOutput, WorkerInput,
    WorkerOutput, SWARM_ENV_GUARD,
};
pub use workspace::{WorkspaceDiff, WorkspaceSnapshot, WriteContention, WriteCoordinator};
