//! Real gRPC service backed by isolated stores and a registered sample project.
use std::sync::{Arc, RwLock};
use std::time::Duration;

use foundry_blocks::trace_writer::TraceWriter;
use foundry_engine::engine::Engine;
use foundry_sdk::registry::Registry;
use foundry_sdk::sentinel::SentinelStore;
use foundryd::proto::{foundry_client::FoundryClient, foundry_server::FoundryServer};
use foundryd::service::{FoundryService, RuntimeContext, StoreConfig};
use foundryd::trace_store::TraceStore;
use foundryd::workflow_tracker::WorkflowTracker;
use serde_json::json;
use tokio::sync::{Notify, broadcast};
use tokio_stream::wrappers::TcpListenerStream;

pub async fn client(
    home: &std::path::Path,
) -> (FoundryClient<tonic::transport::Channel>, tokio::task::JoinHandle<()>) {
    let (event_tx, _receiver) = broadcast::channel(64);
    let writer = Arc::new(TraceWriter::new(home.join("traces").to_str().unwrap()));
    let registry = Arc::new(RwLock::new(sample_registry(home)));
    let event_writer =
        Arc::new(foundry_engine::event_writer::EventWriter::new(home.join("events")));
    let admission = foundryd::work_admission::DurableWorkAdmission::new(
        home.join("work-items.json"),
        registry.clone(),
        foundry_sdk::pacing::PacingPaths {
            limits: home.join("pacing.json"),
            state: home.join("pacing-state.json"),
        },
        event_tx.clone(),
        event_writer.clone(),
        writer.clone(),
    )
    .with_campaigns_path(home.join("campaigns.json"));
    let ctx = RuntimeContext {
        engine: Arc::new(
            Engine::new()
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
        ctx,
        StoreConfig {
            campaigns_path: home.join("campaigns.json"),
            work_items_path: home.join("work-items.json"),
            events_dir: home.join("events"),
            registry_path: home.join("registry.json"),
            sentinels: Arc::new(RwLock::new(SentinelStore::default_seed())),
            sentinels_path: home.join("sentinels.json"),
            scheduler_reload: Arc::new(Notify::new()),
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(FoundryServer::new(service))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    let client = FoundryClient::connect(format!("http://{addr}")).await.unwrap();
    (client, server)
}

/// The daemon's registry: one project, `sample`, checked out at the Foundry home.
pub fn sample_registry(home: &std::path::Path) -> Registry {
    serde_json::from_value(json!({"version":2,"projects":[{
        "name":"sample","path":home,"stack":"rust","agent":"codex","repo":"local/sample","branch":"main"}]}))
    .unwrap()
}
