//! What a failed maintenance run's stored trace proves about the project.
use foundry_sdk::{
    event::EventType,
    gates::GateResult,
    payload::{GateVerificationCompletedPayload, PreflightCompletedPayload},
    trace::ProcessResult,
    workflow::WorkflowType,
};

/// How much of a gate's output a repair objective carries.
const OUTPUT_LIMIT: usize = 3000;

/// One required gate that failed, with the end of what it printed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GateFailure {
    pub command: String,
    pub output: String,
}

/// Why a maintenance run failed, as far as its trace says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RunFailure {
    /// The maintenance workflow executed and required gates still failed.
    AfterMaintenance(Vec<GateFailure>),
    /// Required gates failed and the maintenance workflow never verified them.
    WithoutMaintenance(Vec<GateFailure>),
    /// No gate explains it: a login, the network, a lost trace.
    NoGate,
}

/// The required gates that ran and failed. The verification of a session that
/// failed reports a stand-in with no command; that is not a gate's verdict.
fn failed_gates(results: &[GateResult]) -> Vec<GateFailure> {
    results
        .iter()
        .filter(|gate| gate.required && !gate.passed && !gate.command.trim().is_empty())
        .map(|gate| {
            let skipped = gate.output.chars().count().saturating_sub(OUTPUT_LIMIT);
            GateFailure {
                command: gate.command.clone(),
                output: gate.output.chars().skip(skipped).collect(),
            }
        })
        .collect()
}

/// `GateVerificationCompleted` with workflow `maintain` is the proof: it
/// follows the maintenance agent's session, and the last one carries the
/// verdict after every retry.
pub(super) fn run_failure(trace: &ProcessResult) -> RunFailure {
    let verified: Vec<GateVerificationCompletedPayload> =
        trace.parsed_events_of(EventType::GateVerificationCompleted).collect();
    let maintain = WorkflowType::Maintain.as_str();
    if let Some(last) = verified.iter().rfind(|gates| gates.workflow == maintain) {
        let gates = failed_gates(&last.results);
        return if last.required_passed || gates.is_empty() {
            RunFailure::NoGate
        } else {
            RunFailure::AfterMaintenance(gates)
        };
    }
    let gates = verified.last().map_or_else(
        || {
            trace
                .parsed_events_of::<PreflightCompletedPayload>(EventType::PreflightCompleted)
                .last()
                .map(|gates| failed_gates(&gates.results))
                .unwrap_or_default()
        },
        |last| failed_gates(&last.results),
    );
    if gates.is_empty() {
        RunFailure::NoGate
    } else {
        RunFailure::WithoutMaintenance(gates)
    }
}
