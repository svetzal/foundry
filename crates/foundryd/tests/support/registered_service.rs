//! Real gRPC service backed by isolated stores and a registered sample project.
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[path = "in_process.rs"]
pub mod in_process;

use foundry_blocks::trace_writer::TraceWriter;
use foundry_engine::engine::Engine;
use foundry_sdk::gateway::{RepositoryCommands, run_repository_command};
use foundry_sdk::registry::Registry;
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::test_support::MemoryGit;
use foundryd::service::{FoundryService, RuntimeContext, StoreConfig};
use foundryd::trace_store::TraceStore;
use foundryd::workflow_tracker::WorkflowTracker;
use serde_json::json;
use tokio::sync::{Notify, broadcast};

/// A client of a service whose repositories are read from a `MemoryGit` of its
/// own, which holds none.
#[allow(
    dead_code,
    reason = "a test file that seeds a repository uses `client_with`"
)]
pub fn client(home: &std::path::Path) -> in_process::Client {
    client_with(home, &MemoryGit::new())
}

/// A client of a service that reads repositories from `git`.
pub fn client_with(home: &std::path::Path, git: &Arc<MemoryGit>) -> in_process::Client {
    let (_ctx, service) = service_reading(
        home,
        sample_registry(home),
        SentinelStore::default_seed(),
        vec![],
        &git.commands(),
    );
    in_process::connect(in_process::serve(service))
}

/// The service over the stores in `home`, holding `registry` and `sentinels`
/// and running `blocks`, and the runtime it shares with whatever else the test
/// drives. It reads repositories with real commands.
#[allow(dead_code, reason = "only the CLI's tests drive the service directly")]
pub fn service_over(
    home: &std::path::Path,
    registry: Registry,
    sentinels: SentinelStore,
    blocks: Vec<Box<dyn foundry_sdk::task_block::TaskBlock>>,
) -> (RuntimeContext, FoundryService) {
    let commands: Arc<RepositoryCommands> = Arc::new(run_repository_command);
    service_reading(home, registry, sentinels, blocks, &commands)
}

/// [`service_over`], reading repositories through `commands`.
pub fn service_reading(
    home: &std::path::Path,
    registry: Registry,
    sentinels: SentinelStore,
    blocks: Vec<Box<dyn foundry_sdk::task_block::TaskBlock>>,
    commands: &Arc<RepositoryCommands>,
) -> (RuntimeContext, FoundryService) {
    let (event_tx, _receiver) = broadcast::channel(64);
    let writer = Arc::new(TraceWriter::new(home.join("traces").to_str().unwrap()));
    let registry = Arc::new(RwLock::new(registry));
    let pacing = foundry_sdk::pacing::PacingPaths {
        limits: home.join("pacing.json"),
        state: home.join("pacing-state.json"),
    };
    let event_writer =
        Arc::new(foundry_engine::event_writer::EventWriter::new(home.join("events")));
    let admission = foundryd::work_admission::DurableWorkAdmission::new(
        home.join("work-items.json"),
        registry.clone(),
        pacing.clone(),
        event_tx.clone(),
        event_writer.clone(),
        writer.clone(),
    )
    .with_campaigns_path(home.join("campaigns.json"))
    .with_commands(Arc::clone(commands));
    let mut engine = Engine::new();
    for block in blocks {
        engine.register(block);
    }
    let ctx = RuntimeContext {
        engine: Arc::new(
            engine
                .with_event_writer(event_writer)
                .with_event_broadcaster(event_tx.clone())
                .with_work_admission(Arc::new(admission)),
        ),
        trace_store: Arc::new(TraceStore::with_trace_writer(
            Duration::from_secs(60),
            writer.clone(),
        )),
        workflow_tracker: Arc::new(WorkflowTracker::new()),
        trace_writer: writer,
        event_tx,
        registry,
    };
    let service = FoundryService::new(
        ctx.clone(),
        StoreConfig {
            campaigns_path: home.join("campaigns.json"),
            work_items_path: home.join("work-items.json"),
            events_dir: home.join("events"),
            registry_path: home.join("registry.json"),
            sentinels: Arc::new(RwLock::new(sentinels)),
            sentinels_path: home.join("sentinels.json"),
            scheduler_reload: Arc::new(Notify::new()),
        },
    )
    .with_pacing(pacing, Arc::new(Notify::new()))
    .with_commands(Arc::clone(commands));
    (ctx, service)
}

/// The daemon's registry: one project, `sample`, checked out beside the stores
/// in the Foundry home.
pub fn sample_registry(home: &std::path::Path) -> Registry {
    serde_json::from_value(json!({"version":2,"projects":[{
        "name":"sample","path":home.join("sample"),"stack":"rust","agent":"codex","repo":"local/sample","branch":"main"}]}))
    .unwrap()
}
