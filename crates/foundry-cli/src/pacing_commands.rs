//! CLI handlers for the `foundry pacing` subcommands.
//!
//! `show` is a read: online it renders `GetPacing` directly, and `--offline`
//! reads the ledger, the pacing files and the registry through the same SDK
//! selection the daemon applies, so the two differ only in transport. `pause`
//! and `resume` mutate daemon-owned state through typed gRPC and have no
//! offline path. `drain` pauses every lane, then watches settlements until
//! nothing is running.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result};
use foundry_sdk::pacing::{self, LaneSelection, PacingPaths, PauseState, Snapshot, SnapshotItem};
use foundry_sdk::registry::Registry;
use foundry_sdk::work_item::WorkItemStore;

use crate::daemon::{
    DaemonTransport, connect_daemon_online, connect_daemon_required, status_to_anyhow,
};
use crate::proto::{
    GetPacingRequest, PacingItem, PacingStatus, PausePacingRequest, ResumePacingRequest,
    WatchRequest, foundry_client::FoundryClient,
};
use crate::render;

/// Show the stage: online through `GetPacing`, offline from the files.
pub async fn show(addr: &str, offline: bool, json: bool) -> Result<()> {
    let text = if offline {
        show_offline(
            &foundry_sdk::paths::work_items_path(),
            &PacingPaths::from_env(),
            &foundry_sdk::paths::registry_path(),
            json,
        )?
    } else {
        let mut client = connect_daemon_required(addr, "foundry pacing show --offline").await?;
        show_with(&mut client, json).await?
    };
    print!("{text}");
    Ok(())
}

/// The stage as the daemon behind `client` reports it.
pub async fn show_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    json: bool,
) -> Result<String> {
    Ok(show_text(&fetch(client).await?, json))
}

/// The stage as the client-side files record it.
pub fn show_offline(
    work_items_path: &std::path::Path,
    pacing: &PacingPaths,
    registry_path: &std::path::Path,
    json: bool,
) -> Result<String> {
    Ok(show_text(&load_offline(work_items_path, pacing, registry_path)?, json))
}

fn show_text(status: &PacingStatus, json: bool) -> String {
    if json {
        render::pacing::show_json(status)
    } else {
        render::pacing::show(status)
    }
}

async fn fetch<T: DaemonTransport>(client: &mut FoundryClient<T>) -> Result<PacingStatus> {
    client
        .get_pacing(GetPacingRequest {})
        .await
        .map_err(status_to_anyhow)?
        .into_inner()
        .pacing
        .context("daemon returned no pacing status")
}

/// Read the stage straight from the client-side files, through the same
/// selection the daemon applies.
pub(crate) fn load_offline(
    work_items_path: &std::path::Path,
    pacing: &PacingPaths,
    registry_path: &std::path::Path,
) -> Result<PacingStatus> {
    let store = WorkItemStore::load(work_items_path).with_context(|| {
        format!("could not read the work-item ledger at {}", work_items_path.display())
    })?;
    let limits = pacing::Limits::load(&pacing.limits).with_context(|| {
        format!("could not read the pacing limits at {}", pacing.limits.display())
    })?;
    let pauses = PauseState::load(&pacing.state).with_context(|| {
        format!("could not read the pacing state at {}", pacing.state.display())
    })?;
    let registry = match Registry::load(registry_path) {
        Ok(registry) => registry,
        Err(foundry_sdk::error::StoreError::NotFound { .. }) => Registry {
            version: 2,
            projects: vec![],
        },
        Err(error) => {
            return Err(error).with_context(|| {
                format!("could not read the registry at {}", registry_path.display())
            });
        }
    };
    let repository_of = |project: &str| pacing::repository_key(&registry, project);
    Ok(snapshot_to_proto(&pacing::snapshot(
        &store.items,
        &limits,
        &pauses,
        &repository_of,
    )))
}

/// Wire form of one snapshot item, matching what the daemon would have sent.
fn item_to_proto(item: &SnapshotItem) -> PacingItem {
    PacingItem {
        id: item.id.clone(),
        project: item.project.clone(),
        repository: item.repository.clone(),
        kind: item.kind.tag().to_string(),
        lane: item.lane.tag().to_string(),
        state: item.state.tag().to_string(),
        reason: item.reason.clone(),
        since: item.since.map_or_default(|at| at.to_rfc3339()),
    }
}

/// Wire form of the stage, matching what the daemon would have sent.
fn snapshot_to_proto(snapshot: &Snapshot) -> PacingStatus {
    PacingStatus {
        max_running: snapshot.max_running as u64,
        running: snapshot.running.len() as u64,
        paused_lanes: snapshot.paused.iter().map(|lane| lane.tag().to_string()).collect(),
        running_items: snapshot.running.iter().map(item_to_proto).collect(),
        waiting_items: snapshot.waiting.iter().map(item_to_proto).collect(),
    }
}

/// The lanes a `--lane` value names, validated here so a typo is refused
/// before the daemon is asked.
pub fn lanes_for(lane: &str) -> Result<Vec<String>> {
    let selection = LaneSelection::parse(lane.trim()).with_context(|| {
        format!("--lane takes interactive, campaign, maintenance or all; got '{lane}'")
    })?;
    Ok(selection.lanes().iter().map(|lane| lane.tag().to_string()).collect())
}

/// Pause new starts in `lane`.
pub async fn pause(addr: &str, offline: bool, lane: &str, origin: Option<&str>) -> Result<()> {
    anyhow::ensure!(!offline, "pacing pause requires foundryd; --offline is not supported");
    let lanes = lanes_for(lane)?;
    let mut client = connect_daemon_online(addr).await?;
    let origin = crate::origin::local_operator_origin(origin);
    print!("{}", pause_with(&mut client, lanes, origin).await?);
    Ok(())
}

/// Pause `lanes` through the daemon behind `client`.
pub async fn pause_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    lanes: Vec<String>,
    operator_origin: String,
) -> Result<String> {
    let status = pause_lanes(client, lanes, operator_origin).await?;
    Ok(render::pacing::lanes_notice("paused", &status))
}

async fn pause_lanes<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    lanes: Vec<String>,
    operator_origin: String,
) -> Result<PacingStatus> {
    client
        .pause_pacing(PausePacingRequest {
            lanes,
            operator_origin,
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner()
        .pacing
        .context("daemon returned no pacing status")
}

/// Allow new starts in `lane` again.
pub async fn resume(addr: &str, offline: bool, lane: &str, origin: Option<&str>) -> Result<()> {
    anyhow::ensure!(!offline, "pacing resume requires foundryd; --offline is not supported");
    let lanes = lanes_for(lane)?;
    let mut client = connect_daemon_online(addr).await?;
    let origin = crate::origin::local_operator_origin(origin);
    print!("{}", resume_with(&mut client, lanes, origin).await?);
    Ok(())
}

/// Resume `lanes` through the daemon behind `client`.
pub async fn resume_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    lanes: Vec<String>,
    operator_origin: String,
) -> Result<String> {
    let status = client
        .resume_pacing(ResumePacingRequest {
            lanes,
            operator_origin,
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner()
        .pacing
        .context("daemon returned no pacing status")?;
    Ok(render::pacing::lanes_notice("resumed", &status))
}

/// What `drain` still waits on: the running items by id, kept current from
/// the settlement events the watch stream delivers.
#[derive(Debug, Default)]
pub(crate) struct Drain {
    running: BTreeMap<String, PacingItem>,
}

impl Drain {
    /// Start from the daemon's running list.
    pub(crate) fn new(running: &[PacingItem]) -> Self {
        Self {
            running: running.iter().map(|item| (item.id.clone(), item.clone())).collect(),
        }
    }

    /// Whether nothing is running any more.
    pub(crate) fn is_idle(&self) -> bool {
        self.running.is_empty()
    }

    /// The items still running, in id order.
    pub(crate) fn remaining(&self) -> Vec<PacingItem> {
        self.running.values().cloned().collect()
    }

    /// Note one watched event. A `work_item_settled` or `work_item_cancelled`
    /// for an item still running takes it off the list and returns the line
    /// to print; anything else returns `None`.
    pub(crate) fn observe(&mut self, event_type: &str, payload_json: &str) -> Option<String> {
        if event_type != "work_item_settled" && event_type != "work_item_cancelled" {
            return None;
        }
        let payload: serde_json::Value = serde_json::from_str(payload_json).ok()?;
        let id = payload.get("item_id")?.as_str()?;
        self.running.remove(id)?;
        let state = payload.get("state").and_then(serde_json::Value::as_str).unwrap_or("settled");
        let reason = payload.get("reason").and_then(serde_json::Value::as_str).unwrap_or("");
        Some(render::pacing::drained_line(id, state, reason))
    }

    /// A running item the stream never settles is checked against a fresh
    /// `GetPacing`: anything no longer running there is gone.
    pub(crate) fn reconcile(&mut self, running: &[PacingItem]) {
        self.running = running.iter().map(|item| (item.id.clone(), item.clone())).collect();
    }
}

/// Pause every lane, then wait until nothing is running, printing each item
/// as it settles. Exits 0 once idle; with `--timeout`, exits non-zero naming
/// what still runs.
pub async fn drain(
    addr: &str,
    offline: bool,
    timeout: Option<&str>,
    origin: Option<&str>,
) -> Result<()> {
    anyhow::ensure!(!offline, "pacing drain requires foundryd; --offline is not supported");
    let deadline = timeout
        .map(|text| {
            let now = foundry_sdk::time::UtcDateTime::now();
            let at = crate::commands::parse_not_before(text, now)?;
            std::time::Duration::try_from(at - now)
                .context("--timeout must be a duration ahead, such as 30m")
        })
        .transpose()?
        .map(|wait| tokio::time::Instant::now() + wait);

    let mut client = connect_daemon_online(addr).await?;
    let origin = crate::origin::local_operator_origin(origin);
    let idle = drain_with(&mut client, deadline, origin, &mut |text| print!("{text}")).await?;
    if !idle {
        std::process::exit(1);
    }
    Ok(())
}

/// Drain through the daemon behind `client`, giving `out` each piece of text
/// as it happens. `true` once nothing runs, `false` if `deadline` came first.
pub async fn drain_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    deadline: Option<tokio::time::Instant>,
    operator_origin: String,
    out: &mut dyn FnMut(&str),
) -> Result<bool> {
    // Subscribe before pausing so no settlement slips between the list and
    // the stream.
    let mut stream = client
        .watch(WatchRequest {
            project: String::new(),
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner();
    let status = pause_lanes(client, lanes_for("all")?, operator_origin).await?;
    out(&render::pacing::lanes_notice("paused every lane", &status));
    let mut drain = Drain::new(&status.running_items);
    if drain.is_idle() {
        out("idle: nothing is running\n");
        return Ok(true);
    }
    out(&format!("waiting for {} running item(s) to settle\n", drain.remaining().len()));

    while !drain.is_idle() {
        if deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) {
            let fresh = fetch(client).await?;
            drain.reconcile(&fresh.running_items);
            if drain.is_idle() {
                break;
            }
            out(&render::pacing::still_running(&drain.remaining()));
            return Ok(false);
        }
        // Typed settlement can precede cleanup without another settlement fact.
        // Poll occupancy as well as consuming the event stream.
        let Ok(message) =
            tokio::time::timeout(std::time::Duration::from_secs(1), stream.message()).await
        else {
            let fresh = fetch(client).await?;
            drain.reconcile(&fresh.running_items);
            continue;
        };
        let Some(event) = message.map_err(status_to_anyhow)? else {
            // The stream closed under us; the daemon is the authority on
            // what still runs.
            let fresh = fetch(client).await?;
            drain.reconcile(&fresh.running_items);
            if !drain.is_idle() {
                anyhow::bail!("the watch stream closed with items still running");
            }
            break;
        };
        if let Some(line) = drain.observe(&event.event_type, &event.payload_json) {
            out(&line);
            // A task verdict may precede cleanup; only admission owns capacity.
            let fresh = fetch(client).await?;
            drain.reconcile(&fresh.running_items);
        }
    }
    out("idle: nothing is running\n");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running(id: &str) -> PacingItem {
        PacingItem {
            id: id.to_string(),
            project: "alpha".to_string(),
            repository: "alpha".to_string(),
            kind: "task".to_string(),
            lane: "interactive".to_string(),
            state: "running".to_string(),
            reason: "running".to_string(),
            since: String::new(),
        }
    }

    #[test]
    fn drain_takes_items_off_the_list_as_their_settlements_arrive() {
        let mut drain = Drain::new(&[running("wi_a"), running("wi_b")]);
        assert!(!drain.is_idle());
        assert!(drain.observe("task_run_completed", "{}").is_none(), "not a settlement");
        assert!(
            drain
                .observe("work_item_settled", r#"{"item_id":"wi_other","state":"landed"}"#)
                .is_none(),
            "a settlement of something not running prints nothing"
        );
        let line = drain
            .observe("work_item_settled", r#"{"item_id":"wi_a","state":"landed","reason":"done"}"#)
            .expect("wi_a settled");
        assert_eq!(line, "settled wi_a: landed — done\n");
        assert_eq!(drain.remaining().len(), 1);
        let line = drain
            .observe(
                "work_item_cancelled",
                r#"{"item_id":"wi_b","state":"cancelled","reason":"stopped"}"#,
            )
            .expect("wi_b cancelled");
        assert_eq!(line, "settled wi_b: cancelled — stopped\n");
        assert!(drain.is_idle());
    }

    #[test]
    fn a_settled_task_with_cleanup_running_still_prevents_drain_completion() {
        let item = running("wi_cleanup");
        let mut drain = Drain::new(std::slice::from_ref(&item));
        drain.observe("work_item_settled", r#"{"item_id":"wi_cleanup","state":"landed"}"#);
        drain.reconcile(&[item]);
        assert!(!drain.is_idle());
        drain.reconcile(&[]);
        assert!(drain.is_idle());
    }

    #[test]
    fn drain_reconciles_against_a_fresh_running_list() {
        let mut drain = Drain::new(&[running("wi_a"), running("wi_b")]);
        drain.reconcile(&[running("wi_b")]);
        assert_eq!(
            drain.remaining().iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            vec!["wi_b"]
        );
    }

    #[test]
    fn a_lane_value_is_validated_before_the_daemon_is_asked() {
        assert_eq!(lanes_for("all").unwrap(), vec!["interactive", "campaign", "maintenance"]);
        assert_eq!(lanes_for("campaign").unwrap(), vec!["campaign"]);
        let err = lanes_for("nightly").unwrap_err();
        assert!(err.to_string().contains("--lane takes"), "{err}");
    }

    #[test]
    fn offline_show_reads_the_files_and_keys_repositories_from_the_registry() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let ledger = dir.path().join("work-items.json");
        let pacing = PacingPaths {
            limits: dir.path().join("pacing.json"),
            state: dir.path().join("pacing-state.json"),
        };
        foundry_sdk::files::write(&pacing.limits, r#"{"max_running": 3}"#).unwrap();
        let mut pauses = PauseState::default();
        pauses.pause(&[foundry_sdk::work_item::WorkLane::Campaign]);
        pauses.save(&pacing.state).unwrap();
        let root = foundry_sdk::event::Event::new(
            foundry_sdk::event::EventType::ExecutionRequested,
            "alpha".to_string(),
            foundry_sdk::throttle::Throttle::Full,
            serde_json::json!({"project": "alpha", "workflow": "task", "prompt": "x"}),
        );
        let mut queued = foundry_sdk::work_item::WorkItem::queued(
            foundry_sdk::work_item::WorkItemSpec {
                project: "alpha".to_string(),
                objective: "x".to_string(),
                kind: foundry_sdk::work_item::WorkItemKind::Task,
                lane: foundry_sdk::work_item::WorkLane::Interactive,
                origin: "test".to_string(),
                trace_id: None,
            },
            root,
            foundry_sdk::time::UtcDateTime::now(),
        );
        queued.reason = "ready".to_string();
        let mut running = queued.clone();
        running.id = "wi_running".to_string();
        running.start(foundry_sdk::time::UtcDateTime::now());
        WorkItemStore {
            version: 1,
            items: vec![queued.clone(), running],
        }
        .save(&ledger)
        .unwrap();

        let status =
            load_offline(&ledger, &pacing, &dir.path().join("absent-registry.json")).unwrap();
        assert_eq!(status.max_running, 3);
        assert_eq!(status.running, 1);
        assert_eq!(status.paused_lanes, vec!["campaign".to_string()]);
        assert_eq!(status.running_items[0].id, "wi_running");
        assert_eq!(status.running_items[0].repository, "alpha", "no registry: the project name");
        assert_eq!(status.waiting_items[0].id, queued.id);
        assert_eq!(status.waiting_items[0].reason, "ready");
    }
}
