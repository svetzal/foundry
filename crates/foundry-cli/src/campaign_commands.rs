//! CLI handlers for the `foundry campaign` subcommands.
//!
//! The default online path for every `foundry campaign` subcommand is
//! daemon-authoritative: it goes through typed gRPC and must not read, create,
//! or mutate `FOUNDRY_CAMPAIGNS_PATH`. Explicit `--offline` remains the only
//! direct-file recovery path.

use foundry_sdk::files::FileProbe as _;
use std::path::{Component, Path};

use anyhow::{Context, Result, bail};
use foundry_sdk::campaign::{
    Campaign, CampaignStatus, CampaignStore, DoneEvidence, Transition, check_inline_context_budget,
};
use foundry_sdk::registry::Registry;
use foundry_sdk::time::UtcDateTime;

use crate::daemon::{DaemonTransport, connect_daemon_required, status_to_anyhow};
use crate::proto::foundry_client::FoundryClient;
use crate::proto::{
    AddCampaignRequest, AdvanceCampaignRequest, CancelCampaignRequest, CompleteCampaignRequest,
    DecideCampaignRequest, EditCampaignRequest, GetCampaignRequest, GetWorkItemRequest,
    ListCampaignsRequest, PauseCampaignRequest, ResumeCampaignRequest, WatchRequest,
};
use crate::render;
use crate::workflow_commands::show_trace;

pub async fn add(
    store_path: &Path,
    registry_path: &Path,
    addr: &str,
    offline: bool,
    file: &Path,
) -> Result<()> {
    let output = add_and_render(store_path, registry_path, addr, offline, file).await?;
    print!("{output}");
    Ok(())
}

pub async fn add_and_render(
    store_path: &Path,
    registry_path: &Path,
    addr: &str,
    offline: bool,
    file: &Path,
) -> Result<String> {
    let content = foundry_sdk::files::read_to_string(file)
        .with_context(|| format!("read campaign definition {}", file.display()))?;
    let campaign: Campaign = serde_json::from_str(&content)
        .with_context(|| format!("parse campaign definition {}", file.display()))?;

    if offline {
        validate_campaign_definition(&campaign, registry_path)?;
        let mut guard = CampaignStore::lock_exclusive(store_path)?;
        let name = campaign.name.clone();
        let note = render::campaign::gate_probes_offline_note(&campaign.done_evidence);
        guard.store.add(campaign)?;
        guard.save()?;
        return Ok(format!("Added campaign '{name}'.\n{note}"));
    }

    let mut client =
        connect_daemon_required(addr, &campaign_offline_hint("add <definition.json>")).await?;
    add_with(&mut client, content).await
}

/// Add the campaign `definition_json` defines, through the daemon behind `client`.
pub async fn add_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    definition_json: String,
) -> Result<String> {
    let response = client
        .add_campaign(AddCampaignRequest { definition_json })
        .await
        .map_err(status_to_anyhow)?
        .into_inner();
    let detail = response
        .campaign
        .ok_or_else(|| anyhow::anyhow!("daemon returned no campaign in AddCampaignResponse"))?;
    Ok(format!(
        "{}{}",
        render::campaign::campaign_detail_proto(&detail),
        render::campaign::gate_probes_section(
            &response.gate_probes,
            response.gate_probe_error.as_deref()
        )
    ))
}

/// Replace a campaign's done evidence with the JSON array in `file`, the
/// shape of a definition's `done_evidence`, recording `reason` as an owner
/// decision. Online, the daemon also runs the new gates against trunk and the
/// output ends with their results; `--offline` has no gate runner and says so.
pub async fn edit_and_render(
    store_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    file: &Path,
    reason: &str,
) -> Result<String> {
    let content = foundry_sdk::files::read_to_string(file)
        .with_context(|| format!("read done evidence {}", file.display()))?;
    let evidence: Vec<DoneEvidence> = serde_json::from_str(&content)
        .with_context(|| format!("parse done evidence {}", file.display()))?;
    if reason.trim().is_empty() {
        bail!("reason must be non-empty");
    }
    if offline {
        return edit_offline_and_render(store_path, name, evidence, reason);
    }

    let mut client = connect_daemon_required(
        addr,
        &campaign_offline_hint(&format!("edit {name} --done-evidence <file> --reason <text>")),
    )
    .await?;
    edit_with(&mut client, name, content, reason).await
}

/// Replace a campaign's done evidence through the daemon behind `client`.
pub async fn edit_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
    done_evidence_json: String,
    reason: &str,
) -> Result<String> {
    let response = client
        .edit_campaign(EditCampaignRequest {
            name: name.to_string(),
            done_evidence_json,
            reason: reason.to_string(),
            formation_prompt_bytes: None,
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner();
    let detail = response
        .campaign
        .ok_or_else(|| anyhow::anyhow!("daemon returned no campaign in EditCampaignResponse"))?;
    Ok(format!(
        "{}{}",
        render::campaign::campaign_detail_proto(&detail),
        render::campaign::gate_probes_section(
            &response.gate_probes,
            response.gate_probe_error.as_deref()
        )
    ))
}

pub async fn edit(
    store_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    file: &Path,
    reason: &str,
) -> Result<()> {
    let output = edit_and_render(store_path, addr, offline, name, file, reason).await?;
    print!("{output}");
    Ok(())
}

/// Change a campaign's formation prompt limit, recording `reason` as an owner
/// decision. No gate runs, online or offline.
pub async fn edit_prompt_limit(
    store_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    bytes: usize,
    reason: &str,
) -> Result<()> {
    let output = if offline {
        edit_prompt_limit_offline(store_path, name, bytes, reason)?
    } else {
        let hint = format!("edit {name} --formation-prompt-bytes <n> --reason <text>");
        let mut client = connect_daemon_required(addr, &campaign_offline_hint(&hint)).await?;
        edit_prompt_limit_with(&mut client, name, bytes, reason).await?
    };
    print!("{output}");
    Ok(())
}

/// The request that changes a formation prompt limit. It leaves
/// `done_evidence_json` empty, which a daemon that predates the limit refuses
/// as invalid JSON.
fn prompt_limit_request(name: &str, bytes: usize, reason: &str) -> Result<EditCampaignRequest> {
    Ok(EditCampaignRequest {
        name: name.to_string(),
        done_evidence_json: String::new(),
        reason: reason.to_string(),
        formation_prompt_bytes: Some(u64::try_from(bytes)?),
    })
}

/// Change a campaign's formation prompt limit through the daemon behind
/// `client`.
pub async fn edit_prompt_limit_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
    bytes: usize,
    reason: &str,
) -> Result<String> {
    let detail = client
        .edit_campaign(prompt_limit_request(name, bytes, reason)?)
        .await
        .map_err(status_to_anyhow)?
        .into_inner()
        .campaign
        .ok_or_else(|| anyhow::anyhow!("daemon returned no campaign in EditCampaignResponse"))?;
    Ok(render::campaign::campaign_detail_proto(&detail))
}

/// Change a campaign's formation prompt limit in the store at `store_path`.
pub fn edit_prompt_limit_offline(
    store_path: &Path,
    name: &str,
    bytes: usize,
    reason: &str,
) -> Result<String> {
    let mut guard = CampaignStore::lock_exclusive(store_path)?;
    let campaign = guard
        .store
        .find_mut(name)
        .ok_or_else(|| anyhow::anyhow!("campaign '{name}' not found"))?;
    campaign.change_formation_prompt_limit(bytes, reason, UtcDateTime::now())?;
    let rendered = render::campaign::campaign_detail_proto(&detail_to_proto(campaign));
    guard.save()?;
    Ok(rendered)
}

pub async fn list(store_path: &Path, addr: &str, offline: bool) -> Result<()> {
    let text = if offline {
        list_offline(store_path)?
    } else {
        let mut client = connect_daemon_required(addr, &campaign_offline_hint("list")).await?;
        list_with(&mut client).await?
    };
    print!("{text}");
    Ok(())
}

/// The campaigns of the daemon behind `client`.
pub async fn list_with<T: DaemonTransport>(client: &mut FoundryClient<T>) -> Result<String> {
    let campaigns = client
        .list_campaigns(ListCampaignsRequest {
            project: String::new(),
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner()
        .campaigns;
    Ok(if campaigns.is_empty() {
        NO_CAMPAIGNS.to_string()
    } else {
        render::campaign::campaign_table_proto(&campaigns)
    })
}

/// The campaigns in the store at `store_path`.
pub fn list_offline(store_path: &Path) -> Result<String> {
    let campaigns = CampaignStore::load(store_path)?.campaigns;
    Ok(if campaigns.is_empty() {
        NO_CAMPAIGNS.to_string()
    } else {
        render::campaign::campaign_table(&campaigns)
    })
}

const NO_CAMPAIGNS: &str = "No campaigns configured.\n";

/// Show one campaign, then its cycles as the work-item ledger records them.
///
/// The cycles come from the ledger through the `ListWorkItems` source filter
/// (`campaign:<name>`), never by inferring them from traces. Offline, the
/// ledger file is read through the same selection `foundry queue --offline`
/// applies, so the two paths differ only in transport.
///
/// An escalated campaign prints why it waits on its owner. Offline applies the
/// daemon's rule: the reason comes from the campaign record, or, for an
/// escalation that predates the record, from the newest `campaign_escalated`
/// event in `events_dir`. The human and JSON forms render from the same data.
pub async fn show(
    paths: ShowPaths<'_>,
    addr: &str,
    offline: bool,
    name: &str,
    json: bool,
) -> Result<()> {
    let text = if offline {
        show_offline(paths, name, json)?
    } else {
        let mut client =
            connect_daemon_required(addr, &campaign_offline_hint(&format!("show {name}"))).await?;
        show_with(&mut client, name, json).await?
    };
    print!("{text}");
    Ok(())
}

/// One campaign and its cycles, as the daemon behind `client` holds them.
pub async fn show_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
    json: bool,
) -> Result<String> {
    let cycles = crate::queue_commands::SourceFilter::campaign(name);
    let detail = get_campaign(client, name).await?;
    let items = client
        .list_work_items(crate::queue_commands::list_request(Some(&cycles)))
        .await
        .map_err(status_to_anyhow)?
        .into_inner()
        .items;
    Ok(show_text(&detail, &items, json))
}

/// One campaign and its cycles, read from the client-side files in `paths`.
pub fn show_offline(paths: ShowPaths<'_>, name: &str, json: bool) -> Result<String> {
    let cycles = crate::queue_commands::SourceFilter::campaign(name);
    let mut store = CampaignStore::load(paths.campaigns)?;
    foundry_sdk::campaign::escalation::resolve_open_escalations(
        &mut store.campaigns,
        paths.events_dir,
    )
    .context("could not read campaign escalations from the event log")?;
    let campaign =
        store.find(name).ok_or_else(|| anyhow::anyhow!("campaign '{name}' not found"))?;
    let items = crate::queue_commands::load_offline_selected(paths.work_items, Some(&cycles))?;
    Ok(show_text(&detail_to_proto(campaign), &items, json))
}

fn show_text(
    detail: &crate::proto::CampaignDetail,
    items: &[crate::proto::WorkItem],
    json: bool,
) -> String {
    if json {
        render::campaign::campaign_show_json(detail, items)
    } else {
        format!(
            "{}\n{}",
            render::campaign::campaign_detail_proto(detail),
            render::campaign::campaign_cycles(items)
        )
    }
}

async fn get_campaign<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
) -> Result<crate::proto::CampaignDetail> {
    client
        .get_campaign(GetCampaignRequest {
            name: name.to_string(),
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner()
        .campaign
        .ok_or_else(|| anyhow::anyhow!("daemon returned no campaign in GetCampaignResponse"))
}

/// The client-side files `campaign show --offline` reads.
#[derive(Debug, Clone, Copy)]
pub struct ShowPaths<'a> {
    /// The campaign store.
    pub campaigns: &'a Path,
    /// The work-item ledger, for the campaign's cycles.
    pub work_items: &'a Path,
    /// The event log, for escalations that predate the campaign record.
    pub events_dir: &'a Path,
}

/// Wire summary of one campaign, matching what `ListCampaigns` would have
/// sent, so `foundry queue --offline` renders escalated campaigns through the
/// same functions as the online path.
pub(crate) fn summary_to_proto(campaign: &Campaign) -> crate::proto::Campaign {
    crate::proto::Campaign {
        initiative: campaign.initiative.clone(),
        recovery: campaign.recovery.as_ref().map(render::recovery::to_proto),
        providers: Some(crate::proto::StageProviders {
            formation: campaign.providers.formation.map(|p| p.to_string()),
            execution: campaign.providers.execution.map(|p| p.to_string()),
            review: campaign.providers.review.map(|p| p.to_string()),
        }),
        name: campaign.name.clone(),
        project: campaign.project.clone(),
        mission: campaign.mission.clone(),
        status: campaign.status.to_string(),
        cycles_completed: campaign.cycles_completed,
        cycles_landed: campaign.cycles_landed,
        max_cycles: campaign.budget.max_cycles,
        authorized_by: campaign.authorized_by.clone().unwrap_or_default(),
        agent_provider: campaign.agent_provider.clone().unwrap_or_default(),
        last_run_event_id: campaign.last_run_event_id.clone().unwrap_or_default(),
        open_escalation: campaign
            .open_escalation
            .as_ref()
            .map(render::campaign::escalation_to_proto),
    }
}

/// Wire form of one campaign's detail, matching what `GetCampaign` would have
/// sent, so `--offline` renders through the same functions as the online path.
pub(crate) fn detail_to_proto(campaign: &Campaign) -> crate::proto::CampaignDetail {
    crate::proto::CampaignDetail {
        initiative: campaign.initiative.clone(),
        recovery: campaign.recovery.as_ref().map(render::recovery::to_proto),
        providers: Some(crate::proto::StageProviders {
            formation: campaign.providers.formation.map(|p| p.to_string()),
            execution: campaign.providers.execution.map(|p| p.to_string()),
            review: campaign.providers.review.map(|p| p.to_string()),
        }),
        name: campaign.name.clone(),
        project: campaign.project.clone(),
        mission: campaign.mission.clone(),
        status: campaign.status.to_string(),
        cycles_completed: campaign.cycles_completed,
        cycles_landed: campaign.cycles_landed,
        max_cycles: campaign.budget.max_cycles,
        formation_prompt_bytes: u64::try_from(campaign.budget.stages.formation_prompt_bytes).ok(),
        authorized_by: campaign.authorized_by.clone().unwrap_or_default(),
        agent_provider: campaign.agent_provider.clone().unwrap_or_default(),
        last_run_event_id: campaign.last_run_event_id.clone().unwrap_or_default(),
        intent_refs: campaign.intent_refs.clone(),
        context_paths: campaign.context_paths.clone(),
        done_evidence: done_evidence_to_proto(&campaign.done_evidence),
        escalation: campaign.escalation.clone(),
        owner_decisions: campaign
            .owner_decisions
            .iter()
            .map(|decision| crate::proto::OwnerDecision {
                decision: decision.decision.clone(),
                authorized_by: decision.authorized_by.clone(),
                decided_at: decision.decided_at.to_rfc3339(),
                done_evidence_amendment: decision.done_evidence_amendment.as_ref().map(
                    |amendment| crate::proto::DoneEvidenceAmendment {
                        previous: done_evidence_to_proto(&amendment.previous),
                        replacement: done_evidence_to_proto(&amendment.replacement),
                    },
                ),
            })
            .collect(),
        open_escalation: campaign
            .open_escalation
            .as_ref()
            .map(render::campaign::escalation_to_proto),
    }
}

/// Wire form of done evidence, matching what the daemon sends.
fn done_evidence_to_proto(evidence: &[DoneEvidence]) -> Vec<crate::proto::DoneEvidence> {
    evidence
        .iter()
        .map(|evidence| match evidence {
            DoneEvidence::Gate {
                command,
                required,
                artifacts,
            } => crate::proto::DoneEvidence {
                kind: "gate".to_string(),
                command: command.clone(),
                required: *required,
                statement: String::new(),
                artifacts: artifacts.clone(),
            },
            DoneEvidence::Review { statement } => crate::proto::DoneEvidence {
                kind: "review".to_string(),
                command: String::new(),
                required: false,
                statement: statement.clone(),
                artifacts: vec![],
            },
        })
        .collect()
}

/// Pause a campaign via the daemon (online path) or the campaign store
/// (offline path).
pub async fn pause_and_render(
    store_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
) -> Result<String> {
    if offline {
        pause_offline(store_path, name)?;
        return Ok(format!("Campaign '{name}' is now paused.\n"));
    }

    let mut client =
        connect_daemon_required(addr, &campaign_offline_hint(&format!("pause {name}"))).await?;
    pause_with(&mut client, name).await
}

/// Pause a campaign through the daemon behind `client`.
pub async fn pause_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
) -> Result<String> {
    let detail = client
        .pause_campaign(PauseCampaignRequest {
            name: name.to_string(),
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner()
        .campaign
        .ok_or_else(|| anyhow::anyhow!("daemon returned no campaign in PauseCampaignResponse"))?;
    Ok(render::campaign::campaign_detail_proto(&detail))
}

pub async fn pause(store_path: &Path, addr: &str, offline: bool, name: &str) -> Result<()> {
    let output = pause_and_render(store_path, addr, offline, name).await?;
    print!("{output}");
    Ok(())
}

pub async fn decide_and_render(
    store_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    decision: &str,
    add_cycles: u64,
) -> Result<String> {
    if offline {
        return decide_offline_and_render(store_path, name, decision, add_cycles);
    }

    let mut client =
        connect_daemon_required(addr, &campaign_offline_hint(&format!("decide {name}"))).await?;
    decide_with(&mut client, name, decision, add_cycles).await
}

/// Record an owner decision through the daemon behind `client`.
pub async fn decide_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
    decision: &str,
    add_cycles: u64,
) -> Result<String> {
    let detail = client
        .decide_campaign(DecideCampaignRequest {
            name: name.to_string(),
            decision: decision.to_string(),
            add_cycles,
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner()
        .campaign
        .ok_or_else(|| anyhow::anyhow!("daemon returned no campaign in DecideCampaignResponse"))?;
    Ok(render::campaign::campaign_detail_proto(&detail))
}

pub async fn decide(
    store_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    decision: &str,
    add_cycles: u64,
) -> Result<()> {
    let output = decide_and_render(store_path, addr, offline, name, decision, add_cycles).await?;
    print!("{output}");
    Ok(())
}

/// Complete campaign `name` through the daemon, or with `offline` directly
/// against `store_path`, refusing as the daemon does while the work-item
/// ledger at `work_items_path` holds open trunk CI follow-ups of its project.
pub async fn complete_and_render(
    store_path: &Path,
    work_items_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    reason: &str,
) -> Result<String> {
    if offline {
        return complete_offline_and_render(store_path, work_items_path, name, reason);
    }

    let mut client =
        connect_daemon_required(addr, &campaign_offline_hint(&format!("complete {name}"))).await?;
    complete_with(&mut client, name, reason).await
}

/// Complete a campaign through the daemon behind `client`.
pub async fn complete_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
    reason: &str,
) -> Result<String> {
    let detail = client
        .complete_campaign(CompleteCampaignRequest {
            name: name.to_string(),
            reason: reason.to_string(),
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner()
        .campaign
        .ok_or_else(|| {
            anyhow::anyhow!("daemon returned no campaign in CompleteCampaignResponse")
        })?;
    Ok(render::campaign::campaign_detail_proto(&detail))
}

pub async fn complete(
    store_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    reason: &str,
) -> Result<()> {
    let work_items_path = foundry_sdk::paths::work_items_path();
    let output =
        complete_and_render(store_path, &work_items_path, addr, offline, name, reason).await?;
    print!("{output}");
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "one parameter per CLI flag; a struct would add indirection without removing a decision"
)]
pub async fn cancel(
    store_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    reason: &str,
    terminate_now: bool,
    discard_work: bool,
) -> Result<()> {
    let output =
        cancel_and_render(store_path, addr, offline, name, reason, terminate_now, discard_work)
            .await?;
    print!("{output}");
    Ok(())
}

#[allow(clippy::too_many_arguments, reason = "see `cancel`")]
pub async fn cancel_and_render(
    store_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    reason: &str,
    terminate_now: bool,
    discard_work: bool,
) -> Result<String> {
    // Checked here rather than with clap's `requires` so the operator gets the
    // reason, not just a usage line: this coupling is a fact about the domain,
    // and someone reaching for `--discard-work` has a mental model worth
    // correcting.
    if discard_work && !terminate_now {
        bail!(
            "--discard-work applies to the in-flight cycle's uncommitted work, which only \
             exists when that cycle is terminated with --now. A graceful cancel lets the cycle \
             finish, and Foundry commits and preserves its work before stopping.\n\n  \
             stop now, throw the in-flight work away:  foundry campaign cancel {name} --reason \"...\" --now --discard-work\n  \
             stop gracefully, keep preserved work:     foundry campaign cancel {name} --reason \"...\""
        );
    }

    if offline {
        // `--now` aborts a workflow running inside foundryd. Offline there is
        // no daemon and therefore nothing to abort — silently downgrading to a
        // graceful cancel would tell the operator their agent was killed when
        // it is still running.
        if terminate_now {
            bail!(
                "--now terminates a workflow running inside foundryd; there is no daemon to \
                 terminate in --offline mode. Start the daemon and retry, or drop --now to \
                 record the cancellation directly in the store:\n  \
                 foundry campaign cancel {name} --reason \"...\" --offline"
            );
        }
        return cancel_offline_and_render(store_path, name, reason);
    }

    let mut client =
        connect_daemon_required(addr, &campaign_offline_hint(&format!("cancel {name}"))).await?;
    let origin = crate::origin::local_operator_origin(None);
    cancel_with(&mut client, name, reason, terminate_now, discard_work, origin).await
}

/// Cancel a campaign through the daemon behind `client`. With `terminate_now`,
/// wait for the aborted cycle to settle and say what became of it.
pub async fn cancel_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
    reason: &str,
    terminate_now: bool,
    discard_work: bool,
    operator_origin: String,
) -> Result<String> {
    // The aborted cycle's disposal settles its item after the RPC returns, so
    // `--now` watches for that settlement. The watch opens before the cancel
    // so the settlement cannot slip past between the two.
    let mut settlements = if terminate_now {
        let project = get_campaign(client, name).await?.project;
        Some(client.watch(WatchRequest { project }).await?.into_inner())
    } else {
        None
    };
    let response = client
        .cancel_campaign(CancelCampaignRequest {
            name: name.to_string(),
            reason: reason.to_string(),
            terminate_now,
            discard_work,
            operator_origin,
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner();
    let detail = response
        .campaign
        .ok_or_else(|| anyhow::anyhow!("daemon returned no campaign in CancelCampaignResponse"))?;
    let mut output = render::campaign::campaign_detail_proto(&detail);
    let aborted = response.aborted_work_item_id;
    if let Some(stream) = settlements.as_mut()
        && !aborted.is_empty()
    {
        output.push('\n');
        let settled =
            tokio::time::timeout(CYCLE_SETTLEMENT_WAIT, await_settlement(stream, &aborted)).await;
        match settled {
            Ok(Ok(())) => {
                let item = client
                    .get_work_item(GetWorkItemRequest {
                        id: aborted.clone(),
                    })
                    .await
                    .map_err(status_to_anyhow)?
                    .into_inner()
                    .item
                    .with_context(|| {
                        format!("daemon returned no record for work item '{aborted}'")
                    })?;
                output.push_str(&render::queue::cancelled_cycle(&item));
            }
            Ok(Err(error)) => return Err(error),
            Err(_elapsed) => output.push_str(&render::queue::cancelled_cycle_pending(&aborted)),
        }
    }
    Ok(output)
}

/// How long `campaign cancel --now` waits for the aborted cycle's disposal to
/// settle its item. Disposal commits and pushes the cycle's work, so it takes
/// as long as one push; past this the CLI names the item and stops waiting.
const CYCLE_SETTLEMENT_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// Read `stream` until a lifecycle event settles work item `id`.
async fn await_settlement(
    stream: &mut tonic::Streaming<crate::proto::WatchResponse>,
    id: &str,
) -> Result<()> {
    while let Some(event) = stream.message().await? {
        if settles_item(&event, id) {
            return Ok(());
        }
    }
    bail!("the daemon closed the event stream before work item {id} settled")
}

/// Whether `event` is the settlement of work item `id`: the
/// `work_item_settled` of a cycle kept open, or the `work_item_cancelled` of
/// one discarded.
fn settles_item(event: &crate::proto::WatchResponse, id: &str) -> bool {
    matches!(event.event_type.as_str(), "work_item_settled" | "work_item_cancelled")
        && serde_json::from_str::<serde_json::Value>(&event.payload_json)
            .is_ok_and(|payload| payload["item_id"] == id)
}

/// Direct-store cancellation for when the daemon is unreachable.
///
/// Graceful only, and emits no event — the same shape as offline `complete`.
fn cancel_offline_and_render(store_path: &Path, name: &str, reason: &str) -> Result<String> {
    let reason = reason.trim();
    if reason.is_empty() {
        bail!("reason must be non-empty");
    }
    let mut guard = CampaignStore::lock_exclusive(store_path)?;
    let campaign = guard
        .store
        .find_mut(name)
        .ok_or_else(|| anyhow::anyhow!("campaign '{name}' not found"))?;
    let transition = campaign.cancel(reason, UtcDateTime::now())?;
    let rendered = render::campaign::campaign_detail(campaign);
    if transition == Transition::Applied {
        guard.save()?;
    }
    Ok(rendered)
}

pub async fn resume_and_render(
    store_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    add_cycles: u64,
) -> Result<String> {
    if offline {
        resume_offline(store_path, name, add_cycles)?;
        return Ok(format!("Campaign '{name}' is now active.\n"));
    }

    let mut client =
        connect_daemon_required(addr, &campaign_offline_hint(&format!("resume {name}"))).await?;
    resume_with(&mut client, name, add_cycles).await
}

/// Resume a campaign through the daemon behind `client`.
pub async fn resume_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
    add_cycles: u64,
) -> Result<String> {
    let detail = client
        .resume_campaign(ResumeCampaignRequest {
            name: name.to_string(),
            add_cycles,
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner()
        .campaign
        .ok_or_else(|| anyhow::anyhow!("daemon returned no campaign in ResumeCampaignResponse"))?;
    Ok(render::campaign::campaign_detail_proto(&detail))
}

pub async fn resume(
    store_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    add_cycles: u64,
) -> Result<()> {
    let output = resume_and_render(store_path, addr, offline, name, add_cycles).await?;
    print!("{output}");
    Ok(())
}

pub async fn advance(
    addr: &str,
    store_path: &Path,
    offline: bool,
    name: &str,
    origin: Option<&str>,
) -> Result<()> {
    if offline {
        return Err(advance_offline_refusal(store_path, name)?);
    }

    let mut client =
        connect_daemon_required(addr, &campaign_offline_hint(&format!("advance {name}"))).await?;
    let origin = crate::origin::local_operator_origin(origin);
    advance_with(&mut client, name, origin, &mut |text| print!("{text}")).await
}

/// Why `campaign advance --offline` cannot advance `name`, and what the owner
/// can do about it.
fn advance_offline_refusal(store_path: &Path, name: &str) -> Result<anyhow::Error> {
    let store = CampaignStore::load(store_path)?;
    let campaign =
        store.find(name).ok_or_else(|| anyhow::anyhow!("campaign '{name}' not found"))?;
    // The SDK owns *which statuses may advance*; the CLI owns *what to
    // tell the operator next*. An `Ok` here means the daemon would accept
    // the advance, so offline still can't do it — there is no formation
    // loop without a running daemon.
    if campaign.check_advanceable().is_ok() {
        return Ok(anyhow::anyhow!(
            "`foundry campaign advance` requires a running daemon; rerun without `--offline` once foundryd is available"
        ));
    }
    Ok(match campaign.status {
        // The owner options carry the transition rules, including the
        // `--add-cycles` a spent budget needs, so the hint cannot drift.
        CampaignStatus::Paused | CampaignStatus::Escalated => anyhow::anyhow!(
            "campaign '{name}' is {}; an owner must act before it can advance:\n{}",
            campaign.status,
            campaign
                .owner_options()
                .iter()
                .map(|option| format!("  {}  ({})", option.command, option.effect))
                .collect::<Vec<_>>()
                .join("\n")
        ),
        CampaignStatus::Completed => anyhow::anyhow!("campaign '{name}' is already completed"),
        CampaignStatus::Cancelled => anyhow::anyhow!(
            "campaign '{name}' was cancelled; cancellation is terminal, so there is nothing to advance"
        ),
        CampaignStatus::Active | CampaignStatus::Staged => {
            unreachable!("check_advanceable() already returned Ok for these statuses above")
        }
    })
}

/// Advance a campaign through the daemon behind `client`, giving `out` each
/// event of the advance as it arrives and then its trace.
pub async fn advance_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
    operator_origin: String,
    out: &mut dyn FnMut(&str),
) -> Result<()> {
    let project = get_campaign(client, name).await?.project;
    let mut stream = client.watch(WatchRequest { project }).await?.into_inner();

    let response = client
        .advance_campaign(AdvanceCampaignRequest {
            name: name.to_string(),
            operator_origin,
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner();
    if let Some(in_flight) = &response.in_flight {
        // A no-op: the work in flight belongs to someone else's advance, so
        // there is no completion of ours to wait for.
        out(&render::campaign::advance_in_flight(name, in_flight));
        return Ok(());
    }
    out(&format!("Event: {}\n\n", response.event_id));

    // The stream carries every workflow on the project, including other
    // campaigns' formations; follow only this advance's trace.
    let mut own_trace: Option<String> = None;
    while let Some(event) = stream.message().await? {
        if event.event_id == response.event_id {
            own_trace = Some(event.trace_id.clone());
        }
        let Some(step) = advance_watch_step(own_trace.as_deref(), &event) else {
            continue;
        };
        if step == AdvanceWatchStep::Stopped {
            bail!("campaign advance stopped: {}", event.payload_json);
        }
        out(&render::workflow::watch_event_line(&event));
        if step == AdvanceWatchStep::Done {
            break;
        }
    }

    show_trace(client, &response.event_id, out).await
}

/// What one watched event means for `campaign advance`.
#[derive(Debug, PartialEq, Eq)]
enum AdvanceWatchStep {
    /// Print it and keep watching.
    Progress,
    /// Print it and stop: the advance finished.
    Done,
    /// The advance was refused or cancelled before it formed.
    Stopped,
}

/// Classify `event` for the advance whose root trace is `own_trace`, or
/// `None` when it belongs to another workflow on the project.
///
/// The advance is done at its `campaign_advance_completed` (a decision, or a
/// `stood_down` completion when the campaign was paused, cancelled or settled
/// before its outcome could apply), or when its own work item settles without
/// one: an advance whose campaign changed during every formation fails and
/// emits no campaign event.
fn advance_watch_step(
    own_trace: Option<&str>,
    event: &crate::proto::WatchResponse,
) -> Option<AdvanceWatchStep> {
    let trace = own_trace?;
    if !trace.is_empty() && event.trace_id != trace {
        return None;
    }
    Some(match event.event_type.as_str() {
        "campaign_advance_completed" | "work_item_settled" => AdvanceWatchStep::Done,
        "work_item_cancelled" | "workflow_refused" => AdvanceWatchStep::Stopped,
        _ => AdvanceWatchStep::Progress,
    })
}

fn validate_campaign_definition(campaign: &Campaign, registry_path: &Path) -> Result<()> {
    campaign.validate()?;
    let registry = Registry::load(registry_path)
        .with_context(|| format!("load registry {}", registry_path.display()))?;
    let project = registry.find_project(&campaign.project).ok_or_else(|| {
        anyhow::anyhow!(
            "campaign '{}' references unknown registered project '{}'",
            campaign.name,
            campaign.project
        )
    })?;
    validate_context_paths(campaign, Path::new(&project.path))
}

fn validate_context_paths(campaign: &Campaign, repo_path: &Path) -> Result<()> {
    let repo = repo_path.resolved().with_context(|| {
        format!(
            "campaign '{}' project '{}' checkout is unreadable: {}",
            campaign.name,
            campaign.project,
            repo_path.display()
        )
    })?;
    for context_path in &campaign.context_paths {
        validate_context_path(campaign, &repo, context_path)?;
    }
    check_inline_context_budget(campaign, &repo).map_err(|message| anyhow::anyhow!(message))
}

fn validate_context_path(campaign: &Campaign, repo: &Path, context_path: &str) -> Result<()> {
    let relative = Path::new(context_path);
    if relative.is_absolute() {
        bail!(
            "campaign '{}' context path must be repository-relative: {}",
            campaign.name,
            context_path
        );
    }
    if relative.components().any(|component| matches!(component, Component::ParentDir)) {
        bail!(
            "campaign '{}' context path must not traverse parent directories: {}",
            campaign.name,
            context_path
        );
    }

    let candidate = repo.join(relative);
    if !candidate.present() {
        bail!("campaign '{}' context path missing: {}", campaign.name, context_path);
    }

    let canonical = candidate.resolved().with_context(|| {
        format!("campaign '{}' context path is unreadable: {}", campaign.name, context_path)
    })?;
    ensure_inside_checkout(campaign, repo, context_path, &canonical)?;
    if !canonical.is_present_file() {
        bail!("campaign '{}' context path must be a file: {}", campaign.name, context_path);
    }
    Ok(())
}

/// Refuse a context path whose links lead out of the checkout: `canonical` is
/// where `context_path` really is, and `repo` where the checkout really is.
fn ensure_inside_checkout(
    campaign: &Campaign,
    repo: &Path,
    context_path: &str,
    canonical: &Path,
) -> Result<()> {
    anyhow::ensure!(
        canonical.starts_with(repo),
        "campaign '{}' context path escapes project checkout: {}",
        campaign.name,
        context_path
    );
    Ok(())
}

fn pause_offline(store_path: &Path, name: &str) -> Result<()> {
    let mut guard = CampaignStore::lock_exclusive(store_path)?;
    let campaign = guard
        .store
        .find_mut(name)
        .ok_or_else(|| anyhow::anyhow!("campaign '{name}' not found"))?;
    campaign.pause();
    guard.save()?;
    Ok(())
}

fn decide_offline_and_render(
    store_path: &Path,
    name: &str,
    decision: &str,
    add_cycles: u64,
) -> Result<String> {
    let decision = decision.trim();
    if decision.is_empty() {
        bail!("decision must be non-empty");
    }
    let mut guard = CampaignStore::lock_exclusive(store_path)?;
    let campaign = guard
        .store
        .find_mut(name)
        .ok_or_else(|| anyhow::anyhow!("campaign '{name}' not found"))?;
    campaign.record_owner_decision(decision.to_string(), UtcDateTime::now(), add_cycles)?;
    let rendered = render::campaign::campaign_detail(campaign);
    guard.save()?;
    Ok(rendered)
}

fn edit_offline_and_render(
    store_path: &Path,
    name: &str,
    evidence: Vec<DoneEvidence>,
    reason: &str,
) -> Result<String> {
    let mut guard = CampaignStore::lock_exclusive(store_path)?;
    let campaign = guard
        .store
        .find_mut(name)
        .ok_or_else(|| anyhow::anyhow!("campaign '{name}' not found"))?;
    let note = render::campaign::gate_probes_offline_note(&evidence);
    campaign.amend_done_evidence(evidence, reason, UtcDateTime::now())?;
    let rendered = render::campaign::campaign_detail_proto(&detail_to_proto(campaign));
    guard.save()?;
    Ok(format!("{rendered}{note}"))
}

fn complete_offline_and_render(
    store_path: &Path,
    work_items_path: &Path,
    name: &str,
    reason: &str,
) -> Result<String> {
    let reason = reason.trim();
    if reason.is_empty() {
        bail!("reason must be non-empty");
    }
    let mut guard = CampaignStore::lock_exclusive(store_path)?;
    let campaign = guard
        .store
        .find_mut(name)
        .ok_or_else(|| anyhow::anyhow!("campaign '{name}' not found"))?;
    // The same refusal the daemon makes: a campaign does not complete while
    // its project's trunk CI is red. A missing ledger records none.
    let open_trunk_ci: Vec<String> = foundry_sdk::work_item::WorkItemStore::load(work_items_path)
        .with_context(|| format!("load work-item ledger {}", work_items_path.display()))?
        .open_trunk_ci_follow_ups(&campaign.project)
        .into_iter()
        .map(|item| item.id.clone())
        .collect();
    let transition = campaign.complete(reason, UtcDateTime::now(), &open_trunk_ci)?;
    let rendered = render::campaign::campaign_detail(campaign);
    if transition == Transition::Applied {
        guard.save()?;
    }
    Ok(rendered)
}

fn resume_offline(store_path: &Path, name: &str, add_cycles: u64) -> Result<()> {
    let mut guard = CampaignStore::lock_exclusive(store_path)?;
    let campaign = guard
        .store
        .find_mut(name)
        .ok_or_else(|| anyhow::anyhow!("campaign '{name}' not found"))?;
    campaign.resume(add_cycles)?;
    guard.save()?;
    Ok(())
}

fn campaign_offline_hint(command_suffix: &str) -> String {
    format!("foundry campaign {command_suffix} --offline")
}

/// Read campaign accounting from the daemon, or explicit offline logs.
pub async fn report(store: &Path, addr: &str, offline: bool, name: &str, json: bool) -> Result<()> {
    let text = if offline {
        report_offline(store, &foundry_sdk::paths::events_dir(), name, json)?
    } else {
        let hint = campaign_offline_hint(&format!("report {name}"));
        let mut client = connect_daemon_required(addr, &hint).await?;
        report_with(&mut client, name, json).await?
    };
    print!("{text}");
    Ok(())
}

/// Campaign accounting as the daemon behind `client` reports it.
pub async fn report_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
    json: bool,
) -> Result<String> {
    let response = client
        .get_campaign_report(GetCampaignRequest { name: name.into() })
        .await
        .map_err(status_to_anyhow)?
        .into_inner();
    report_text(&serde_json::from_str(&response.report_json)?, json)
}

/// Campaign accounting from the store and the event log under `events_dir`.
pub fn report_offline(store: &Path, events_dir: &Path, name: &str, json: bool) -> Result<String> {
    let store = CampaignStore::load(store)?;
    let campaign = store.find(name).context("campaign not found")?;
    report_text(&foundry_sdk::campaign::report::read_report(campaign, events_dir)?, json)
}

fn report_text(
    report: &foundry_sdk::campaign::report::CampaignReport,
    json: bool,
) -> Result<String> {
    Ok(if json {
        format!("{}\n", serde_json::to_string_pretty(report)?)
    } else {
        render::campaign::report(report)
    })
}

#[cfg(test)]
mod tests {
    use foundry_sdk::campaign::MAX_INLINE_CONTEXT_BYTES;

    use super::*;
    use foundry_sdk::registry::{ActionFlags, ProjectEntry, Registry, Stack};

    /// A daemon that predates the prompt limit ignores the new field and
    /// parses `done_evidence_json`, so what that field holds must not parse.
    #[test]
    fn an_older_daemon_refuses_a_prompt_limit_request() {
        let request = prompt_limit_request("atlas", 65_536, "why").unwrap();
        assert_eq!(request.formation_prompt_bytes, Some(65_536));
        assert!(serde_json::from_str::<Vec<DoneEvidence>>(&request.done_evidence_json).is_err());
    }

    fn write_registry(dir: &std::path::Path, project: &str, repo: &Path) -> std::path::PathBuf {
        let registry_path = dir.join("registry.json");
        Registry {
            version: 2,
            projects: vec![ProjectEntry {
                name: project.to_string(),
                path: repo.display().to_string(),
                stack: Stack::Rust,
                agent: "codex".to_string(),
                repo: "owner/repo".to_string(),
                branch: "main".to_string(),
                skip: None,
                actions: ActionFlags::default(),
                install: None,
                installs_skill: None,
                notes: None,
                timeout_secs: None,
                audit_exceptions: vec![],
                update_policy: None,
            }],
        }
        .save(&registry_path)
        .unwrap();
        registry_path
    }

    fn write_campaign_file(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("campaign.json");
        foundry_sdk::files::write(&path, body).unwrap();
        path
    }

    #[tokio::test]
    async fn offline_pause_sets_status_paused_in_store() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "authorized_by":"tester"
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();

        let output = pause_and_render(&store, "http://127.0.0.1:0", true, "c").await.unwrap();

        assert_eq!(
            CampaignStore::load(&store).unwrap().find("c").unwrap().status,
            CampaignStatus::Paused,
        );
        assert!(output.contains("paused"));
    }

    #[tokio::test]
    async fn add_list_show_pause_round_trip() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "authorized_by":"tester"
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();
        list(&store, "http://127.0.0.1:0", true).await.unwrap();
        // No ledger file yet: the offline show renders the campaign with no
        // recorded cycles rather than failing on the absent ledger.
        let ledger = dir.path().join("work-items.json");
        let events = dir.path().join("events");
        let paths = ShowPaths {
            campaigns: &store,
            work_items: &ledger,
            events_dir: &events,
        };
        show(paths, "http://127.0.0.1:0", true, "c", false).await.unwrap();
        show(paths, "http://127.0.0.1:0", true, "c", true).await.unwrap();
        pause(&store, "http://127.0.0.1:0", true, "c").await.unwrap();
        assert_eq!(
            CampaignStore::load(&store).unwrap().find("c").unwrap().status,
            CampaignStatus::Paused
        );
    }

    #[tokio::test]
    async fn offline_complete_records_reason_and_clears_pending_result() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "authorized_by":"tester", "status":"paused",
                "pending_run_result":{
                    "project":"p", "success":true, "landed":true,
                    "summary":"done", "preservation_ref":null,
                    "verdict":"complete", "campaign":"c"
                }
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();

        let output = complete_and_render(
            &store,
            &dir.path().join("work-items.json"),
            "http://127.0.0.1:0",
            true,
            "c",
            "Production evidence confirms the mission shipped.",
        )
        .await
        .unwrap();

        let saved = CampaignStore::load(&store).unwrap();
        let campaign = saved.find("c").unwrap();
        assert_eq!(campaign.status, CampaignStatus::Completed);
        assert!(campaign.pending_run_result.is_none());
        assert_eq!(campaign.owner_decisions.len(), 1);
        assert_eq!(
            campaign.owner_decisions[0].decision,
            "Completed externally: Production evidence confirms the mission shipped."
        );
        assert!(output.contains("completed"));
    }

    /// The offline path refuses as the daemon does while the project's trunk
    /// CI is red, and completes once the follow-up is no longer open.
    #[tokio::test]
    async fn offline_complete_is_refused_while_a_trunk_ci_follow_up_is_open() {
        use foundry_sdk::work_item::{
            FollowUp, FollowUpObligation, WorkItem, WorkItemKind, WorkItemSpec, WorkItemStore,
            WorkLane,
        };
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let ledger = dir.path().join("work-items.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "authorized_by":"tester", "status":"active"
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();
        let parent = WorkItem::dispatched(
            WorkItemSpec {
                project: "p".to_string(),
                objective: "o".to_string(),
                kind: WorkItemKind::Task,
                lane: WorkLane::Interactive,
                origin: "test".to_string(),
                trace_id: None,
            },
            UtcDateTime::now(),
        );
        let red = FollowUp {
            of: parent.id.clone(),
            commit: Some("abcdef0".to_string()),
            obligation: FollowUpObligation::TrunkCi {
                failing_jobs: vec!["lint".to_string()],
                log_tail: None,
                run_url: None,
            },
        }
        .into_item(&parent, UtcDateTime::now());
        let red_id = red.id.clone();
        let mut items = WorkItemStore::default();
        items.upsert(parent);
        items.upsert(red);
        items.save(&ledger).unwrap();

        let err = complete_and_render(&store, &ledger, "http://127.0.0.1:0", true, "c", "shipped")
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("trunk CI is red"), "{err}");
        assert!(err.contains(&red_id), "{err}");
        let saved = CampaignStore::load(&store).unwrap();
        assert_eq!(saved.find("c").unwrap().status, CampaignStatus::Active);

        let mut items = WorkItemStore::load(&ledger).unwrap();
        items
            .find_mut(&red_id)
            .unwrap()
            .settle_landed("trunk CI green at x", UtcDateTime::now());
        items.save(&ledger).unwrap();
        complete_and_render(&store, &ledger, "http://127.0.0.1:0", true, "c", "shipped")
            .await
            .unwrap();
        let saved = CampaignStore::load(&store).unwrap();
        assert_eq!(saved.find("c").unwrap().status, CampaignStatus::Completed);
    }

    /// `complete_offline_and_render` historically guarded only `Completed`, so
    /// `--offline` could silently flip a `Cancelled` campaign to `Completed`,
    /// writing a false evidence claim into the store. The daemon-side
    /// `complete` has always rejected a cancelled campaign outright.
    #[tokio::test]
    async fn offline_complete_refuses_a_cancelled_campaign() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "authorized_by":"tester",
                "status":"active"
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();
        cancel_and_render(&store, "http://127.0.0.1:0", true, "c", "abandoned", false, false)
            .await
            .unwrap();

        let err = complete_and_render(
            &store,
            &dir.path().join("work-items.json"),
            "http://127.0.0.1:0",
            true,
            "c",
            "shipped anyway",
        )
        .await
        .unwrap_err();

        assert!(
            err.to_string().contains("cancelled"),
            "the refusal must say the campaign was cancelled, got: {err}"
        );
        assert_eq!(
            CampaignStore::load(&store).unwrap().find("c").unwrap().status,
            CampaignStatus::Cancelled,
            "a refused complete must not change the status"
        );
    }

    #[tokio::test]
    async fn offline_complete_requires_owner_authorization_and_reason() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "status":"paused"
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();

        let unauthorized = complete_and_render(
            &store,
            &dir.path().join("work-items.json"),
            "http://127.0.0.1:0",
            true,
            "c",
            "shipped",
        )
        .await
        .unwrap_err();
        assert!(unauthorized.to_string().contains("authorized"));

        let empty = complete_and_render(
            &store,
            &dir.path().join("work-items.json"),
            "http://127.0.0.1:0",
            true,
            "c",
            "   ",
        )
        .await
        .unwrap_err();
        assert!(empty.to_string().contains("non-empty"));
    }

    #[tokio::test]
    async fn exhausted_campaign_requires_and_applies_explicit_added_cycles() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store_path = dir.path().join("campaigns.json");
        let mut store = CampaignStore::default();
        store
            .add(Campaign {
                recovery: None,
                initiative: None,
                providers: foundry_sdk::gateway::StageProviders::default(),
                name: "c".to_string(),
                project: "p".to_string(),
                mission: "ship".to_string(),
                intent_refs: vec![],
                context_paths: vec![],
                done_evidence: vec![foundry_sdk::campaign::DoneEvidence::Review {
                    statement: "shipped".to_string(),
                }],
                budget: foundry_sdk::campaign::CampaignBudget {
                    max_cycles: 2,
                    ..Default::default()
                },
                escalation: vec![],
                status: CampaignStatus::Escalated,
                cycles_completed: 2,
                cycles_landed: 0,
                authorized_by: Some("tester".to_string()),
                agent_provider: None,
                last_run_event_id: None,
                owner_decisions: vec![],
                pending_run_result: None,
                objective_history: vec![],
                open_escalation: None,
                writable_repositories: vec![],
            })
            .unwrap();
        store.save(&store_path).unwrap();

        let error = resume_and_render(&store_path, "http://127.0.0.1:0", true, "c", 0)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("add_cycles > 0"));

        resume_and_render(&store_path, "http://127.0.0.1:0", true, "c", 1)
            .await
            .unwrap();
        let resumed = CampaignStore::load(&store_path).unwrap();
        let campaign = resumed.find("c").unwrap();
        assert_eq!(campaign.status, CampaignStatus::Active);
        assert_eq!(campaign.budget.max_cycles, 3);
    }

    #[tokio::test]
    async fn offline_resume_mutates_store_and_rejects_exhausted_with_zero_add_cycles() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "authorized_by":"tester",
                "budget":{"max_cycles":2},
                "cycles_completed":2,
                "status":"paused"
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();

        let err = resume_and_render(&store, "http://127.0.0.1:0", true, "c", 0).await.unwrap_err();
        assert!(err.to_string().contains("add_cycles > 0"));
        assert_eq!(
            CampaignStore::load(&store).unwrap().find("c").unwrap().status,
            CampaignStatus::Paused,
        );

        let output = resume_and_render(&store, "http://127.0.0.1:0", true, "c", 1).await.unwrap();
        assert!(output.contains("active"));
        let after = CampaignStore::load(&store).unwrap();
        let campaign = after.find("c").unwrap();
        assert_eq!(campaign.status, CampaignStatus::Active);
        assert_eq!(campaign.budget.max_cycles, 3);
    }

    /// `--offline` decide takes the same rule as the daemon: on a spent budget
    /// it needs `--add-cycles`, records nothing when refused, and applies the
    /// decision and the cycles together when accepted.
    #[tokio::test]
    async fn offline_decide_on_a_spent_budget_requires_and_applies_add_cycles() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "authorized_by":"tester",
                "budget":{"max_cycles":2},
                "cycles_completed":2,
                "status":"escalated"
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();
        let before = foundry_sdk::files::read(&store).unwrap();

        let refused = decide_and_render(&store, "http://127.0.0.1:0", true, "c", "keep going", 0)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("add_cycles > 0"), "{refused}");
        assert_eq!(foundry_sdk::files::read(&store).unwrap(), before, "a refusal records nothing");

        let rendered = decide_and_render(&store, "http://127.0.0.1:0", true, "c", "keep going", 1)
            .await
            .unwrap();
        assert!(rendered.contains("keep going"), "{rendered}");
        let after = CampaignStore::load(&store).unwrap();
        let campaign = after.find("c").unwrap();
        assert_eq!(campaign.status, CampaignStatus::Active);
        assert_eq!(campaign.budget.max_cycles, 3);
        assert_eq!(campaign.owner_decisions.len(), 1);
    }

    /// `resume_offline` historically checked `authorized_by` and the cycle
    /// budget but never the status, so `--offline` could resume a campaign from
    /// any state — including reviving a cancelled one, which is terminal. Now
    /// that both paths delegate to `Campaign::resume`, the offline wording is
    /// the same canonical message the daemon has always returned.
    #[tokio::test]
    async fn offline_resume_refuses_a_cancelled_campaign() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "authorized_by":"tester",
                "budget":{"max_cycles":9},
                "cycles_completed":1,
                "status":"active"
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();

        cancel_and_render(&store, "http://127.0.0.1:0", true, "c", "abandoned", false, false)
            .await
            .unwrap();

        let err = resume_and_render(&store, "http://127.0.0.1:0", true, "c", 0).await.unwrap_err();
        assert!(
            err.to_string().contains("Paused or Escalated"),
            "the refusal must say which states resume applies to, got: {err}"
        );
        assert_eq!(
            CampaignStore::load(&store).unwrap().find("c").unwrap().status,
            CampaignStatus::Cancelled,
            "a refused resume must not change the status"
        );
    }

    /// Cancellation is terminal, so the offline advance path must refuse it
    /// rather than fall through to the daemon-required message.
    #[tokio::test]
    async fn offline_advance_refuses_a_cancelled_campaign() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "authorized_by":"tester",
                "status":"active"
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();
        cancel_and_render(&store, "http://127.0.0.1:0", true, "c", "abandoned", false, false)
            .await
            .unwrap();

        let err = advance("http://127.0.0.1:0", &store, true, "c", None).await.unwrap_err();
        assert!(err.to_string().contains("cancelled"), "got: {err}");
    }

    /// An escalated campaign that has spent its budget cannot continue on a
    /// plain `resume` or `decide`: both need `--add-cycles`. The offline
    /// refusal used to suggest plain `resume` "when the escalation was
    /// budget-only", the same trap the owner options now avoid, so it prints
    /// the campaign's own owner options instead.
    #[tokio::test]
    async fn offline_advance_on_a_spent_escalation_names_the_add_cycles_controls() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "authorized_by":"tester",
                "budget":{"max_cycles":2},
                "cycles_completed":2,
                "status":"escalated"
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();

        let err = advance("http://127.0.0.1:0", &store, true, "c", None).await.unwrap_err();
        let message = err.to_string();
        assert!(message.contains("is escalated"), "{message}");
        assert!(
            message.contains("foundry campaign decide c --decision \"<text>\" --add-cycles <n>"),
            "{message}"
        );
        assert!(message.contains("foundry campaign resume c --add-cycles <n>"), "{message}");
        assert!(
            !message.contains("`foundry campaign resume c`"),
            "plain resume is refused on a spent budget and must not be suggested: {message}"
        );
    }

    /// The paused hint had the same trap: plain `resume` on a spent budget is
    /// refused, so the refusal names `resume --add-cycles` instead.
    #[tokio::test]
    async fn offline_advance_on_a_spent_paused_campaign_names_resume_with_add_cycles() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "authorized_by":"tester",
                "budget":{"max_cycles":2},
                "cycles_completed":2,
                "status":"paused"
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();

        let err = advance("http://127.0.0.1:0", &store, true, "c", None).await.unwrap_err();
        let message = err.to_string();
        assert!(message.contains("is paused"), "{message}");
        assert!(message.contains("foundry campaign resume c --add-cycles <n>"), "{message}");
        assert!(!message.contains("`foundry campaign resume c`"), "{message}");
    }

    /// `Staged` is one of the two statuses `check_advanceable()` accepts, so
    /// the offline path must fall through to the daemon-required message
    /// rather than one of the remediation hints meant for a stopped campaign.
    #[tokio::test]
    async fn offline_advance_on_a_staged_campaign_requires_a_daemon() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"p", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}],
                "authorized_by":"tester",
                "status":"staged"
            }"#,
        );
        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();

        let err = advance("http://127.0.0.1:0", &store, true, "c", None).await.unwrap_err();
        assert!(err.to_string().contains("requires a running daemon"), "got: {err}");
    }

    #[tokio::test]
    async fn add_rejects_unknown_registered_project_distinctly() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let registry_path = write_registry(dir.path(), "known-project", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c", "project":"missing-project", "mission":"ship",
                "done_evidence":[{"kind":"review","statement":"shipped"}]
            }"#,
        );

        let err = add(&store, &registry_path, "http://127.0.0.1:0", true, &file)
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "campaign 'c' references unknown registered project 'missing-project'"
        );
        assert!(!store.present());
    }

    const STORE_WITH_ONE_CAMPAIGN: &str = concat!(
        "{\n",
        "  \"version\": 1,\n",
        "  \"campaigns\": [\n",
        "    {\n",
        "      \"name\": \"existing\",\n",
        "      \"project\": \"p\",\n",
        "      \"mission\": \"keep\",\n",
        "      \"done_evidence\": [\n",
        "        {\n",
        "          \"kind\": \"review\",\n",
        "          \"statement\": \"kept\"\n",
        "        }\n",
        "      ]\n",
        "    }\n",
        "  ]\n",
        "}\n"
    );

    /// Add a campaign with `context_path` over a store in `dir` that already
    /// holds one; the refusal must leave that store's bytes alone.
    async fn refused_context_path(dir: &Path, context_path: &str) -> String {
        let store = dir.join("campaigns.json");
        foundry_sdk::files::write(&store, STORE_WITH_ONE_CAMPAIGN).unwrap();
        let registry_path = write_registry(dir, "p", &dir.join("repo"));
        let definition = serde_json::json!({
            "name": "c", "project": "p", "mission": "ship",
            "context_paths": [context_path],
            "done_evidence": [{"kind": "review", "statement": "shipped"}],
        });
        let file = write_campaign_file(dir, &definition.to_string());

        let err = add(&store, &registry_path, "http://127.0.0.1:0", true, &file)
            .await
            .unwrap_err();

        assert_eq!(
            foundry_sdk::files::read(&store).unwrap(),
            STORE_WITH_ONE_CAMPAIGN.as_bytes(),
            "{context_path}"
        );
        err.to_string()
    }

    #[tokio::test]
    async fn add_rejects_invalid_context_paths_without_mutating_existing_store() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::create_dir(dir.path().join("repo")).unwrap();
        for (context_path, expected_error) in [
            ("missing.md", "campaign 'c' context path missing: missing.md"),
            (
                "/tmp/absolute.md",
                "campaign 'c' context path must be repository-relative: /tmp/absolute.md",
            ),
            (
                "../parent.md",
                "campaign 'c' context path must not traverse parent directories: ../parent.md",
            ),
        ] {
            assert_eq!(refused_context_path(dir.path(), context_path).await, expected_error);
        }
    }

    #[test]
    fn a_context_path_that_is_really_outside_the_checkout_is_refused() {
        let campaign = escalated_campaign_for_offline_decide();
        let decide = |canonical: &str| {
            ensure_inside_checkout(
                &campaign,
                Path::new("/work/repo"),
                "linked.md",
                Path::new(canonical),
            )
            .map_err(|error| error.to_string())
        };
        assert_eq!(decide("/work/repo/docs/linked.md"), Ok(()));
        for outside in ["/work/outside.md", "/work/repo-other/linked.md"] {
            assert_eq!(
                decide(outside),
                Err("campaign 'c' context path escapes project checkout: linked.md".to_string()),
                "{outside}"
            );
        }
    }

    /// Only a real file system can show that a link is resolved before the
    /// decision above is made.
    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "integration: a real file system with symbolic links"]
    async fn add_rejects_a_context_path_linked_out_of_the_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let outside = dir.path().join("outside.md");
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("linked-outside.md")).unwrap();

        assert_eq!(
            refused_context_path(dir.path(), "linked-outside.md").await,
            "campaign 'c' context path escapes project checkout: linked-outside.md"
        );
    }

    #[tokio::test]
    async fn large_documents_are_admitted_but_oversized_missions_are_rejected() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let huge = "x".repeat(usize::try_from(MAX_INLINE_CONTEXT_BYTES + 1).unwrap());
        foundry_sdk::files::write(repo.join("HUGE.md"), &huge).unwrap();
        let registry = write_registry(dir.path(), "p", &repo);
        let mut definition = serde_json::json!({"name":"c", "project":"p", "mission":"ship",
            "context_paths":["HUGE.md"], "done_evidence":[{"kind":"review","statement":"shipped"}]});
        let file = write_campaign_file(dir.path(), &definition.to_string());
        add(&store, &registry, "http://127.0.0.1:0", true, &file).await.unwrap();
        let before = foundry_sdk::files::read(&store).unwrap();
        definition["name"] = serde_json::json!("too-large");
        definition["mission"] = serde_json::json!(huge);
        let file = write_campaign_file(dir.path(), &definition.to_string());
        let error = add(&store, &registry, "http://127.0.0.1:0", true, &file).await.unwrap_err();
        assert!(error.to_string().contains("formation budget"));
        assert_eq!(foundry_sdk::files::read(&store).unwrap(), before);
    }

    /// Source paths are listed for the agent to read on demand, so they cost
    /// nothing in the prompt and must not count against the inline budget.
    #[tokio::test]
    async fn source_context_does_not_consume_the_inline_budget() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        let huge = "x".repeat(usize::try_from(MAX_INLINE_CONTEXT_BYTES * 2).unwrap());
        foundry_sdk::files::write(repo.join("big_one.rs"), &huge).unwrap();
        foundry_sdk::files::write(repo.join("big_two.rs"), &huge).unwrap();
        foundry_sdk::files::write(repo.join("CHARTER.md"), "charter").unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c",
                "project":"p",
                "mission":"ship",
                "context_paths":["CHARTER.md","big_one.rs","big_two.rs"],
                "done_evidence":[{"kind":"review","statement":"shipped"}]
            }"#,
        );

        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();

        let saved = CampaignStore::load(&store).unwrap();
        assert_eq!(saved.find("c").unwrap().context_paths.len(), 3);
    }

    #[tokio::test]
    async fn add_persists_when_all_context_paths_are_existing_repository_relative_files() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let repo = dir.path().join("repo");
        let docs = repo.join("docs");
        foundry_sdk::files::create_dir(&repo).unwrap();
        foundry_sdk::files::create_dir(&docs).unwrap();
        foundry_sdk::files::write(repo.join("CHARTER.md"), "charter").unwrap();
        foundry_sdk::files::write(docs.join("context.md"), "context").unwrap();
        let registry_path = write_registry(dir.path(), "p", &repo);
        let file = write_campaign_file(
            dir.path(),
            r#"{
                "name":"c",
                "project":"p",
                "mission":"ship",
                "context_paths":["CHARTER.md","docs/context.md"],
                "done_evidence":[{"kind":"review","statement":"shipped"}]
            }"#,
        );

        add(&store, &registry_path, "http://127.0.0.1:0", true, &file).await.unwrap();

        let stored = CampaignStore::load(&store).unwrap();
        let campaign = stored.find("c").unwrap();
        assert_eq!(campaign.context_paths, vec!["CHARTER.md", "docs/context.md"]);
    }

    /// An authorized escalated campaign with budget left, as `--offline`
    /// decide tests seed it.
    fn escalated_campaign_for_offline_decide() -> Campaign {
        Campaign {
            recovery: None,
            initiative: None,
            providers: foundry_sdk::gateway::StageProviders::default(),
            name: "c".to_string(),
            project: "p".to_string(),
            mission: "ship".to_string(),
            intent_refs: vec![],
            context_paths: vec![],
            done_evidence: vec![foundry_sdk::campaign::DoneEvidence::Review {
                statement: "shipped".to_string(),
            }],
            budget: foundry_sdk::campaign::CampaignBudget {
                max_cycles: 2,
                ..Default::default()
            },
            escalation: vec![],
            status: CampaignStatus::Escalated,
            cycles_completed: 1,
            cycles_landed: 1,
            authorized_by: Some("tester".to_string()),
            agent_provider: None,
            last_run_event_id: Some("run-2".to_string()),
            owner_decisions: vec![],
            pending_run_result: None,
            objective_history: vec![],
            open_escalation: None,
            writable_repositories: vec![],
        }
    }

    #[tokio::test]
    async fn offline_decide_appends_owner_decision_and_reactivates_campaign() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store_path = dir.path().join("campaigns.json");
        let mut store = CampaignStore::default();
        store.add(escalated_campaign_for_offline_decide()).unwrap();
        store.save(&store_path).unwrap();

        let rendered = decide_and_render(
            &store_path,
            "http://127.0.0.1:0",
            true,
            "c",
            "Use the typed daemon mutation path.",
            0,
        )
        .await
        .unwrap();

        let stored = CampaignStore::load(&store_path).unwrap();
        let campaign = stored.find("c").unwrap();
        assert_eq!(campaign.status, CampaignStatus::Active);
        assert_eq!(campaign.owner_decisions.len(), 1);
        assert_eq!(campaign.owner_decisions[0].decision, "Use the typed daemon mutation path.");
        assert_eq!(campaign.owner_decisions[0].authorized_by, "tester");
        assert!(rendered.contains("Owner decisions:"));
        assert!(rendered.contains("Use the typed daemon mutation path."));
    }

    /// `--offline` shares the transition with the daemon: a paused campaign
    /// records the decision and stays paused, a retry is refused, and a
    /// decision with cycles is refused with the `resume` command to run.
    #[tokio::test]
    async fn offline_decide_on_a_paused_campaign_records_and_stays_paused() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store_path = dir.path().join("campaigns.json");
        let mut campaign = escalated_campaign_for_offline_decide();
        campaign.status = CampaignStatus::Paused;
        let mut store = CampaignStore::default();
        store.add(campaign).unwrap();
        store.save(&store_path).unwrap();
        let offline = |decision: &'static str, add_cycles| {
            let store_path = store_path.clone();
            async move {
                decide_and_render(
                    &store_path,
                    "http://127.0.0.1:0",
                    true,
                    "c",
                    decision,
                    add_cycles,
                )
                .await
            }
        };

        offline("Keep the v1 endpoint.", 0).await.unwrap();
        let stored = CampaignStore::load(&store_path).unwrap();
        let campaign = stored.find("c").unwrap();
        assert_eq!(campaign.status, CampaignStatus::Paused);
        assert_eq!(campaign.owner_decisions.len(), 1);
        let after_first = foundry_sdk::files::read(&store_path).unwrap();

        let retry = offline("Keep the v1 endpoint.", 0).await.unwrap_err();
        assert!(retry.to_string().contains("already records this owner decision"), "{retry}");
        let with_cycles = offline("Spend more.", 1).await.unwrap_err();
        assert!(
            with_cycles.to_string().contains("foundry campaign resume c --add-cycles 1"),
            "{with_cycles}"
        );
        assert_eq!(
            foundry_sdk::files::read(&store_path).unwrap(),
            after_first,
            "refusals record nothing"
        );
    }

    /// `--offline` edit applies the same transition as the daemon, renders
    /// the amendment, and says the gates were not probed instead of
    /// pretending they passed.
    #[tokio::test]
    async fn offline_edit_amends_reactivates_and_says_no_probe_ran() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let mut seeded = CampaignStore::default();
        seeded.campaigns.push(escalated_campaign_for_offline_decide());
        seeded.save(&store).unwrap();
        let file = dir.path().join("gates.json");
        foundry_sdk::files::write(
            &file,
            r#"[{"kind":"gate","command":"! rg -n 'Thread.sleep' src/test","required":true}]"#,
        )
        .unwrap();

        let out = edit_and_render(
            &store,
            "http://127.0.0.1:0",
            true,
            "c",
            &file,
            "grep matched README text",
        )
        .await
        .unwrap();

        assert!(out.contains("Status:     active"), "{out}");
        assert!(out.contains("Done evidence amended: grep matched README text"), "{out}");
        assert!(
            out.contains("    replacement: gate [required]: ! rg -n 'Thread.sleep' src/test"),
            "{out}"
        );
        assert!(out.contains("not probed: --offline has no gate runner"), "{out}");
        let campaign = CampaignStore::load(&store).unwrap().find("c").unwrap().clone();
        assert_eq!(campaign.status, CampaignStatus::Active);
        assert!(campaign.owner_decisions.last().unwrap().done_evidence_amendment.is_some());
    }

    /// The reason and the file are checked before the store is touched.
    #[tokio::test]
    async fn edit_refuses_a_blank_reason_or_unparsable_file_without_touching_the_store() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let store = dir.path().join("campaigns.json");
        let mut seeded = CampaignStore::default();
        seeded.campaigns.push(escalated_campaign_for_offline_decide());
        seeded.save(&store).unwrap();
        let before = foundry_sdk::files::read(&store).unwrap();
        let good = dir.path().join("gates.json");
        foundry_sdk::files::write(&good, r#"[{"kind":"review","statement":"done"}]"#).unwrap();
        let bad = dir.path().join("bad.json");
        foundry_sdk::files::write(&bad, r#"{"kind":"review"}"#).unwrap();

        let blank = edit_and_render(&store, "http://127.0.0.1:0", true, "c", &good, " ")
            .await
            .unwrap_err();
        assert!(blank.to_string().contains("reason must be non-empty"), "{blank}");
        let unparsable = edit_and_render(&store, "http://127.0.0.1:0", true, "c", &bad, "why")
            .await
            .unwrap_err();
        assert!(unparsable.to_string().contains("parse done evidence"), "{unparsable}");
        assert_eq!(foundry_sdk::files::read(&store).unwrap(), before);
    }

    fn watched(event_type: &str, trace: &str) -> crate::proto::WatchResponse {
        crate::proto::WatchResponse {
            event_id: "evt_x".to_string(),
            event_type: event_type.to_string(),
            project: "p".to_string(),
            payload_json: "{}".to_string(),
            trace_id: trace.to_string(),
            span_id: String::new(),
            parent_span_id: String::new(),
        }
    }

    #[test]
    fn a_cancel_waits_only_for_its_own_cycles_settlement() {
        let event = |event_type: &str, item: &str| crate::proto::WatchResponse {
            event_type: event_type.to_string(),
            payload_json: serde_json::json!({ "item_id": item }).to_string(),
            ..watched(event_type, "t")
        };
        assert!(super::settles_item(&event("work_item_settled", "wi_kept"), "wi_kept"));
        assert!(super::settles_item(&event("work_item_cancelled", "wi_kept"), "wi_kept"));
        assert!(!super::settles_item(&event("work_item_settled", "wi_other"), "wi_kept"));
        assert!(!super::settles_item(&event("work_item_disposed", "wi_kept"), "wi_kept"));
        assert!(!super::settles_item(&event("campaign_cancelled", "wi_kept"), "wi_kept"));
    }

    #[test]
    fn an_advance_ignores_other_workflows_on_its_project() {
        use super::{AdvanceWatchStep, advance_watch_step};
        // Another campaign's formation finishing first ended the watch on
        // 2026-10-11; it must not.
        assert_eq!(
            advance_watch_step(Some("mine"), &watched("campaign_advance_completed", "theirs")),
            None
        );
        assert_eq!(advance_watch_step(None, &watched("campaign_advance_completed", "mine")), None);
        assert_eq!(
            advance_watch_step(Some("mine"), &watched("campaign_advance_completed", "mine")),
            Some(AdvanceWatchStep::Done)
        );
    }

    #[test]
    fn an_advance_whose_outcome_was_discarded_ends_at_its_settlement() {
        use super::{AdvanceWatchStep, advance_watch_step};
        assert_eq!(
            advance_watch_step(Some("mine"), &watched("work_item_settled", "mine")),
            Some(AdvanceWatchStep::Done)
        );
        assert_eq!(
            advance_watch_step(Some("mine"), &watched("work_item_cancelled", "mine")),
            Some(AdvanceWatchStep::Stopped)
        );
        assert_eq!(
            advance_watch_step(Some("mine"), &watched("agent_session_started", "mine")),
            Some(AdvanceWatchStep::Progress)
        );
    }
}
