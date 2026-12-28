//! Real gRPC service backed by isolated stores and a registered sample project.
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[path = "in_process.rs"]
pub mod in_process;

use foundry_blocks::trace_writer::TraceWriter;
use foundry_engine::engine::Engine;
use foundry_sdk::registry::Registry;
use foundry_sdk::sentinel::SentinelStore;
use foundryd::service::{FoundryService, RuntimeContext, StoreConfig};
use foundryd::trace_store::TraceStore;
use foundryd::workflow_tracker::WorkflowTracker;
use serde_json::json;
use tokio::sync::{Notify, broadcast};

pub fn client(home: &std::path::Path) -> in_process::Client {
    let (_ctx, service) =
        service_over(home, sample_registry(home), SentinelStore::default_seed(), vec![]);
    in_process::connect(in_process::serve(service))
}

/// The service over the stores in `home`, holding `registry` and `sentinels`
/// and running `blocks`, and the runtime it shares with whatever else the test
/// drives.
pub fn service_over(
    home: &std::path::Path,
    registry: Registry,
    sentinels: SentinelStore,
    blocks: Vec<Box<dyn foundry_sdk::task_block::TaskBlock>>,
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
    .with_campaigns_path(home.join("campaigns.json"));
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
    .with_pacing(pacing, Arc::new(Notify::new()));
    (ctx, service)
}

/// The daemon's registry: one project, `sample`, checked out at the Foundry home.
pub fn sample_registry(home: &std::path::Path) -> Registry {
    serde_json::from_value(json!({"version":2,"projects":[{
        "name":"sample","path":home,"stack":"rust","agent":"codex","repo":"local/sample","branch":"main"}]}))
    .unwrap()
}
