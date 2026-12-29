#[macro_use]
mod macros;
#[macro_use]
mod dry_run;

use std::sync::{Arc, RwLock, RwLockReadGuard};

use foundry_sdk::task_block::TaskBlockResult;

mod agent_helpers;
mod branch_guard;
mod change_detection;
mod checkout_sync;
mod digest_io;
mod event_builders;
mod execution;
mod task_workspace;

pub(crate) use dry_run::SimulatedSuccess;

pub(super) use agent_helpers::{
    AgentBlockSpec, CodingAgentSpec, ReadOnlyAgentSpec, chain_agent_provider, chain_stage_provider,
    extract_json, fold_agent_outcome, invoke_agent, invoke_coding_agent, invoke_reasoning_agent,
    invoke_summary_agent, json_output_prompt, match_agent_text_outcome, parse_agent_json,
    parse_agent_provider, resolve_agent_file, with_initiative_context, with_single_turn_discipline,
};
// The prompts assert their own closing rule; nothing in production reads the
// constant directly (`with_single_turn_discipline` applies it).
#[cfg(test)]
pub(super) use agent_helpers::SINGLE_TURN_JSON_DISCIPLINE;
pub(super) use digest_io::{
    DigestWrite, plural, render_agent_body_digest, today_dated_path, write_digest_and_emit,
};
pub(super) use event_builders::{
    build_agent_remediation_result, build_gate_result_from_payload, dry_run_execution_event,
    dry_run_remediation_event, emit_event_result, emit_result, event_from_infallible_payload,
    event_from_payload, execution_completed_event, format_gates_context, single_event_result,
};
pub(super) use execution::{ExecutionContext, execute_agent_block};

/// Bundles the three fields every block `execute()` extracts from the trigger event.
///
/// Use [`TriggerContext::from_trigger`] to populate it, then destructure immediately:
/// ```ignore
/// let TriggerContext { project, throttle, payload } = TriggerContext::from_trigger(trigger);
/// ```
pub(super) struct TriggerContext {
    pub project: String,
    pub throttle: foundry_sdk::throttle::Throttle,
    pub payload: serde_json::Value,
    /// The trace this block is running inside.
    ///
    /// Blocks forward it into every agent invocation so the session's token
    /// spend lands in the workflow that incurred it. Without it, cost can only
    /// be attributed to a project and a timestamp — ambiguous the moment two
    /// runs on one project overlap.
    pub trace_id: Option<String>,
}

impl TriggerContext {
    pub fn from_trigger(trigger: &foundry_sdk::event::Event) -> Self {
        Self {
            project: trigger.project.clone(),
            throttle: trigger.throttle,
            payload: trigger.payload.clone(),
            trace_id: trigger.trace_id.clone(),
        }
    }
}

/// Look up a project in the registry, returning the entry or a not-found failure result.
///
/// Replaces the two-phase pattern of cloning `Option<ProjectEntry>` before `Box::pin`
/// and then unwrapping inside the async block.
fn require_project(
    registry: &foundry_sdk::registry::Registry,
    project: &str,
) -> Result<foundry_sdk::registry::ProjectEntry, TaskBlockResult> {
    registry.find_project(project).cloned().ok_or_else(|| {
        tracing::warn!(project = %project, "project not found in registry");
        TaskBlockResult::project_not_found(project)
    })
}

/// Acquire a read guard on the registry, returning a descriptive error instead of panicking
/// when the lock is poisoned.
///
/// Lock poisoning occurs when a writer panicked while holding the write guard. Using this
/// helper instead of `.expect("registry lock poisoned")` means the daemon continues serving
/// other events rather than aborting on the affected block.
fn read_registry(
    registry: &Arc<RwLock<foundry_sdk::registry::Registry>>,
) -> anyhow::Result<RwLockReadGuard<'_, foundry_sdk::registry::Registry>> {
    foundry_sdk::error::read_lock(registry, "registry")
}

mod advance_campaign;
mod assess_project;
mod audit_main_branch;
mod audit_release_tag;
mod carry_campaign_work;
mod check_charter;
mod check_pipeline;
mod classify_dependency_updates;
mod cleanup_branches;
mod complete_project_run;
mod create_plan;
mod direct_prompt;
mod dispose_campaign_work;
mod dispose_cancelled_work;
mod execute_maintain;
mod execute_plan;
mod finalize_task;
mod generate_summary;
mod git_ops;
mod greet;
mod install;
mod observe_commits;
mod observe_events;
mod plan_major_upgrades;
mod push_guard;
mod release;
mod remediate;
mod remediate_pipeline;
mod remediate_supply_chain;
mod request_campaign_advance;
mod resolve_gates;
mod retry_execution;
mod review_task;
mod route_gate_result;
mod route_project;
mod route_validation_result;
mod run_guard;
mod run_preflight_gates;
mod run_verify_gates;
mod scan;
mod scan_supply_chain;
mod scout_drift;
mod steer_initiative;
mod strategic_assess;
mod strategic_loop;
mod summarize_commits;
mod summarize_events;
mod summarize_result;
mod supply_chain_fixers;
mod suppression_guard;
mod surface_campaign_terminal;
mod triage_assessment;
pub mod triage_core;
mod triage_maintenance;
mod validate;
mod watch_pipeline;
mod work_disposal;
mod work_ledger;
mod work_supersession;
mod write_commit_digest;
mod write_ops_digest;
mod write_supply_chain_digest;
mod write_triage_digest;

pub use advance_campaign::AdvanceCampaign;
pub use assess_project::AssessProject;
pub use audit_main_branch::AuditMainBranch;
pub use audit_release_tag::AuditReleaseTag;
pub use carry_campaign_work::SettleCarriedCampaignWork;
pub use check_charter::CheckCharter;
pub use check_pipeline::CheckPipeline;
pub use classify_dependency_updates::ClassifyDependencyUpdates;
pub use cleanup_branches::CleanupBranches;
pub use complete_project_run::CompleteProjectRun;
pub use create_plan::CreatePlan;
pub use direct_prompt::DirectPrompt;
pub use dispose_campaign_work::DisposeCampaignWork;
pub use dispose_cancelled_work::DisposeCancelledWork;
pub use execute_maintain::ExecuteMaintain;
pub use execute_plan::ExecutePlan;
pub use finalize_task::FinalizeTask;
pub use generate_summary::GenerateSummary;
pub use git_ops::CommitAndPush;
pub use greet::{ComposeGreeting, DeliverGreeting};
pub use install::InstallLocally;
pub use observe_commits::ObserveCommits;
pub use observe_events::ObserveEvents;
pub use plan_major_upgrades::PlanMajorUpgrades;
pub use release::{CutRelease, ExecuteRelease};
pub use remediate::RemediateVulnerability;
pub use remediate_pipeline::RemediatePipeline;
pub use remediate_supply_chain::{RemediateSupplyChain, supply_chain_remediation_enabled};
pub use request_campaign_advance::RequestCampaignAdvance;
pub use resolve_gates::ResolveGates;
pub use retry_execution::RetryExecution;
pub use review_task::ReviewTask;
pub use route_gate_result::RouteGateResult;
pub use route_project::RouteProjectWorkflow;
pub use route_validation_result::RouteValidationResult;
pub use run_preflight_gates::RunPreflightGates;
pub use run_verify_gates::RunVerifyGates;
pub use scan::ScanDependencies;
pub use scan_supply_chain::ScanSupplyChain;
pub use scout_drift::ScoutDrift;
pub use steer_initiative::{
    ApplyInitiativeAction, RecordInitiativeTaskResult, RequestInitiativeAdvance, SteerInitiative,
};
pub use steer_initiative::{
    capture_initiative_external_context, capture_initiative_external_context_with,
    validate_steering_external_context, validate_steering_external_context_with,
};
pub use steer_initiative::{steering_eligible_members, steering_readiness};
pub use strategic_assess::StrategicAssessor;
pub use strategic_loop::StrategicLoopController;
pub use summarize_commits::SummarizeCommits;
pub use summarize_events::SummarizeEvents;
pub use summarize_result::SummarizeResult;
pub use surface_campaign_terminal::SurfaceCampaignTerminal;
pub use triage_assessment::TriageAssessment;
pub use triage_maintenance::TriageMaintenance;
pub use validate::ValidateProject;
pub use watch_pipeline::WatchPipeline;
pub use work_ledger::{
    ADMITTED_WORK_ITEM_KEY, SettleFailedDispatch, SettleWorkItem, awaits_admission,
    item_from_dispatch, queued_reason,
};
pub use write_commit_digest::WriteCommitDigest;
pub use write_ops_digest::WriteOpsDigest;
pub use write_supply_chain_digest::WriteSupplyChainDigest;
pub use write_triage_digest::WriteTriageDigest;

// Per-block unit-test fixtures (Engine-free). The full-chain integration tests
// and their Engine-based register helper live in the host crate (foundryd) to
// avoid a blocks↔engine dependency cycle. See `foundryd::chain_tests`.
#[cfg(test)]
mod test_helpers;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use foundry_sdk::registry::Registry;

    use super::read_registry;

    fn empty_registry() -> Arc<RwLock<Registry>> {
        Arc::new(RwLock::new(Registry {
            version: 2,
            projects: vec![],
        }))
    }

    #[test]
    fn read_registry_returns_err_when_poisoned() {
        let registry = empty_registry();
        let r2 = Arc::clone(&registry);
        let _ = std::thread::spawn(move || {
            let _guard = r2.write().unwrap();
            panic!("intentional poison");
        })
        .join();
        let result = read_registry(&registry);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("poisoned"));
    }
}

mod work_reconcile;
pub use work_reconcile::ReconcileWork;
