use foundry_sdk::files::FileProbe as _;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use foundry_sdk::task_block::TaskBlockResult;

use crate::gateway::{
    AgentAccess, AgentGateway, AgentOutcome, AgentProvider, AgentRequest, ModelTier,
    ReasoningEffort,
};

/// Resolve the agent file path from the registry agent name.
///
/// Convention: `~/.claude/agents/{agent}.md`. Returns `None` when the name is
/// empty or the file does not exist — callers fall back to the default agent.
pub(crate) fn resolve_agent_file(agent_name: &str) -> Option<PathBuf> {
    if agent_name.is_empty() {
        return None;
    }
    agent_file_under(&user_home()?, agent_name)
}

#[cfg(not(test))]
fn user_home() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(PathBuf::from)
}

/// Tests see no home, so the host's installed agents cannot change a result.
#[cfg(test)]
fn user_home() -> Option<PathBuf> {
    None
}

fn agent_file_under(home: &Path, agent_name: &str) -> Option<PathBuf> {
    let path = home.join(".claude").join("agents").join(format!("{agent_name}.md"));
    if path.present() { Some(path) } else { None }
}

/// Parse a per-request agent provider override from its string form. Returns
/// `None` when absent or unparseable, so the routing gateway falls back to the
/// daemon default. Use this with a typed payload's `chain.agent_provider`.
pub(crate) fn parse_agent_provider(s: Option<&str>) -> Option<AgentProvider> {
    s.and_then(|s| s.parse().ok())
}

/// Extract a per-request agent provider override from a raw trigger payload's
/// chain context (the `agent_provider` field forwarded through the
/// iterate/maintain chain). Use this when the block holds the raw
/// `serde_json::Value` payload rather than a typed struct.
pub(crate) fn chain_agent_provider(payload: &serde_json::Value) -> Option<AgentProvider> {
    parse_agent_provider(payload.get("agent_provider").and_then(serde_json::Value::as_str))
}

/// Resolve this block's stage before the legacy chain provider.
pub(crate) fn chain_stage_provider(
    payload: &serde_json::Value,
    stage: foundry_sdk::gateway::AgentStage,
) -> Option<AgentProvider> {
    parse_agent_provider(
        payload
            .get("providers")
            .and_then(|map| map.get(stage.as_str()))
            .and_then(serde_json::Value::as_str),
    )
    .or_else(|| chain_agent_provider(payload))
}

/// Shared engineering guidance for initiative boundaries, used by steering,
/// formation, execution and review without prescribing a test framework.
pub(crate) const INITIATIVE_CONTRACT_GUIDANCE: &str = "CONTRACT TESTING: A library distributed through a package registry self-validates its readiness for distribution: its own tests consume it the way a user would, through its public API and packaged artifact, against its contract documents and fixtures, and a fresh consumer install verifies the release. Do not require dependents to build or verify against an unreleased library, and do not require one library to verify against another's executable snapshot; dependents verify when they adopt a released version, in their own work. For changed boundaries between running applications or services in different repositories, producer and consumer must verify the same identifiable, versioned executable contract set. Preserve supported old/new versions; test semantics, optional fields and error behavior. Report contract version or hash, tested commits and both verification commands and results. Matching schemas, or mocks each side writes independently of the other, do not prove that two services agree; derive cross-service test doubles from the verified contract set. Passing both sides establishes compatibility for the declared cases and versions; retain customer-outcome checks beyond the contract. Add or relay missing verification work. Write only in this task's authorized repository; coordinate other-side changes as separate initiative work.";

/// Shared test-design rule for every stage that designs, writes or judges
/// tests: campaign formation (standalone and initiative), task execution,
/// task review and initiative steering.
///
/// "Real boundary" in earlier prompts was read as "real network": campaigns
/// for the Mojentic ports built suites on hand-written local HTTP servers with
/// wall-clock assertions, and their CI hung for hours. The boundary is the
/// project's public API; I/O below it is stubbed in process. Paired
/// service-to-service contract verification ([`INITIATIVE_CONTRACT_GUIDANCE`])
/// is a separate rule and is not narrowed by this one.
///
/// Temporal and ordering coupling is named explicitly (Stacey, 2026-10-19:
/// "Clock time must be simulated. Tests must not be temporally coupled."), and
/// the internal seams that remove coupling are pre-authorized. Campaigns for
/// mojentic-sw and mojentic-ex stopped repeatedly to ask the owner whether
/// they could add a clock, transport or initializer seam; that question has
/// one answer, so no stage escalates on it.
pub(crate) const TEST_DESIGN_GUIDANCE: &str = "TEST DESIGN: The real boundary is the project's public API, used the way a caller uses it; it is never a real network. Unit and library tests drive that API with in-process test doubles at the I/O boundary: a stub transport (for example URLProtocol, a Req test adapter or plug, or a mock HTTP client), a fake gateway, and an injected clock and sleeper. They do not open real sockets or local servers, call external services, assert wall-clock thresholds, or sleep for real time. Tests must not be temporally coupled: a test is temporally coupled when its outcome depends on real elapsed time, scheduling or ordering, such as real sleeps, wall-clock deadlines, real timeouts racing work, assertions on measured duration, or which of two concurrent outcomes happens first, including tests that share state and depend on parallel scheduling. The remedy: code reads time only through an injected clock, tests set and advance that clock, and a test orders concurrent outcomes explicitly. A test double at the gateway or transport boundary is valid proof; mocking library internals is not. Objectives, evidence requirements and reviews must not demand real servers, sockets, live services or wall-clock timing. New or changed tests that break these rules are a defect, except in a suite the project's own guidance (AGENTS.md or its gate file) designates as integration or end-to-end, such as a Playwright UAT repository; that suite alone keeps real infrastructure. SEAMS ARE PRE-AUTHORIZED: adding an internal (non-public) injection seam for a clock, sleeper, transport or scheduler to remove real network or temporal or ordering coupling is in scope and needs no owner decision, provided the public API and default production behaviour are unchanged and no dependency is added. It is never grounds to block on a decision, ask the owner or escalate. A public API change still needs explicit license from the objective. Paired producer/consumer contract verification between running services is unchanged.";

/// The phrases of [`TEST_DESIGN_GUIDANCE`] that pre-authorize coupling-removal
/// seams. Every stage's prompt test asserts them, so a stage that stops
/// carrying the authorization fails its own test.
#[cfg(test)]
pub(crate) const SEAM_AUTHORIZATION_PHRASES: [&str; 5] = [
    "adding an internal (non-public) injection seam for a clock, sleeper, transport or scheduler",
    "to remove real network or temporal or ordering coupling is in scope and needs no owner decision",
    "the public API and default production behaviour are unchanged and no dependency is added",
    "It is never grounds to block on a decision, ask the owner or escalate",
    "A public API change still needs explicit license from the objective",
];

/// Foundry-owned brief identity and findings carried by the chain. The
/// formation bounds findings before dispatch, and executors see the same
/// records when a preserved task resumes.
pub(crate) fn with_initiative_context(prompt: &str, payload: &serde_json::Value) -> String {
    let mut context = String::new();
    if let Some(brief) = payload.get("initiative_brief").filter(|value| !value.is_null()) {
        let _ = write!(
            context,
            "\n\nINITIATIVE BRIEF (read this Foundry-owned path; verify its recorded hash):\n{brief}"
        );
    }
    if let Some(findings) = payload
        .get("initiative_findings")
        .and_then(serde_json::Value::as_array)
        .filter(|findings| !findings.is_empty())
    {
        context.push_str(
            "\n\nFINDINGS FROM THE INITIATIVE (ids remain attached to this objective):\n",
        );
        for finding in findings {
            let _ = writeln!(context, "{finding}");
        }
    }
    if payload
        .get("initiative")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|name| !name.is_empty())
        || !context.is_empty()
    {
        let _ = write!(context, "\n\n{INITIATIVE_CONTRACT_GUIDANCE}");
    }
    format!("{prompt}{context}")
}

/// Standing turn discipline for every prompt whose answer is parsed as typed
/// JSON.
///
/// A print-mode agent session gets exactly one turn and never receives a task
/// notification. Two observed runs ended their turn saying they were waiting
/// for a backgrounded command to notify them; both produced prose instead of a
/// verdict, and the blocks that parse those answers failed on a non-result —
/// one cycle was preserved as a defect it did not have, one campaign
/// escalated. Append this with [`with_single_turn_discipline`] so the rule is
/// worded once.
pub(crate) const SINGLE_TURN_JSON_DISCIPLINE: &str = "SINGLE NON-INTERACTIVE TURN. You get exactly one turn and no notification will ever reach you. Never start a command in the background (never use the Bash tool's run_in_background option) and never end your turn waiting for a completion notification — none will arrive, and the turn will be read as your final answer. Run every command to completion in the foreground, then answer. Your answer must end with the required JSON object; ending the turn without it is a failure.";

/// Append [`SINGLE_TURN_JSON_DISCIPLINE`] to a prompt.
pub(crate) fn with_single_turn_discipline(prompt: &str) -> String {
    format!("{prompt}\n\n{SINGLE_TURN_JSON_DISCIPLINE}")
}

/// Configuration for an agent invocation within a task block.
///
/// Pass to [`invoke_agent`] to handle request construction, invocation,
/// outcome conversion, and tracing.
pub(crate) struct AgentBlockSpec {
    pub prompt: String,
    pub working_dir: PathBuf,
    pub access: AgentAccess,
    /// Which model tier the block wants.
    pub tier: ModelTier,
    /// How much reasoning effort the block wants.
    pub effort: ReasoningEffort,
    pub agent_file: Option<PathBuf>,
    /// Per-request provider override (from the run's chain context). `None`
    /// means the routing gateway uses the daemon default.
    pub provider: Option<AgentProvider>,
    /// Environment applied only to the invoked agent process.
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
    /// Trace this invocation belongs to, from the block's triggering event.
    /// Carries the session's token spend into the workflow that incurred it.
    pub trace_id: Option<String>,
    /// Whether this block parses the answer as a typed JSON object. Set it
    /// whenever the prompt ends with [`SINGLE_TURN_JSON_DISCIPLINE`]: it is
    /// what licenses the gateway to resume the session once when the turn
    /// ends without the required object.
    pub requires_json: bool,
}

/// Invoke an agent with the given spec, returning the outcome.
///
/// Encapsulates `AgentRequest` construction, `AgentGateway::invoke`,
/// `AgentOutcome::from_response`, and tracing.
pub(crate) async fn invoke_agent(
    agent: &dyn AgentGateway,
    spec: AgentBlockSpec,
    trace_label: &str,
    project: &str,
) -> AgentOutcome {
    let request = AgentRequest {
        prompt: spec.prompt,
        project: project.to_string(),
        working_dir: spec.working_dir,
        access: spec.access,
        tier: spec.tier,
        effort: spec.effort,
        agent_file: spec.agent_file,
        provider: spec.provider,
        env: spec.env,
        timeout: spec.timeout,
        trace_id: spec.trace_id,
        requires_json: spec.requires_json,
    };
    tracing::info!(project = %project, "{trace_label}: invoking agent");
    let response = agent.invoke(&request).await;
    let outcome = AgentOutcome::from_response(response);
    if let AgentOutcome::Unavailable { ref error } = outcome {
        tracing::warn!(project = %project, error = %error, "{trace_label}: agent unavailable");
    }
    outcome
}

/// Parameters for a coding-agent invocation.
///
/// Pass to [`invoke_coding_agent`] — the `Full`/`Balanced`/`Medium` profile
/// is applied automatically.
#[derive(Clone)]
pub(crate) struct CodingAgentSpec {
    pub working_dir: PathBuf,
    pub prompt: String,
    pub agent_file: Option<PathBuf>,
    pub provider: Option<AgentProvider>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
    /// Trace this invocation belongs to, from the block's triggering event.
    pub trace_id: Option<String>,
    /// The session's scratch directory, outside the repository
    /// ([`crate::scratch`]). The agent is told its path and receives it as
    /// `FOUNDRY_SCRATCH_DIR`.
    pub scratch_dir: PathBuf,
}

/// What every coding session is told about where its scratch and command
/// logs go: the absolute scratch path, never a path in the repository.
pub(crate) fn scratch_prompt(scratch: &Path) -> String {
    let dir = scratch.display();
    format!(
        "\n\nSCRATCH DIRECTORY: {dir} is this session's scratch directory, outside the repository (also in $FOUNDRY_SCRATCH_DIR). Write logs, screenshots, harness output and other run evidence there, not in the repository. Do not create a .foundry/ directory in the repository: nothing under .foundry/ ever lands.\nCOMMAND OUTPUT: run verbose builds/tests through `foundry capture -- <command> [args]`. It writes complete logs to {dir}/logs, prints their absolute paths, returns the actual exit code, and emits a bounded failure tail. For shell pipelines use `foundry capture -- sh -c '...'` with pipefail where supported. Keep source reads scoped to relevant slices."
    )
}

/// Invoke an agent with `Full` access at the `Balanced` tier and `Medium`
/// effort — the general-purpose coding profile.
///
/// Convenience wrapper around [`invoke_agent`] for the common pattern used by
/// execution blocks (`ExecutePlan`, `ExecuteMaintain`, `RemediatePipeline`, `RetryExecution`).
pub(crate) async fn invoke_coding_agent(
    agent: &dyn AgentGateway,
    project: &str,
    spec: CodingAgentSpec,
    trace_label: &str,
) -> AgentOutcome {
    let mut env = spec.env;
    env.push((
        foundry_sdk::paths::SCRATCH_DIR_ENV.into(),
        spec.scratch_dir.to_string_lossy().into_owned(),
    ));
    invoke_agent(
        agent,
        AgentBlockSpec {
            prompt: format!("{}{}", spec.prompt, scratch_prompt(&spec.scratch_dir)),
            working_dir: spec.working_dir,
            access: AgentAccess::Full,
            tier: ModelTier::Balanced,
            effort: ReasoningEffort::Medium,
            agent_file: spec.agent_file,
            provider: spec.provider,
            env,
            timeout: spec.timeout,
            trace_id: spec.trace_id,
            requires_json: false,
        },
        trace_label,
        project,
    )
    .await
}

/// Extract and parse a JSON object from agent output.
///
/// Returns `None` if no valid JSON object is found. Prefers the final fenced
/// JSON object when present, then falls back to the last structurally valid
/// bare JSON object embedded in surrounding prose.
pub(crate) fn parse_agent_json(output: &str) -> Option<serde_json::Value> {
    match serde_json::from_str::<serde_json::Value>(&extract_json(output)) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!(error = %e, "agent output was not valid JSON; treating as no structured result");
            None
        }
    }
}

pub(crate) fn extract_json(s: &str) -> String {
    extract_last_fenced_json_object(s)
        .or_else(|| extract_last_structural_json_object(s))
        .unwrap_or_else(|| s.to_string())
}

fn extract_last_fenced_json_object(s: &str) -> Option<String> {
    let mut candidates = Vec::new();
    let mut remaining = s;

    while let Some(open) = remaining.find("```") {
        let after_open = &remaining[open + 3..];
        let content_start = after_open.find('\n').map_or(0, |newline| newline + 1);
        let content = &after_open[content_start..];
        let Some(close) = content.find("```") else {
            break;
        };
        candidates.push(content[..close].trim().to_string());
        remaining = &content[close + 3..];
    }

    candidates.into_iter().rev().find(|candidate| {
        serde_json::from_str::<serde_json::Value>(candidate).is_ok_and(|value| value.is_object())
    })
}

fn extract_last_structural_json_object(s: &str) -> Option<String> {
    let mut last_valid = None;
    let mut object_start = None;
    let mut depth = 0_u32;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in s.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }

        match ch {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    object_start = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                if depth == 0 {
                    continue;
                }
                depth -= 1;
                if depth == 0
                    && let Some(start) = object_start.take()
                {
                    let candidate = &s[start..=idx];
                    if serde_json::from_str::<serde_json::Value>(candidate)
                        .is_ok_and(|value| value.is_object())
                    {
                        last_valid = Some(candidate.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    last_valid
}

/// Parameters for a read-only observer agent invocation.
///
/// Pass to [`invoke_reasoning_agent`] or [`invoke_summary_agent`] — the
/// access/tier/effort profile is applied automatically by the wrapper.
pub(crate) struct ReadOnlyAgentSpec {
    pub working_dir: PathBuf,
    pub prompt: String,
    pub agent_file: Option<PathBuf>,
    pub provider: Option<AgentProvider>,
    pub timeout: Duration,
    /// Trace this invocation belongs to, from the block's triggering event.
    pub trace_id: Option<String>,
    /// Whether this block parses the answer as a typed JSON object. Set it
    /// whenever the prompt ends with [`SINGLE_TURN_JSON_DISCIPLINE`] — which
    /// [`json_output_prompt`] and [`with_single_turn_discipline`] both append.
    /// It is what licenses the gateway to resume the session once when the
    /// turn ends without the required object; an observer whose answer is
    /// prose leaves it `false`.
    pub requires_json: bool,
}

/// Invoke an agent with `ReadOnly` access at the `Deep` tier and `High`
/// effort — the reasoning/assessment observer profile.
///
/// Convenience wrapper around [`invoke_agent`] for observer blocks that need
/// deep analysis without writing files (`ScoutDrift`, `AssessProject`,
/// `StrategicAssessor`, `SummarizeCommits`, `SummarizeEvents`).
pub(crate) async fn invoke_reasoning_agent(
    agent: &dyn AgentGateway,
    project: &str,
    spec: ReadOnlyAgentSpec,
    trace_label: &str,
) -> AgentOutcome {
    invoke_agent(
        agent,
        AgentBlockSpec {
            prompt: spec.prompt,
            working_dir: spec.working_dir,
            access: AgentAccess::ReadOnly,
            tier: ModelTier::Deep,
            effort: ReasoningEffort::High,
            agent_file: spec.agent_file,
            provider: spec.provider,
            env: Vec::new(),
            timeout: spec.timeout,
            trace_id: spec.trace_id,
            requires_json: spec.requires_json,
        },
        trace_label,
        project,
    )
    .await
}

/// Invoke an agent with `ReadOnly` access at the `Fast` tier and `Low`
/// effort — the lightweight summary/triage observer profile.
///
/// Convenience wrapper around [`invoke_agent`] for observer blocks that need
/// a quick, cheap read-only call (`AssessProject` naming, `SummarizeResult`,
/// `TriageAssessment`).
pub(crate) async fn invoke_summary_agent(
    agent: &dyn AgentGateway,
    project: &str,
    spec: ReadOnlyAgentSpec,
    trace_label: &str,
) -> AgentOutcome {
    invoke_agent(
        agent,
        AgentBlockSpec {
            prompt: spec.prompt,
            working_dir: spec.working_dir,
            access: AgentAccess::ReadOnly,
            tier: ModelTier::Fast,
            effort: ReasoningEffort::Low,
            agent_file: spec.agent_file,
            provider: spec.provider,
            env: Vec::new(),
            timeout: spec.timeout,
            trace_id: spec.trace_id,
            requires_json: spec.requires_json,
        },
        trace_label,
        project,
    )
    .await
}

/// Carry type returned to non-success closures in [`fold_agent_outcome`].
///
/// `unavailable` distinguishes a hard infrastructure failure (`Unavailable`)
/// from a soft agent-side failure (`AgentFailed`), letting callers choose
/// different fallbacks for each case when needed.
pub(crate) struct AgentNonSuccess {
    pub error: String,
    pub unavailable: bool,
}

/// Fold an [`AgentOutcome`] into a single value `T`.
///
/// - `Success { stdout }` → `on_success(stdout)`.
/// - `AgentFailed { stderr, .. }` → logs a `tracing::warn!` then calls
///   `on_nonsuccess(AgentNonSuccess { error: stderr, unavailable: false })`.
/// - `Unavailable { error }` → calls
///   `on_nonsuccess(AgentNonSuccess { error, unavailable: true })`.
///
/// This owns the standard warn + dispatch pattern that the eight observer/summary
/// blocks each previously hand-rolled as a three-arm `match`.
pub(crate) fn fold_agent_outcome<T>(
    outcome: AgentOutcome,
    project: &str,
    trace_label: &str,
    on_success: impl FnOnce(String) -> T,
    on_nonsuccess: impl FnOnce(AgentNonSuccess) -> T,
) -> T {
    match outcome {
        AgentOutcome::Success { stdout } => on_success(stdout),
        AgentOutcome::AgentFailed { stderr, .. } => {
            tracing::warn!(project = %project, stderr = %stderr, "{trace_label} failed");
            on_nonsuccess(AgentNonSuccess {
                error: stderr,
                unavailable: false,
            })
        }
        AgentOutcome::Unavailable { error } => on_nonsuccess(AgentNonSuccess {
            error,
            unavailable: true,
        }),
    }
}

/// Build a prompt that ends with the standard JSON-output envelope.
///
/// Appends `"\n\nOutput ONLY valid JSON in this exact format, nothing else:\n{schema_block}"`
/// to `preamble`, giving assessment blocks a single place to spell the
/// sentinel, then closes with [`SINGLE_TURN_JSON_DISCIPLINE`].
pub(crate) fn json_output_prompt(preamble: &str, schema_block: &str) -> String {
    with_single_turn_discipline(&format!(
        "{preamble}\n\nOutput ONLY valid JSON in this exact format, nothing else:\n{schema_block}"
    ))
}

/// Match an agent outcome into text output plus a success flag, or return a failure result.
///
/// On `Unavailable`, returns `Err(TaskBlockResult::failure(...))`.
/// On `AgentFailed`, logs a warning and returns `Ok((fallback_text, false))`.
/// On `Success`, returns `Ok((trimmed_stdout, true))`.
pub(crate) fn match_agent_text_outcome(
    outcome: AgentOutcome,
    project: &str,
    trace_label: &str,
) -> Result<(String, bool), TaskBlockResult> {
    match outcome {
        AgentOutcome::Success { stdout } => Ok((stdout.trim().to_string(), true)),
        AgentOutcome::AgentFailed { stderr, failure } => {
            tracing::warn!(project = %project, stderr = %stderr, "{trace_label} failed");
            let message = failure
                .as_ref()
                .filter(|failure| failure.is_terminal_provider_failure())
                .map_or_else(
                    || format!("{trace_label} failed: {stderr}"),
                    foundry_sdk::gateway::AgentFailureMetadata::execution_summary,
                );
            Ok((message, false))
        }
        AgentOutcome::Unavailable { error } => {
            Err(TaskBlockResult::failure(format!("agent unavailable: {error}")))
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn stage_provider_selects_own_stage_and_inherits_legacy_provider() {
        let payload = serde_json::json!({"agent_provider":"codex", "providers":{"formation":"claude", "review":"claude"}});
        assert_eq!(
            chain_stage_provider(&payload, foundry_sdk::gateway::AgentStage::Formation),
            Some(AgentProvider::Claude)
        );
        assert_eq!(
            chain_stage_provider(&payload, foundry_sdk::gateway::AgentStage::Execution),
            Some(AgentProvider::Codex)
        );
        assert_eq!(
            chain_stage_provider(&payload, foundry_sdk::gateway::AgentStage::Review),
            Some(AgentProvider::Claude)
        );
    }

    #[test]
    fn initiative_context_carries_brief_identity_and_diagnosis() {
        let payload = serde_json::json!({"initiative_brief":{"path":"/brief/BRIEF.md", "hash":"123"},"initiative_findings":[{"id":"fnd_1", "kind":"regression", "text":"resume must fix this diagnosis"}]});
        let prompt = with_initiative_context("task", &payload);
        assert!(prompt.contains("/brief/BRIEF.md"));
        assert!(prompt.contains("123"));
        assert!(prompt.contains("fnd_1"));
        assert!(prompt.contains("resume must fix this diagnosis"));
        assert!(prompt.contains(INITIATIVE_CONTRACT_GUIDANCE));
    }

    #[test]
    fn initiative_ownership_supplies_contract_guidance_without_optional_context() {
        let payload = serde_json::json!({"initiative":"shared", "initiative_brief":null, "initiative_findings":[]});
        let prompt = with_initiative_context("task", &payload);
        assert!(prompt.contains(INITIATIVE_CONTRACT_GUIDANCE));
        assert!(!prompt.contains("INITIATIVE BRIEF"));
        assert!(!prompt.contains("FINDINGS FROM THE INITIATIVE"));
    }

    /// "Matching schemas or independent mocks do not prove contract
    /// verification" was read as "mocks don't count". The rule is about two
    /// services agreeing; a boundary double inside one repository stays valid.
    #[test]
    fn contract_guidance_rejects_independent_cross_service_mocks_without_forbidding_boundary_doubles()
     {
        assert!(!INITIATIVE_CONTRACT_GUIDANCE.contains("independent mocks do not prove"));
        assert!(INITIATIVE_CONTRACT_GUIDANCE.contains(
            "mocks each side writes independently of the other, do not prove that two services agree"
        ));
        assert!(
            INITIATIVE_CONTRACT_GUIDANCE
                .contains("derive cross-service test doubles from the verified contract set")
        );
        // The library self-validation rule and paired service verification stay.
        assert!(INITIATIVE_CONTRACT_GUIDANCE.contains(
            "A library distributed through a package registry self-validates its readiness"
        ));
        assert!(INITIATIVE_CONTRACT_GUIDANCE.contains(
            "producer and consumer must verify the same identifiable, versioned executable contract set"
        ));
        assert!(TEST_DESIGN_GUIDANCE.contains(
            "A test double at the gateway or transport boundary is valid proof; mocking library internals is not"
        ));
    }

    #[test]
    fn test_design_guidance_defines_the_boundary_as_the_public_api_not_a_network() {
        for rule in [
            "The real boundary is the project's public API",
            "it is never a real network",
            "in-process test doubles at the I/O boundary",
            "an injected clock and sleeper",
            "do not open real sockets or local servers, call external services, assert wall-clock thresholds, or sleep for real time",
            "must not demand real servers, sockets, live services or wall-clock timing",
            "New or changed tests that break these rules are a defect",
            "designates as integration or end-to-end",
            "Paired producer/consumer contract verification between running services is unchanged",
        ] {
            assert!(TEST_DESIGN_GUIDANCE.contains(rule), "missing: {rule}");
        }
    }

    /// Stacey, 2026-10-19: "Clock time must be simulated. Tests must not be
    /// temporally coupled." The rule names what coupling is, including
    /// ordering between concurrent outcomes and shared state under parallel
    /// runs, and states the remedy, so a stage cannot read it as "no sleeps"
    /// alone.
    #[test]
    fn test_design_guidance_defines_temporal_and_ordering_coupling_and_its_remedy() {
        for rule in [
            "Tests must not be temporally coupled",
            "its outcome depends on real elapsed time, scheduling or ordering",
            "real sleeps, wall-clock deadlines, real timeouts racing work, assertions on measured duration",
            "which of two concurrent outcomes happens first",
            "tests that share state and depend on parallel scheduling",
            "code reads time only through an injected clock",
            "tests set and advance that clock",
            "a test orders concurrent outcomes explicitly",
        ] {
            assert!(TEST_DESIGN_GUIDANCE.contains(rule), "missing: {rule}");
        }
        // Coupled tests fall under the same defect sentence as the other
        // violations: the definition precedes it.
        let coupling = TEST_DESIGN_GUIDANCE.find("Tests must not be temporally coupled").unwrap();
        let defect = TEST_DESIGN_GUIDANCE
            .find("New or changed tests that break these rules are a defect")
            .unwrap();
        assert!(coupling < defect, "coupling must be one of 'these rules'");
    }

    /// Campaigns stopped to ask whether they may add a clock, transport or
    /// initializer seam. The rule answers that once: internal seams that remove
    /// coupling need no owner, and public API changes still need a license.
    #[test]
    fn test_design_guidance_pre_authorizes_internal_coupling_removal_seams() {
        for rule in SEAM_AUTHORIZATION_PHRASES {
            assert!(TEST_DESIGN_GUIDANCE.contains(rule), "missing: {rule}");
        }
    }

    #[test]
    fn ordinary_tasks_do_not_receive_initiative_guidance() {
        for payload in [
            serde_json::json!({}),
            serde_json::json!({"initiative":null, "initiative_brief":null, "initiative_findings":[]}),
        ] {
            assert_eq!(with_initiative_context("task", &payload), "task");
        }
    }

    use super::*;

    #[test]
    fn extract_json_returns_input_when_close_brace_precedes_open_brace() {
        // Input where `}` comes before `{`: must return verbatim without panic.
        let input = "} oops {";
        let result = extract_json(input);
        assert_eq!(result, input, "inverted braces should return input verbatim");
    }

    #[test]
    fn extract_json_extracts_object_from_surrounding_prose() {
        let input = "some text {\"key\": \"value\"} trailing";
        let result = extract_json(input);
        assert_eq!(result, "{\"key\": \"value\"}");
    }

    #[test]
    fn extract_json_prefers_terminal_fenced_object_over_earlier_brace_prose() {
        let input = "Gate schema uses gate{command,required} notation.\n```json\n{\"verdict\":\"complete\"}\n```";
        let result = extract_json(input);
        assert_eq!(result, "{\"verdict\":\"complete\"}");
    }

    #[test]
    fn parse_agent_json_prefers_terminal_fenced_object_over_invalid_brace_example() {
        let input = "Discuss gate{command,required} before the actual answer.\n```json\n{\"accepted\":true,\"reason\":\"ok\"}\n```";
        let result = parse_agent_json(input).expect("fenced JSON object should parse");
        assert_eq!(result["accepted"], true);
        assert_eq!(result["reason"], "ok");
    }

    #[test]
    fn parse_agent_json_returns_none_for_inverted_braces() {
        // Inverted brace order must return verbatim from extract_json and then
        // fail JSON parsing gracefully — no panic, returns None.
        let result = parse_agent_json("} then {");
        assert!(result.is_none(), "inverted braces should yield None");
    }

    #[test]
    fn parse_agent_json_returns_none_for_non_json_prose() {
        let result = parse_agent_json("no json here at all");
        assert!(result.is_none());
    }

    #[test]
    fn json_output_prompt_appends_envelope() {
        let result = json_output_prompt("My preamble.", "{\"key\": \"value\"}");
        assert!(result.starts_with("My preamble."));
        let envelope_count = result
            .matches("Output ONLY valid JSON in this exact format, nothing else:")
            .count();
        assert_eq!(envelope_count, 1);
        assert!(result.contains("{\"key\": \"value\"}"));
    }

    #[test]
    fn json_output_prompt_ends_with_the_single_turn_discipline() {
        let result = json_output_prompt("My preamble.", "{}");
        assert!(
            result.trim_end().ends_with(SINGLE_TURN_JSON_DISCIPLINE),
            "every typed-JSON prompt must close with the single-turn rule: {result}"
        );
    }

    #[test]
    fn single_turn_discipline_forbids_background_commands_and_waiting() {
        assert!(SINGLE_TURN_JSON_DISCIPLINE.contains("run_in_background"));
        assert!(SINGLE_TURN_JSON_DISCIPLINE.contains("foreground"));
        assert!(SINGLE_TURN_JSON_DISCIPLINE.contains("notification"));
    }

    #[test]
    fn parse_agent_provider_returns_none_for_none_input() {
        assert_eq!(parse_agent_provider(None), None);
    }

    #[test]
    fn parse_agent_provider_parses_known_providers() {
        assert_eq!(parse_agent_provider(Some("claude")), Some(AgentProvider::Claude));
        assert_eq!(parse_agent_provider(Some("codex")), Some(AgentProvider::Codex));
    }

    #[test]
    fn parse_agent_provider_is_case_insensitive() {
        assert_eq!(parse_agent_provider(Some("Claude")), Some(AgentProvider::Claude));
        assert_eq!(parse_agent_provider(Some("CODEX")), Some(AgentProvider::Codex));
    }

    #[test]
    fn parse_agent_provider_returns_none_for_unknown() {
        assert_eq!(parse_agent_provider(Some("gpt")), None);
        assert_eq!(parse_agent_provider(Some("")), None);
    }

    #[test]
    fn chain_agent_provider_extracts_from_payload() {
        let payload = serde_json::json!({ "agent_provider": "claude" });
        assert_eq!(chain_agent_provider(&payload), Some(AgentProvider::Claude));
    }

    #[test]
    fn chain_agent_provider_returns_none_when_key_missing() {
        let payload = serde_json::json!({ "other_key": "value" });
        assert_eq!(chain_agent_provider(&payload), None);
    }

    #[test]
    fn chain_agent_provider_returns_none_when_value_not_a_string() {
        let payload = serde_json::json!({ "agent_provider": 42 });
        assert_eq!(chain_agent_provider(&payload), None);
    }

    #[test]
    fn chain_agent_provider_returns_none_for_unknown_provider() {
        let payload = serde_json::json!({ "agent_provider": "unknown-provider" });
        assert_eq!(chain_agent_provider(&payload), None);
    }

    #[test]
    fn fold_agent_outcome_routes_success_to_on_success() {
        let outcome = AgentOutcome::Success {
            stdout: "ok".to_string(),
        };
        let result: &str = fold_agent_outcome(
            outcome,
            "proj",
            "test",
            |s| if s == "ok" { "yes" } else { "no" },
            |_| "fail",
        );
        assert_eq!(result, "yes");
    }

    #[test]
    fn fold_agent_outcome_routes_agent_failed_with_unavailable_false() {
        let outcome = AgentOutcome::AgentFailed {
            stderr: "boom".to_string(),
            failure: None,
        };
        let result: Option<bool> = fold_agent_outcome(
            outcome,
            "proj",
            "test",
            |_| Some(true),
            |ns| {
                assert!(!ns.unavailable);
                assert_eq!(ns.error, "boom");
                None
            },
        );
        assert!(result.is_none());
    }

    #[test]
    fn fold_agent_outcome_routes_unavailable_with_unavailable_true() {
        let outcome = AgentOutcome::Unavailable {
            error: "no agent".to_string(),
        };
        let result: Option<bool> = fold_agent_outcome(
            outcome,
            "proj",
            "test",
            |_| Some(true),
            |ns| {
                assert!(ns.unavailable);
                assert_eq!(ns.error, "no agent");
                None
            },
        );
        assert!(result.is_none());
    }

    #[test]
    fn an_agent_file_is_used_only_when_it_is_installed() {
        let home = foundry_sdk::test_support::MemoryDir::new();
        let agents = home.path().join(".claude").join("agents");
        foundry_sdk::files::create_dir_all(&agents).unwrap();
        let installed = agents.join("rust-craftsperson.md");
        foundry_sdk::files::write(&installed, "guidance").unwrap();

        assert_eq!(agent_file_under(home.path(), "rust-craftsperson"), Some(installed));
        assert_eq!(agent_file_under(home.path(), "go-craftsperson"), None);
    }

    #[test]
    fn resolve_agent_file_returns_none_for_empty_name() {
        assert!(resolve_agent_file("").is_none());
    }

    #[tokio::test]
    async fn invoke_reasoning_agent_forwards_readonly_deep_high() {
        use crate::gateway::fakes::FakeAgentGateway;

        let agent = FakeAgentGateway::success_with("analysis complete");
        let spec = ReadOnlyAgentSpec {
            working_dir: std::path::PathBuf::from("/tmp"),
            prompt: "analyze this".to_string(),
            agent_file: None,
            provider: None,
            timeout: Duration::from_secs(60),
            trace_id: Some("trc_abc".to_string()),
            requires_json: false,
        };
        invoke_reasoning_agent(&*agent, "proj", spec, "test").await;
        let invocations = agent.invocations();
        assert_eq!(invocations.len(), 1);
        assert_eq!(invocations[0].access, AgentAccess::ReadOnly);
        assert_eq!(invocations[0].tier, ModelTier::Deep);
        assert_eq!(invocations[0].effort, ReasoningEffort::High);
    }

    // The trace has to survive the wrapper, or the session's token spend cannot
    // be attributed to the workflow that incurred it.
    #[tokio::test]
    async fn read_only_wrappers_forward_the_trace_to_the_request() {
        use crate::gateway::fakes::FakeAgentGateway;

        let agent = FakeAgentGateway::success_with("done");
        let spec = ReadOnlyAgentSpec {
            working_dir: std::path::PathBuf::from("/tmp"),
            prompt: "analyze".to_string(),
            agent_file: None,
            provider: None,
            timeout: Duration::from_secs(60),
            trace_id: Some("trc_carried".to_string()),
            requires_json: false,
        };
        invoke_reasoning_agent(&*agent, "proj", spec, "test").await;
        assert_eq!(agent.invocations()[0].trace_id.as_deref(), Some("trc_carried"));
    }

    #[tokio::test]
    async fn invoke_summary_agent_forwards_readonly_fast_low() {
        use crate::gateway::fakes::FakeAgentGateway;

        let agent = FakeAgentGateway::success_with("summary done");
        let spec = ReadOnlyAgentSpec {
            working_dir: std::path::PathBuf::from("/tmp"),
            prompt: "summarize this".to_string(),
            agent_file: None,
            provider: None,
            timeout: Duration::from_secs(60),
            trace_id: None,
            requires_json: false,
        };
        invoke_summary_agent(&*agent, "proj", spec, "test").await;
        let invocations = agent.invocations();
        assert_eq!(invocations.len(), 1);
        assert_eq!(invocations[0].access, AgentAccess::ReadOnly);
        assert_eq!(invocations[0].tier, ModelTier::Fast);
        assert_eq!(invocations[0].effort, ReasoningEffort::Low);
    }
}
