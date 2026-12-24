//! A project with both `maintain` and `iterate` enabled, through the real
//! blocks and engine, over a checkout held in memory.
//!
//! The checkout has one required gate, `audit`, that can start red. The agent
//! double changes the checkout, and git, gate and agent calls are written to
//! one journal, so the tests read the order in which things happened.

use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use foundry_blocks::blocks as b;
use foundry_blocks::dependency_updates::fakes::FakeVersionSource;
use foundry_blocks::gateway::{AgentGateway, AgentResponse, ShellGateway};
use foundry_blocks::shell::CommandResult;
use foundry_engine::engine::Engine;
use foundry_sdk::event::{Event, EventType};
use foundry_sdk::gateway::{AgentProvider, AgentRequest};
use foundry_sdk::registry::Registry;
use foundry_sdk::task_block::{BlockFuture, BlockKind, TaskBlock, TaskBlockResult};
use foundry_sdk::throttle::Throttle;
use foundry_sdk::trace::ProcessResult;
use foundry_sdk::work_source::{WorkSource, WorkSourceKind};

use super::test_helpers;

const PROJECT: &str = "test-project";

/// How a scenario's checkout starts and how its agent behaves.
#[derive(Clone, Copy)]
struct Scenario {
    /// The required gate fails until an agent repairs it.
    gate_red: bool,
    /// The maintain attempt that repairs the gate; `None` never does.
    repaired_by_attempt: Option<u32>,
    /// The maintenance commit breaks the gate again, so iterate preflight fails.
    gate_red_after_commit: bool,
    /// The triage agent accepts the assessment.
    triage_accepts: bool,
}

const HEALTHY: Scenario = Scenario {
    gate_red: false,
    repaired_by_attempt: None,
    gate_red_after_commit: false,
    triage_accepts: true,
};

struct Checkout {
    scenario: Scenario,
    gate_red: bool,
    dirty: bool,
    unpushed: u32,
    maintain_attempts: u32,
    journal: Vec<String>,
    providers: Vec<Option<AgentProvider>>,
}

/// The shell and agent doubles, over one checkout.
#[derive(Clone)]
struct World(Arc<Mutex<Checkout>>);

fn exit(code: i32, stdout: impl Into<String>) -> CommandResult {
    CommandResult {
        stdout: stdout.into(),
        stderr: String::new(),
        exit_code: code,
        success: code == 0,
    }
}

impl Checkout {
    fn run(&mut self, command: &str, args: &[&str]) -> CommandResult {
        if command == "sh" {
            let verdict = if self.gate_red { "red" } else { "green" };
            self.journal.push(format!("gate {verdict}"));
            return exit(i32::from(self.gate_red), "");
        }
        match args {
            ["status", ..] if self.dirty => exit(0, " M Cargo.lock\n"),
            ["rev-parse", "HEAD"] => exit(0, "head\n"),
            ["rev-parse", ..] => exit(0, "origin\n"),
            ["diff", "--name-only", "head"] if self.dirty => exit(0, "Cargo.lock\n"),
            ["diff", "--cached", "--quiet"] => exit(i32::from(self.dirty), ""),
            ["rev-list", "--left-right", ..] => exit(0, format!("{}\t0\n", self.unpushed)),
            ["commit", "-m", message] => {
                self.journal.push(format!("commit {message}"));
                self.dirty = false;
                self.unpushed += 1;
                self.gate_red |= self.scenario.gate_red_after_commit;
                exit(0, "")
            }
            ["push", ..] => {
                self.journal.push("push".to_string());
                self.unpushed = 0;
                exit(0, "")
            }
            _ => exit(0, ""),
        }
    }

    fn answer(&mut self, request: &AgentRequest) -> AgentResponse {
        let prompt = request.prompt.as_str();
        self.providers.push(request.provider);
        let (step, answer) = if prompt.contains("You are maintaining")
            || prompt.contains("You are retrying a maintain")
        {
            self.maintain_attempts += 1;
            self.dirty = true;
            if self.scenario.repaired_by_attempt == Some(self.maintain_attempts) {
                self.gate_red = false;
            }
            ("maintain", "updated")
        } else if prompt.contains("You are assessing") {
            (
                "assess",
                r#"{"severity": 7, "principle": "DRY", "category": "duplication", "assessment": "Twice."}"#,
            )
        } else if prompt.contains("kebab-case") {
            ("name", "say-it-once")
        } else if prompt.contains("You are triaging") {
            let answer = if self.scenario.triage_accepts {
                r#"{"accepted": true, "reason": "worth it"}"#
            } else {
                r#"{"accepted": false, "reason": "busy-work"}"#
            };
            ("triage", answer)
        } else if prompt.contains("You are executing a correction plan") {
            self.dirty = true;
            ("execute", "done")
        } else if prompt.contains("HEADLINE:") {
            ("summarize", "HEADLINE: Change\nSUMMARY: Changed.")
        } else {
            ("plan", "1. Say it once")
        };
        self.journal.push(format!("agent {step}"));
        AgentResponse::success(answer)
    }
}

impl ShellGateway for World {
    fn run<'a>(
        &'a self,
        _working_dir: &'a Path,
        command: &'a str,
        args: &'a [&'a str],
        _env: Option<&'a [(String, String)]>,
        _timeout: Option<Duration>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<CommandResult>> + Send + 'a>> {
        let result = self.0.lock().unwrap().run(command, args);
        Box::pin(async move { Ok(result) })
    }
}

impl AgentGateway for World {
    fn invoke<'a>(
        &'a self,
        request: &'a AgentRequest,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<AgentResponse>> + Send + 'a>> {
        let response = self.0.lock().unwrap().answer(request);
        Box::pin(async move { Ok(response) })
    }
}

/// Stands in for `ValidateProject`, whose disk check reads the real disk.
struct Validated;

impl TaskBlock for Validated {
    fn name(&self) -> &'static str {
        "Validated"
    }

    fn kind(&self) -> BlockKind {
        BlockKind::Observer
    }

    fn sinks_on(&self) -> &[EventType] {
        &[EventType::ProjectRunStarted]
    }

    fn execute(&self, trigger: &Event) -> BlockFuture<'_> {
        let event = Event::new(
            EventType::ProjectValidationCompleted,
            trigger.project.clone(),
            trigger.throttle,
            serde_json::json!({
                "project": trigger.project, "status": "ok",
                "actions": {"iterate": true, "maintain": true},
            }),
        );
        Box::pin(async move { Ok(TaskBlockResult::success("validated", vec![event])) })
    }
}

struct Run {
    result: ProcessResult,
    journal: Vec<String>,
    providers: Vec<Option<AgentProvider>>,
}

impl Run {
    fn of_type(&self, kind: &EventType) -> Vec<&Event> {
        self.result.events.iter().filter(|e| e.event_type == *kind).collect()
    }

    fn only(&self, kind: &EventType) -> &Event {
        let found = self.of_type(kind);
        assert_eq!(found.len(), 1, "expected one {kind}: {:?}", self.kinds());
        found[0]
    }

    fn none(&self, kind: &EventType) {
        assert_eq!(self.of_type(kind).len(), 0, "unexpected {kind}: {:?}", self.kinds());
    }

    fn position(&self, kind: &EventType) -> usize {
        self.result
            .events
            .iter()
            .position(|e| e.event_type == *kind)
            .expect("event emitted")
    }

    fn kinds(&self) -> Vec<String> {
        self.result.events.iter().map(|e| e.event_type.to_string()).collect()
    }

    /// Where `entry` first appears in the journal.
    fn at(&self, entry: &str) -> usize {
        self.journal
            .iter()
            .position(|line| line == entry)
            .unwrap_or_else(|| panic!("no {entry:?} in {:?}", self.journal))
    }

    fn succeeded(&self, kind: &EventType) -> bool {
        self.only(kind).payload_bool("success").expect("success flag")
    }
}

/// Which of the two blocks that answer a maintenance completion runs first.
#[derive(Clone, Copy)]
enum Registered {
    /// As the daemon registers them.
    CompleteThenCommit,
    CommitThenComplete,
}

async fn process(scenario: Scenario, registered: Registered, gates: &str, root: Event) -> Run {
    let dir = test_helpers::test_project_dir();
    foundry_sdk::files::write(dir.path().join(".hone-gates.json"), gates).unwrap();
    let registry = test_helpers::registry_with_project(PROJECT, dir.path().to_str().unwrap());
    registry.write().unwrap().projects[0].actions.push = true;
    let world = World(Arc::new(Mutex::new(Checkout {
        scenario,
        gate_red: scenario.gate_red,
        dirty: false,
        unpushed: 0,
        maintain_attempts: 0,
        journal: vec![],
        providers: vec![],
    })));
    let engine = engine(&world, registered, &registry, dir.path());
    let result = engine.process(root).await;
    let checkout = world.0.lock().unwrap();
    Run {
        result,
        journal: checkout.journal.clone(),
        providers: checkout.providers.clone(),
    }
}

fn engine(
    world: &World,
    registered: Registered,
    registry: &Arc<RwLock<Registry>>,
    dir: &Path,
) -> Engine {
    let shell: Arc<dyn ShellGateway> = Arc::new(world.clone());
    let agent: Arc<dyn AgentGateway> = Arc::new(world.clone());
    let mut engine = Engine::new();
    engine.register(Box::new(crate::orchestrator::FanOutMaintenance::new(registry.clone())));
    engine.register(Box::new(Validated));
    engine.register(Box::new(b::RouteProjectWorkflow));
    let complete = Box::new(b::CompleteProjectRun);
    let commit = Box::new(b::CommitAndPush::with_gateways(registry.clone(), shell.clone()));
    match registered {
        Registered::CompleteThenCommit => {
            engine.register(complete);
            engine.register(commit);
        }
        Registered::CommitThenComplete => {
            engine.register(commit);
            engine.register(complete);
        }
    }
    engine.register(Box::new(b::ClassifyDependencyUpdates::with_source(
        Arc::new(FakeVersionSource::with(&[])),
        registry.clone(),
        dir.join("no-events"),
    )));
    engine.register(Box::new(b::ExecuteMaintain::with_gateways(
        agent.clone(),
        registry.clone(),
        shell.clone(),
    )));
    test_helpers::register_iterate_chain(&mut engine, shell, agent, registry.clone());
    engine
}

const AUDIT_GATE: &str = r#"{"gates":[{"name":"audit","command":"audit","required":true}]}"#;

fn cycle_root() -> Event {
    Event::new(
        EventType::MaintenanceCycleStarted,
        "system".to_string(),
        Throttle::Full,
        serde_json::json!({}),
    )
    .with_trace_id(Some("t".repeat(32)))
    .with_source(Some(WorkSource {
        kind: WorkSourceKind::Sentinel,
        reference: "nightly-maintenance".to_string(),
        cycle: None,
    }))
}

fn standalone_root() -> Event {
    Event::new(
        EventType::ProjectRunStarted,
        PROJECT.to_string(),
        Throttle::Full,
        serde_json::json!({}),
    )
}

async fn cycle(scenario: Scenario) -> Run {
    process(scenario, Registered::CompleteThenCommit, AUDIT_GATE, cycle_root()).await
}

/// The cycle counted one finished child, with this verdict.
fn assert_cycle_counted(run: &Run, success: bool) {
    assert_eq!(run.succeeded(&EventType::ProjectRunCompleted), success, "{:?}", run.kinds());
    let cycle = run.only(&EventType::MaintenanceCycleCompleted);
    assert_eq!(cycle.payload["arrived"], 1);
    assert_eq!(cycle.payload["children"].as_array().unwrap().len(), 1);
    assert_eq!(cycle.payload["children"][0]["success"], success);
}

#[tokio::test(start_paused = true)]
async fn a_cycle_maintains_then_iterates_and_completes_the_run_once() {
    let run = cycle(HEALTHY).await;

    let maintained = run.position(&EventType::ProjectMaintenanceCompleted);
    let requested = run.position(&EventType::ProjectIterationRequested);
    let iterated = run.position(&EventType::ProjectIterationCompleted);
    let finished = run.position(&EventType::ProjectRunCompleted);
    assert!(maintained < requested && requested < iterated && iterated < finished);
    assert!(run.succeeded(&EventType::ProjectIterationCompleted));
    assert_cycle_counted(&run, true);

    let maintenance = run.only(&EventType::ProjectMaintenanceCompleted);
    let iteration = run.only(&EventType::ProjectIterationRequested);
    assert!(iteration.gather_id.is_some());
    assert_eq!(iteration.gather_id, maintenance.gather_id);
    assert_eq!(iteration.trace_id, cycle_root().trace_id);
    assert_eq!(iteration.source, cycle_root().source);
    assert_eq!(iteration.causation_id.as_ref(), Some(&maintenance.id));
}

#[tokio::test(start_paused = true)]
async fn maintenance_is_committed_and_pushed_before_any_iterate_block_starts() {
    for registered in [
        Registered::CompleteThenCommit,
        Registered::CommitThenComplete,
    ] {
        let run = process(HEALTHY, registered, AUDIT_GATE, cycle_root()).await;

        let commit = run.at("commit chore(test-project): automated maintenance");
        assert!(run.at("agent maintain") < commit);
        assert_eq!(run.journal[commit + 1], "push");
        assert!(commit + 1 < run.at("agent assess"), "{:?}", run.journal);

        let blocks: Vec<&str> =
            run.result.block_executions.iter().map(|b| b.block_name.as_str()).collect();
        let committed = blocks.iter().position(|name| *name == "Commit and Push").unwrap();
        let first_iterate = blocks.iter().position(|name| *name == "Check Charter").unwrap();
        assert!(committed < first_iterate, "{blocks:?}");
        run.at("commit chore(test-project): automated iterate");
    }
}

#[tokio::test(start_paused = true)]
async fn maintenance_repairs_a_red_gate_so_the_iteration_can_run() {
    let run = cycle(Scenario {
        gate_red: true,
        repaired_by_attempt: Some(1),
        ..HEALTHY
    })
    .await;

    assert!(!run.journal.contains(&"gate red".to_string()), "{:?}", run.journal);
    run.at("agent execute");
    assert_cycle_counted(&run, true);
}

#[tokio::test(start_paused = true)]
async fn a_maintenance_retry_still_leads_to_the_iteration() {
    let run = cycle(Scenario {
        gate_red: true,
        repaired_by_attempt: Some(2),
        ..HEALTHY
    })
    .await;

    let retry = run.only(&EventType::RetryRequested);
    assert_eq!(retry.payload["workflow"], "maintain");
    // Every maintain-chain event after the request carries the intent.
    for kind in [
        EventType::GateResolutionCompleted,
        EventType::ExecutionCompleted,
        EventType::GateVerificationCompleted,
        EventType::RetryRequested,
    ] {
        for event in run.of_type(&kind).iter().filter(|e| e.payload["workflow"] == "maintain") {
            assert_eq!(event.payload["actions"]["iterate"], true, "{kind}");
        }
    }
    run.only(&EventType::ProjectIterationRequested);
    assert_cycle_counted(&run, true);
}

#[tokio::test(start_paused = true)]
async fn failed_maintenance_never_iterates_and_fails_the_run_once() {
    let run = cycle(Scenario {
        gate_red: true,
        ..HEALTHY
    })
    .await;

    assert_eq!(run.of_type(&EventType::RetryRequested).len(), 3);
    assert!(!run.succeeded(&EventType::ProjectMaintenanceCompleted));
    run.none(&EventType::ProjectIterationRequested);
    assert_cycle_counted(&run, false);
}

#[tokio::test(start_paused = true)]
async fn unreadable_gates_end_the_run_as_failed_without_an_agent() {
    let run = process(HEALTHY, Registered::CompleteThenCommit, "not json", cycle_root()).await;

    run.none(&EventType::ProjectIterationRequested);
    assert!(run.journal.is_empty(), "{:?}", run.journal);
    assert_cycle_counted(&run, false);
}

#[tokio::test(start_paused = true)]
async fn an_iterate_preflight_failure_after_good_maintenance_fails_the_run() {
    let scenario = Scenario {
        gate_red_after_commit: true,
        ..HEALTHY
    };
    let run = cycle(scenario).await;
    assert!(run.succeeded(&EventType::ProjectMaintenanceCompleted));
    assert!(!run.succeeded(&EventType::ProjectIterationCompleted));
    assert_cycle_counted(&run, false);

    // Standalone: no cycle to count it, and the service reads `is_success`.
    let run =
        process(scenario, Registered::CompleteThenCommit, AUDIT_GATE, standalone_root()).await;
    assert!(!run.succeeded(&EventType::ProjectIterationCompleted));
    run.none(&EventType::ProjectRunCompleted);
    assert!(!run.result.is_success());
}

#[tokio::test(start_paused = true)]
async fn a_rejected_triage_after_maintenance_is_a_successful_run() {
    let run = cycle(Scenario {
        triage_accepts: false,
        ..HEALTHY
    })
    .await;

    run.at("commit chore(test-project): automated maintenance");
    assert!(!run.journal.contains(&"agent execute".to_string()));
    assert_cycle_counted(&run, true);
}

#[tokio::test(start_paused = true)]
async fn the_provider_override_covers_the_retry_and_the_iteration() {
    let root = Event::new(
        EventType::ProjectMaintenanceRequested,
        PROJECT.to_string(),
        Throttle::Full,
        serde_json::json!({
            "project": PROJECT, "workflow": "maintain",
            "actions": {"iterate": true}, "agent_provider": "codex",
        }),
    );
    let scenario = Scenario {
        gate_red: true,
        repaired_by_attempt: Some(2),
        ..HEALTHY
    };
    let run = process(scenario, Registered::CompleteThenCommit, AUDIT_GATE, root).await;

    let used: Vec<_> = run
        .journal
        .iter()
        .filter(|line| line.starts_with("agent "))
        .zip(&run.providers)
        // The commit summary has always used the default provider.
        .filter(|(line, _)| *line != "agent summarize")
        .collect();
    assert_eq!(used.len(), 7, "{used:?}");
    assert!(
        used.iter().all(|(_, provider)| **provider == Some(AgentProvider::Codex)),
        "{used:?}"
    );
}
