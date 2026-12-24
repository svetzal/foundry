//! Test-support fakes, gated behind the `test-support` feature.
//!
//! The `Mutex::lock().unwrap()` calls throughout this module are genuinely
//! infallible in this context: these mutexes only ever guard a plain `Vec`
//! append/read with no user code (and therefore no panic point) running
//! while the lock is held, so they can never be poisoned.
#![allow(
    clippy::unwrap_used,
    reason = "test-support fakes: mutex holds only infallible Vec ops, never poisoned"
)]

use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;

use crate::registry::Stack;

use super::{
    AgentAccess, AgentGateway, AgentProvider, AgentRequest, AgentResponse, AuditResult,
    CommandResult, ModelTier, ReasoningEffort, ScannerGateway, ShellGateway, Sleeper,
    Vulnerability,
};

/// A recorded shell invocation for use in test assertions.
#[derive(Debug, Clone)]
pub struct ShellInvocation {
    pub command: String,
    pub args: Vec<String>,
    pub working_dir: String,
    /// Environment-variable overrides passed with the call (empty when `None`).
    pub env: Vec<(String, String)>,
    /// The wall-clock limit the caller asked for (`None` means the gateway's own default).
    pub timeout: Option<Duration>,
}

/// Decides the answer to one shell invocation.
type ShellScript = Box<dyn Fn(&ShellInvocation) -> Result<CommandResult> + Send + Sync>;

/// Behaviour specification for a single `FakeShellGateway` response.
enum ShellResponse {
    Fixed(CommandResult),
    Sequence(Vec<CommandResult>),
    Answered(ShellScript),
}

/// A command that exited 0 having printed `stdout`.
#[must_use]
pub fn printed(stdout: impl Into<String>) -> CommandResult {
    CommandResult {
        stdout: stdout.into(),
        stderr: String::new(),
        exit_code: 0,
        success: true,
    }
}

/// A command that exited `exit_code` having printed `stderr` to its error stream.
#[must_use]
pub fn exited(exit_code: i32, stderr: impl Into<String>) -> CommandResult {
    CommandResult {
        stdout: String::new(),
        stderr: stderr.into(),
        exit_code,
        success: exit_code == 0,
    }
}

/// Fake shell gateway for use in tests.
///
/// Records every invocation and returns pre-configured results.
pub struct FakeShellGateway {
    response: ShellResponse,
    invocations: Arc<Mutex<Vec<ShellInvocation>>>,
    /// Index for `Sequence` responses.
    index: Mutex<usize>,
}

impl ShellInvocation {
    /// The arguments as `&str`, for matching with slice patterns.
    #[must_use]
    pub fn args(&self) -> Vec<&str> {
        self.args.iter().map(String::as_str).collect()
    }
}

impl FakeShellGateway {
    /// Answer each call by what it asked for, so a test depends on what a
    /// command means and not on how many commands came before it. `Err` is a
    /// command that could not run at all, or was killed at its time limit.
    pub fn answering(
        script: impl Fn(&ShellInvocation) -> Result<CommandResult> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            response: ShellResponse::Answered(Box::new(script)),
            invocations: Arc::new(Mutex::new(vec![])),
            index: Mutex::new(0),
        })
    }

    /// Always return the same result for every call.
    pub fn always(result: CommandResult) -> Arc<Self> {
        Arc::new(Self {
            response: ShellResponse::Fixed(result),
            invocations: Arc::new(Mutex::new(vec![])),
            index: Mutex::new(0),
        })
    }

    /// Return results in order; the last result repeats indefinitely.
    pub fn sequence(results: Vec<CommandResult>) -> Arc<Self> {
        assert!(!results.is_empty(), "FakeShellGateway::sequence requires at least one result");
        Arc::new(Self {
            response: ShellResponse::Sequence(results),
            invocations: Arc::new(Mutex::new(vec![])),
            index: Mutex::new(0),
        })
    }

    /// Always return a successful, empty result.
    pub fn success() -> Arc<Self> {
        Self::always(CommandResult {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
            success: true,
        })
    }

    /// Always return a failure result with the given stderr.
    pub fn failure(stderr: impl Into<String>) -> Arc<Self> {
        Self::always(CommandResult {
            stdout: String::new(),
            stderr: stderr.into(),
            exit_code: 1,
            success: false,
        })
    }

    /// Return a snapshot of all recorded invocations.
    pub fn invocations(&self) -> Vec<ShellInvocation> {
        self.invocations.lock().unwrap().clone()
    }

    fn result_for(&self, invocation: &ShellInvocation) -> Result<CommandResult> {
        Ok(match &self.response {
            ShellResponse::Answered(script) => return script(invocation),
            ShellResponse::Fixed(r) => r.clone(),
            ShellResponse::Sequence(seq) => {
                let mut idx = self.index.lock().unwrap();
                let r = seq[(*idx).min(seq.len() - 1)].clone();
                *idx += 1;
                r
            }
        })
    }
}

impl ShellGateway for FakeShellGateway {
    fn run<'a>(
        &'a self,
        working_dir: &'a Path,
        command: &'a str,
        args: &'a [&'a str],
        env: Option<&'a [(String, String)]>,
        timeout: Option<Duration>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<CommandResult>> + Send + 'a>> {
        let inv = ShellInvocation {
            command: command.to_string(),
            args: args.iter().map(ToString::to_string).collect(),
            working_dir: working_dir.display().to_string(),
            env: env.map(<[_]>::to_vec).unwrap_or_default(),
            timeout,
        };
        self.invocations.lock().unwrap().push(inv.clone());
        // Decided when the caller awaits the command, as a real one runs then.
        Box::pin(async move { self.result_for(&inv) })
    }
}

// --- FakeScannerGateway -------------------------------------------------

/// Fake scanner gateway for use in tests.
pub struct FakeScannerGateway {
    result: Result<AuditResult, String>,
}

impl FakeScannerGateway {
    /// Return an empty, clean audit result.
    pub fn clean() -> Arc<Self> {
        Arc::new(Self {
            result: Ok(AuditResult::default()),
        })
    }

    /// Return an audit result with the given vulnerabilities.
    pub fn with_vulnerabilities(vulns: Vec<Vulnerability>) -> Arc<Self> {
        Arc::new(Self {
            result: Ok(AuditResult {
                vulnerabilities: vulns,
                error: None,
                below_threshold: 0,
                nothing_to_audit: false,
            }),
        })
    }

    /// Return exactly this audit result.
    pub fn with_result(result: AuditResult) -> Arc<Self> {
        Arc::new(Self { result: Ok(result) })
    }

    /// Return an audit result carrying a tool-level error.
    pub fn with_error(msg: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            result: Ok(AuditResult {
                vulnerabilities: vec![],
                error: Some(msg.into()),
                below_threshold: 0,
                nothing_to_audit: false,
            }),
        })
    }

    /// Always return an `Err` from `run_audit`, simulating a gateway-level
    /// failure (e.g. I/O error or process spawn failure).
    pub fn gateway_error(msg: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            result: Err(msg.into()),
        })
    }
}

impl ScannerGateway for FakeScannerGateway {
    fn run_audit<'a>(
        &'a self,
        _path: &'a Path,
        _stack: &'a Stack,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<AuditResult>> + Send + 'a>> {
        let result = match &self.result {
            Ok(r) => Ok(r.clone()),
            Err(msg) => Err(anyhow::anyhow!("{msg}")),
        };
        Box::pin(async move { result })
    }
}

// --- FakeAgentGateway --------------------------------------------------

/// A recorded agent invocation for use in test assertions.
#[derive(Debug, Clone)]
pub struct AgentInvocation {
    pub prompt: String,
    pub project: String,
    pub working_dir: String,
    pub access: AgentAccess,
    pub tier: ModelTier,
    pub effort: ReasoningEffort,
    pub agent_file: Option<String>,
    pub provider: Option<AgentProvider>,
    /// Trace the request carried. Recorded so tests can prove a block forwards
    /// its trigger's trace into the session that spends the tokens.
    pub trace_id: Option<String>,
    /// Environment the session was given, so tests can prove a block keeps
    /// the agent from pushing.
    pub env: Vec<(String, String)>,
    /// Whether the request declared that it parses a typed JSON answer.
    /// Recorded so tests can prove a JSON-parsing block licenses the
    /// gateway's one-shot resume-for-JSON recovery.
    pub requires_json: bool,
}

/// Behaviour specification for a single `FakeAgentGateway` response.
enum AgentGatewayResponse {
    Fixed(AgentResponse),
    Sequence(Vec<AgentResponse>),
    /// The agent cannot be invoked: every call returns this error.
    Unavailable(String),
}

/// Fake agent gateway for use in tests.
///
/// Records every invocation and returns pre-configured responses.
pub struct FakeAgentGateway {
    response: AgentGatewayResponse,
    invocations: Arc<Mutex<Vec<AgentInvocation>>>,
    index: Mutex<usize>,
}

impl FakeAgentGateway {
    /// Always return the same result for every call.
    pub fn always(result: AgentResponse) -> Arc<Self> {
        Arc::new(Self {
            response: AgentGatewayResponse::Fixed(result),
            invocations: Arc::new(Mutex::new(vec![])),
            index: Mutex::new(0),
        })
    }

    /// Return results in order; the last result repeats indefinitely.
    pub fn sequence(results: Vec<AgentResponse>) -> Arc<Self> {
        assert!(!results.is_empty(), "FakeAgentGateway::sequence requires at least one result");
        Arc::new(Self {
            response: AgentGatewayResponse::Sequence(results),
            invocations: Arc::new(Mutex::new(vec![])),
            index: Mutex::new(0),
        })
    }

    /// Always return a successful, empty result.
    pub fn success() -> Arc<Self> {
        Self::always(AgentResponse::success(String::new()))
    }

    /// Always return a successful result with the given stdout.
    pub fn success_with(stdout: impl Into<String>) -> Arc<Self> {
        Self::always(AgentResponse::success(stdout))
    }

    /// Always return a failure result with the given stderr.
    pub fn failure(stderr: impl Into<String>) -> Arc<Self> {
        Self::always(AgentResponse::failure(stderr))
    }

    /// Fail every call with `error`, as a gateway does when the agent cannot
    /// be invoked at all (a spawn failure, a stream timeout).
    pub fn unavailable(error: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            response: AgentGatewayResponse::Unavailable(error.into()),
            invocations: Arc::new(Mutex::new(vec![])),
            index: Mutex::new(0),
        })
    }

    /// Return a snapshot of all recorded invocations.
    pub fn invocations(&self) -> Vec<AgentInvocation> {
        self.invocations.lock().unwrap().clone()
    }

    fn next_result(&self) -> Result<AgentResponse> {
        match &self.response {
            AgentGatewayResponse::Fixed(r) => Ok(r.clone()),
            AgentGatewayResponse::Sequence(seq) => {
                let mut idx = self.index.lock().unwrap();
                let r = seq[(*idx).min(seq.len() - 1)].clone();
                *idx += 1;
                Ok(r)
            }
            AgentGatewayResponse::Unavailable(error) => Err(anyhow::anyhow!("{error}")),
        }
    }
}

impl AgentGateway for FakeAgentGateway {
    fn invoke<'a>(
        &'a self,
        request: &'a AgentRequest,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<AgentResponse>> + Send + 'a>> {
        let inv = AgentInvocation {
            prompt: request.prompt.clone(),
            project: request.project.clone(),
            working_dir: request.working_dir.display().to_string(),
            access: request.access,
            tier: request.tier,
            effort: request.effort,
            trace_id: request.trace_id.clone(),
            agent_file: request.agent_file.as_ref().map(|p| p.display().to_string()),
            provider: request.provider,
            env: request.env.clone(),
            requires_json: request.requires_json,
        };
        self.invocations.lock().unwrap().push(inv);
        let result = self.next_result();
        Box::pin(async move { result })
    }
}

// --- RecordingSleeper --------------------------------------------------

/// A [`Sleeper`] that records each requested pause and returns at once, so a
/// test proves the backoff a block chose without waiting for it.
#[derive(Default)]
pub struct RecordingSleeper {
    pauses: Mutex<Vec<Duration>>,
}

impl RecordingSleeper {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Every pause requested so far, in order.
    pub fn pauses(&self) -> Vec<Duration> {
        self.pauses.lock().unwrap().clone()
    }
}

impl Sleeper for RecordingSleeper {
    fn sleep(
        &self,
        duration: Duration,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        self.pauses.lock().unwrap().push(duration);
        Box::pin(std::future::ready(()))
    }
}
