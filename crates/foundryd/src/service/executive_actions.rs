//! Admit one child named by an operator's instruction. The scheduler owns its
//! execution, and the source or ledger record remains the authority on outcome.
use super::{FoundryService, RuntimeContext, campaign_ops, initiative_ops, work_item_ops};
use crate::proto::{AdvanceCampaignRequest, AdvanceInitiativeRequest};
use foundry_sdk::campaign::{Campaign, CampaignStatus, CampaignStore};
use foundry_sdk::event::{Event, EventType, mint_span_id};
use foundry_sdk::recovery::RecoveryState;
use foundry_sdk::throttle::Throttle;
use foundry_sdk::work_item::{WorkItemKind, WorkItemState, WorkItemStore};
use foundry_sdk::work_source::WorkSource;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::Path;
use tonic::{Request, Status};

const CYCLE_BUDGET: u64 = 2;

/// What an initiative waiting for its owner's confirmation asks.
pub(super) const CONFIRM_COMPLETION: &str =
    "The initiative has evidence ready for owner confirmation.";

/// An operator's regular advance spawns its traced workflow. The executive
/// waits only for the initial advance's durable admission receipt.
pub(super) fn start_advance(
    mut event: Event,
    ctx: &RuntimeContext,
    initial_trace: Option<&str>,
) -> Result<String, Status> {
    if let Some(trace) = initial_trace {
        event.id = format!("evt_executive_{trace}");
        ctx.engine.queue_work(&event).map_err(internal)?;
        return Ok(event.id);
    }
    let id = event.id.clone();
    super::spawn_workflow(event, ctx);
    Ok(id)
}

fn internal(error: impl std::fmt::Display) -> Status {
    Status::internal(error.to_string())
}

/// The one identifier `purpose` gives `subject`, on every run and restart.
pub(super) fn identity(purpose: &[u8], subject: &[u8]) -> uuid::Uuid {
    let digest = Sha256::new().chain_update(purpose).chain_update(subject).finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Uuid::from_bytes(bytes)
}

/// A new task from trunk, reserved in the executive's journal under `trace`.
pub(super) struct TaskRequest {
    pub(super) trace: String,
    pub(super) project: String,
    pub(super) objective: String,
    pub(super) origin: String,
    pub(super) provider: Option<&'static str>,
    /// Open items its landing settles.
    pub(super) continues: Vec<String>,
    /// The work item it answers.
    pub(super) parent: Option<String>,
}

/// Queue `request` once. Asking again, also after a restart or after the item
/// was cancelled, returns the same item.
pub(super) fn queue_task(
    ledger: &Path,
    ctx: &RuntimeContext,
    request: &TaskRequest,
) -> Result<String, Status> {
    let items = work_item_ops::load_store(ledger)?;
    if let Some(item) =
        items.items.iter().find(|item| item.trace_id.as_deref() == Some(&request.trace))
    {
        return Ok(item.id.clone());
    }
    let mut payload = json!({"project":request.project,"workflow":"task",
        "prompt":request.objective,"operator_origin":request.origin});
    if let Some(provider) = request.provider {
        payload["agent_provider"] = json!(provider);
    }
    if !request.continues.is_empty() {
        payload["continues"] = json!(request.continues);
    }
    let mut root =
        Event::new(EventType::ExecutionRequested, request.project.clone(), Throttle::Full, payload)
            .with_trace_id(Some(request.trace.clone()))
            .with_span_ids(Some(mint_span_id()), None)
            .with_source(request.parent.as_ref().map(WorkSource::work_item));
    root.id = format!("evt_executive_{}", request.trace);
    ctx.engine.queue_work(&root).map_err(internal)
}

/// Run the workflow of the failed `item` again as new work under `trace`.
/// Asking again returns the same item, also after a restart.
pub(super) fn repeat_run(
    ledger: &Path,
    ctx: &RuntimeContext,
    item: &str,
    trace: &str,
) -> Result<String, Status> {
    let items = work_item_ops::load_store(ledger)?;
    if let Some(again) = items.items.iter().find(|other| other.trace_id.as_deref() == Some(trace)) {
        return Ok(again.id.clone());
    }
    let failed = items.find(item).ok_or_else(|| Status::not_found("the failed work is gone"))?;
    let first = failed
        .started_root
        .as_ref()
        .ok_or_else(|| Status::failed_precondition("the failed run left nothing to start again"))?;
    let mut payload = first.payload.clone();
    if let Some(fields) = payload.as_object_mut() {
        fields.remove(foundry_blocks::blocks::ADMITTED_WORK_ITEM_KEY);
    }
    let mut root =
        Event::new(first.event_type.clone(), first.project.clone(), Throttle::Full, payload)
            .with_trace_id(Some(trace.to_owned()))
            .with_span_ids(Some(mint_span_id()), None)
            .with_source(Some(WorkSource::work_item(item)));
    root.id = format!("evt_executive_{trace}");
    ctx.engine.queue_work(&root).map_err(internal)
}

pub(super) async fn dispatch(
    service: &FoundryService,
    instruction_id: &str,
    project: &str,
    kind: &str,
    objective: &str,
) -> Result<String, Status> {
    let uuid = uuid::Uuid::parse_str(instruction_id)
        .map_err(|_| Status::invalid_argument("delegation requires an operator instruction"))?;
    let trace = identity(b"foundry.executive.delegation/v1", uuid.as_bytes())
        .simple()
        .to_string();
    let req = Delegation {
        origin: format!("Executive instruction {instruction_id}"),
        project: project.into(),
        kind: kind.into(),
        objective: objective.into(),
        name: format!("executive-{trace}"),
        trace,
    };
    let ledger = service.work_items_path.clone();
    service.campaign_operation(move |path, ctx| req.admit(path, &ledger, ctx)).await
}

struct Delegation {
    origin: String,
    project: String,
    kind: String,
    objective: String,
    name: String,
    trace: String,
}

impl Delegation {
    fn admit(&self, path: &Path, ledger: &Path, ctx: &RuntimeContext) -> Result<String, Status> {
        {
            let registry = ctx.registry.read().map_err(internal)?;
            let entry = registry.find_project(&self.project).ok_or_else(|| {
                Status::failed_precondition("delegation requires a registered project")
            })?;
            if let Some(reason) = &entry.skip {
                return Err(Status::failed_precondition(format!("project is skipped: {reason}")));
            }
        }
        if self.objective.trim().is_empty() {
            return Err(Status::invalid_argument("delegated work requires an objective"));
        }
        let items = work_item_ops::load_store(ledger)?;
        // Cancelling waiting work discards its pending root. Its trace survives,
        // including when the daemon stopped before the executive saved its link.
        let existing =
            items.items.iter().find(|item| item.trace_id.as_deref() == Some(&self.trace));
        match self.kind.as_str() {
            "task" => queue_task(
                ledger,
                ctx,
                &TaskRequest {
                    trace: self.trace.clone(),
                    project: self.project.clone(),
                    objective: self.objective.clone(),
                    origin: self.origin.clone(),
                    provider: Some("codex"),
                    continues: vec![],
                    parent: None,
                },
            ),
            "campaign" | "initiative" => {
                self.ensure_source(path, ctx)?;
                if existing.is_none() {
                    self.advance(path, ledger, ctx)?;
                }
                Ok(self.name.clone())
            }
            _ => Err(Status::invalid_argument("instruction does not authorize delegation")),
        }
    }

    /// Create an initiative and its first member in a single store transaction.
    /// A crash between creation and first admission can safely repeat this step.
    fn ensure_source(&self, path: &Path, ctx: &RuntimeContext) -> Result<(), Status> {
        let mut guard = CampaignStore::lock_exclusive(path).map_err(internal)?;
        let initiative = self.kind == "initiative";
        let member = if initiative {
            format!("{}-delivery", self.name)
        } else {
            self.name.clone()
        };
        if let Some(existing) = guard.store.find(&member) {
            if existing.authorized_by.as_deref() != Some(&self.origin)
                || existing.project != self.project
                || existing.mission != self.objective
                || (initiative
                    && !guard.store.find_initiative(&self.name).is_some_and(|i| {
                        i.authorized_by.as_deref() == Some(&self.origin)
                            && i.projects == [self.project.as_str()]
                            && i.outcome == self.objective
                    }))
            {
                return Err(Status::already_exists(
                    "delegated source identity already belongs to other work",
                ));
            }
            return Ok(());
        }
        let evidence = json!([{"kind":"review","statement":self.objective}]);
        let campaign = serde_json::from_value(json!({
            "name":member, "project":self.project, "mission":self.objective,
            "done_evidence":evidence, "budget":{"max_cycles":CYCLE_BUDGET},
            "authorized_by":self.origin, "agent_provider":"codex",
            "providers":{"formation":"codex","execution":"codex","review":"codex"}
        }))
        .map_err(internal)?;
        super::campaign_ops::validate_campaign_definition(&campaign, &ctx.registry)?;
        guard.store.add(campaign).map_err(internal)?;
        if initiative {
            let definition = serde_json::from_value(json!({
                "name":self.name,"outcome":self.objective,"projects":[self.project],
                "members":[{"kind":"campaign","name":member}], "done_evidence":evidence,
                "budget":{"max_cycles":CYCLE_BUDGET,"max_active_members":1,"max_open_questions":1},
                "authorized_by":self.origin,"agent_provider":"codex",
                "providers":{"formation":"codex","execution":"codex","review":"codex"}
            }))
            .map_err(internal)?;
            guard
                .store
                .add_initiative(definition, std::slice::from_ref(&self.project))
                .map_err(initiative_ops::error)?;
        }
        guard.save().map_err(internal)
    }

    fn advance(&self, path: &Path, ledger: &Path, ctx: &RuntimeContext) -> Result<(), Status> {
        if self.kind == "campaign" {
            campaign_ops::advance_traced(
                path,
                ledger,
                ctx,
                Request::new(AdvanceCampaignRequest {
                    name: self.name.clone(),
                    operator_origin: self.origin.clone(),
                }),
                Some(&self.trace),
            )?;
        } else {
            initiative_ops::advance_traced(
                path,
                ledger,
                ctx,
                AdvanceInitiativeRequest {
                    name: self.name.clone(),
                    member: None,
                    operator_origin: self.origin.clone(),
                },
                Some(&self.trace),
            )?;
        }
        Ok(())
    }
}

pub(super) async fn observe(
    service: &FoundryService,
    kind: &str,
    target_id: &str,
) -> Result<(String, String), Status> {
    let ledger = service.work_items_path.clone();
    let kind = kind.to_owned();
    let target = target_id.to_owned();
    service
        .campaign_operation(move |path, _| child_state(path, &ledger, &kind, &target))
        .await
}

/// A dispatched objective stays open when its cycle failed before a review.
/// The campaign counter advances at dispatch, so a counter alone cannot tell
/// the operator that the unreviewed cycle is still running.
fn stopped_cycle(campaign: &Campaign, items: &WorkItemStore) -> Option<(String, String)> {
    if campaign.status != CampaignStatus::Active
        || campaign.recovery.as_ref().is_some_and(RecoveryState::is_pending)
        || !campaign.has_cycle_in_flight()
        || campaign_ops::find_campaign_work_in_flight(&campaign.name, items, &[]).is_some()
    {
        return None;
    }
    let cycle = campaign.objective_history.last()?.cycle;
    let item = items
        .items
        .iter()
        .filter(|item| {
            item.kind == WorkItemKind::CampaignCycle
                && item.campaign_name() == Some(campaign.name.as_str())
                && item.campaign_cycle() == Some(cycle)
        })
        .max_by_key(|item| item.submitted_at)?;
    let state = match item.state {
        WorkItemState::Failed | WorkItemState::Cancelled => "failed",
        WorkItemState::Preserved | WorkItemState::NeedsDecision => "needs_attention",
        _ => return None,
    };
    Some((
        state.into(),
        format!(
            "Campaign {} cycle {cycle} stopped before review. Work item {} is {}. {}",
            campaign.name,
            item.id,
            item.state.tag(),
            item.reason
        ),
    ))
}

/// A project may have several CI watches. Only report the watch actually
/// named in this campaign's latest stand-down, while that watch is pending.
fn trunk_ci_wait(campaign: &Campaign, ledger: &WorkItemStore) -> Option<String> {
    if campaign.status != CampaignStatus::Active {
        return None;
    }
    let (_, advance_id) = ledger
        .campaigns_awaiting_trunk_ci(&campaign.project)
        .into_iter()
        .find(|(name, _)| name == &campaign.name)?;
    let advance = ledger.find(&advance_id)?;
    ledger.trunk_ci_pending(&campaign.project).into_iter().find_map(|item| {
        let watch = item.ci.as_ref()?;
        let reason = foundry_sdk::trunk_ci::awaiting_reason(&watch.commit, &item.id);
        (advance.reason == reason).then(|| {
            let detail = watch.detail.as_deref().unwrap_or("CI has yet to report a conclusion.");
            format!("{} is {reason} on {}/{}. {detail}", campaign.name, watch.repo, watch.branch)
        })
    })
}

fn task_state(ledger: &Path, target: &str) -> Result<(String, String), Status> {
    let store = work_item_ops::load_store(ledger)?;
    let item = store
        .find(target)
        .ok_or_else(|| Status::not_found(format!("unknown work item {target}")))?;
    let result = match item.state.tag() {
        "landed" => "completed",
        "needs_decision" | "preserved" => "needs_attention",
        "failed" | "cancelled" => "failed",
        _ => "waiting",
    };
    Ok((result.into(), format!("Task {}. {}", item.state.tag(), item.reason)))
}

fn campaign_detail(campaign: &Campaign, items: &WorkItemStore) -> String {
    campaign
        .open_escalation
        .as_ref()
        .map(|e| e.reason.clone())
        .or_else(|| campaign.recovery.as_ref().filter(|r| r.is_pending()).map(|r| r.detail.clone()))
        .or_else(|| {
            campaign_ops::find_campaign_work_in_flight(&campaign.name, items, &[])
                .map(|work| format!("{} is {}.", work.kind, work.state))
        })
        .or_else(|| trunk_ci_wait(campaign, items))
        .unwrap_or_else(|| {
            format!(
                "{} of {} authorized cycles completed.",
                campaign.cycles_completed, campaign.budget.max_cycles
            )
        })
}

fn child_state(
    path: &Path,
    ledger: &Path,
    kind: &str,
    target: &str,
) -> Result<(String, String), Status> {
    if kind == "task" {
        return task_state(ledger, target);
    }
    let store = CampaignStore::load(path).map_err(internal)?;
    let items = work_item_ops::load_store(ledger)?;
    let (status, detail) = match kind {
        "campaign" => {
            let c = store
                .find(target)
                .ok_or_else(|| Status::not_found("unknown executive campaign"))?;
            if let Some(stopped) = stopped_cycle(c, &items) {
                return Ok(stopped);
            }
            if c.status == CampaignStatus::Active
                && let Some(recovery) = c.recovery.as_ref().filter(|r| r.is_pending())
                && campaign_ops::find_campaign_work_in_flight(target, &items, &[]).is_none()
            {
                return Ok((
                    "needs_attention".into(),
                    format!("Campaign recovery ({}): {}", recovery.kind, recovery.detail),
                ));
            }
            (c.status.to_string(), campaign_detail(c, &items))
        }
        "initiative" => {
            let i = store
                .find_initiative(target)
                .ok_or_else(|| Status::not_found("unknown executive initiative"))?;
            if i.completion_proposal.is_some() && !i.status.is_terminal() {
                return Ok(("needs_attention".into(), CONFIRM_COMPLETION.into()));
            }
            if !i.status.is_terminal()
                && let Some(q) = i.open_questions.first()
            {
                return Ok(("needs_attention".into(), q.question.clone()));
            }
            if !i.status.is_terminal()
                && !i.recovery.as_ref().is_some_and(RecoveryState::is_pending)
                && initiative_ops::steering_work_in_flight(target, &items, &[]).is_none()
                && let Some(stopped) = i
                    .members
                    .iter()
                    .filter(|member| !i.holds.iter().any(|hold| hold.member == member.name))
                    .filter_map(|member| store.find(&member.name))
                    .find_map(|member| stopped_cycle(member, &items))
            {
                return Ok(stopped);
            }
            let detail = i
                .recovery
                .as_ref()
                .filter(|r| r.is_pending())
                .map(|r| r.detail.clone())
                .or_else(|| {
                    initiative_ops::steering_work_in_flight(target, &items, &[])
                        .map(|work| format!("Steering is {}.", work.state))
                })
                .or_else(|| {
                    i.members.iter().find_map(|member| {
                        campaign_ops::find_campaign_work_in_flight(&member.name, &items, &[])
                            .map(|work| format!("Member {} is {}.", member.name, work.state))
                    })
                })
                .or_else(|| {
                    if i.status.is_terminal() {
                        return None;
                    }
                    i.members
                        .iter()
                        .filter(|member| !i.holds.iter().any(|h| h.member == member.name))
                        .filter_map(|member| store.find(&member.name))
                        .find_map(|member| trunk_ci_wait(member, &items))
                })
                .unwrap_or_else(|| {
                    format!("Steering decisions recorded: {}.", i.steering_history.len())
                });
            (i.status.to_string(), detail)
        }
        _ => return Err(Status::invalid_argument("unknown delegation kind")),
    };
    let result = match status.as_str() {
        "completed" => "completed",
        "cancelled" => "failed",
        "escalated" => "needs_attention",
        _ => "waiting",
    };
    Ok((result.into(), format!("{kind} {status}. {detail}")))
}

mod recheck;
pub(super) use recheck::{recheck, recovery_candidate};

#[cfg(test)]
pub(in crate::service) mod tests;
