//! The CLI's own generated client, talking in process to the real service.
//!
//! No test here opens a socket or starts a process: the daemon's stores and
//! the files the CLI is told about are in memory. `real_binary.rs` holds the
//! few tests of the installed command.
#![allow(dead_code, reason = "each test file uses the part it needs")]

use std::path::{Path, PathBuf};

use foundry_cli::daemon::unreachable_message;
use foundry_cli::proto::foundry_client::FoundryClient;
use foundry_sdk::campaign::{Campaign, CampaignStore};
use foundry_sdk::files::{self, FileProbe as _};
use foundry_sdk::registry::Registry;
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::task_block::TaskBlock;
use foundry_sdk::test_support::MemoryDir;
use foundryd::proto::foundry_server::FoundryServer;
use foundryd::service::{FoundryService, RuntimeContext};

#[path = "../../../foundryd/tests/support/registered_service.rs"]
pub mod registered_service;

/// The client the commands take, over the generated server itself.
pub type Client = FoundryClient<FoundryServer<FoundryService>>;

/// An address no daemon can answer. It is not a URI, so a command that tries
/// to connect fails before it opens a socket.
pub const NO_DAEMON: &str = "no daemon here";

/// A client for `service`.
pub fn client(service: FoundryService) -> Client {
    FoundryClient::new(FoundryServer::new(service))
}

/// The daemon and the stores it owns.
pub struct Daemon {
    pub home: MemoryDir,
    pub ctx: RuntimeContext,
    pub client: Client,
}

impl Daemon {
    /// A daemon whose registry and sentinels, in memory and on file, are the
    /// ones given.
    pub fn new(registry: Registry, sentinels: SentinelStore) -> Self {
        Self::over(MemoryDir::new(), registry, sentinels, vec![])
    }

    /// A daemon that holds `campaigns` and no project.
    pub fn with_campaigns(campaigns: Vec<Campaign>) -> Self {
        Self::over(
            home_with_campaigns(campaigns),
            no_projects(),
            SentinelStore::default_seed(),
            vec![],
        )
    }

    /// A daemon over the stores already in `home`, running `blocks`.
    pub fn over(
        home: MemoryDir,
        registry: Registry,
        sentinels: SentinelStore,
        blocks: Vec<Box<dyn TaskBlock>>,
    ) -> Self {
        Self::adjusted(home, registry, sentinels, blocks, |service| service)
    }

    /// As [`Self::over`], with `adjust` applied to the service first.
    pub fn adjusted(
        home: MemoryDir,
        registry: Registry,
        sentinels: SentinelStore,
        blocks: Vec<Box<dyn TaskBlock>>,
        adjust: impl FnOnce(FoundryService) -> FoundryService,
    ) -> Self {
        registry.save(&home.path().join("registry.json")).unwrap();
        sentinels.save(&home.path().join("sentinels.json")).unwrap();
        let (ctx, service) =
            registered_service::service_over(home.path(), registry, sentinels, blocks);
        Self {
            home,
            ctx,
            client: client(adjust(service)),
        }
    }

    pub fn path(&self, store: &str) -> PathBuf {
        self.home.path().join(store)
    }

    /// The daemon's campaign store as it is on file now.
    pub fn campaigns(&self) -> CampaignStore {
        CampaignStore::load(&self.path("campaigns.json")).expect("load the campaign store")
    }
}

/// A Foundry home whose campaign store holds `campaigns`.
pub fn home_with_campaigns(campaigns: Vec<Campaign>) -> MemoryDir {
    let home = MemoryDir::new();
    CampaignStore {
        campaigns,
        ..CampaignStore::default()
    }
    .save(&home.path().join("campaigns.json"))
    .expect("seed the campaign store");
    home
}

/// A registry that names no project.
pub fn no_projects() -> Registry {
    Registry {
        version: 2,
        projects: vec![],
    }
}

/// Run an online `command` against no daemon, once with no client-side file
/// and once with a file no command can read. Both times it must fail with the
/// unreachable message naming `offline_hint`, and leave the file as it was.
pub async fn assert_unreachable_leaves_the_client_file_alone(
    offline_hint: &str,
    command: impl AsyncFn(&Path) -> anyhow::Result<()>,
) {
    let home = MemoryDir::new();
    let expected = unreachable_message(NO_DAEMON, Some(offline_hint));

    let absent = home.path().join("absent.json");
    let error = command(&absent).await.expect_err("no daemon answers");
    assert_eq!(error.to_string(), expected);
    assert!(!absent.present(), "{offline_hint}: the client file must stay absent");

    let trap = home.path().join("trap.json");
    let bytes = b"not valid json and must stay untouched";
    files::write(&trap, bytes).unwrap();
    let error = command(&trap).await.expect_err("no daemon answers");
    assert_eq!(error.to_string(), expected);
    assert_eq!(files::read(&trap).unwrap(), bytes, "{offline_hint}: the client file changed");
}
