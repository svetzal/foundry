//! Sense what Foundry owes, from the stores alone.
//!
//! One obligation is one thing to settle: a chain of work items under its
//! root, a project whose maintenance is failing, a campaign's escalation, or a
//! campaign that is blocked or stands still.
use super::{
    care::Care,
    maintenance::{GateFailure, RunFailure},
    policy::ExecutivePolicy,
    wording,
};
use crate::{
    service::{campaign_ops, work_item_ops::is_staged},
    workflow_tracker::ActiveWorkflow,
};
use foundry_sdk::{
    campaign::{Campaign, CampaignStatus, CampaignStore, EXECUTIVE_AUTHORITY},
    event::EventType,
    recovery::{RecoveryKind, RecoveryState},
    registry::{ProjectEntry, Registry},
    sentinel::SentinelStore,
    time::UtcDateTime,
    work_item::{FollowUpObligation, WorkItem, WorkItemKind, WorkItemState, WorkItemStore},
    work_source::WorkSourceKind,
};
use std::collections::{BTreeMap, BTreeSet};

/// Starts the part of an objective the executive wrote, so that a later
/// attempt replaces it instead of adding to it.
pub(super) const GUIDANCE: &str = "\n\nGUIDANCE FROM FOUNDRY'S EXECUTIVE:\n";

/// Runs in a row that did not settle something before Foundry stops waiting
/// for the next one.
pub(super) const UNEXPLAINED_RUNS: usize = 3;
/// Projects that fail one nightly together, without a gate result, are one
/// fault on the host. The fleet observation reports it.
const FLEET: usize = 3;

pub(super) struct Facts<'a> {
    pub ledger: &'a WorkItemStore,
    pub campaigns: &'a CampaignStore,
    pub registry: &'a Registry,
    pub sentinels: &'a SentinelStore,
    pub policy: &'a ExecutivePolicy,
    /// Why failed maintenance runs failed, by work item id. A run is absent
    /// while its trace is still being stored.
    pub runs: &'a BTreeMap<String, RunFailure>,
    /// Workflows under way that may not have reached the ledger yet.
    pub tracked: &'a [ActiveWorkflow],
    pub now: UtcDateTime,
}

/// What would settle an obligation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Need {
    /// Continue this open item: preserved work from its ref, a follow-up from trunk.
    Resume { item: String },
    /// Run this objective again from trunk.
    Restart { objective: String },
    /// Make these required gates pass.
    Gates {
        run: String,
        gates: Vec<GateFailure>,
    },
    /// Maintenance keeps failing and no gate says why.
    Unexplained { run: String, reason: String },
    /// Only another maintenance run can say what a stopped repair still owes.
    NextRun,
    /// Answer the campaign's escalation.
    Decide {
        campaign: String,
        escalated_at: Option<UtcDateTime>,
    },
    /// Start the next cycle of a live campaign that has stopped.
    Advance { campaign: String },
    /// Check again whether what blocks a campaign is gone, and continue it.
    /// Once the recovery is resolved, only the advance is still owed.
    Recover {
        campaign: String,
        recovery: RecoveryState,
    },
    /// No rule settles this. Only the owner may say what happens to it.
    Ask(Ask),
}

impl Need {
    /// The campaign it is about, if it is about one.
    pub(super) fn campaign(&self) -> Option<&str> {
        match self {
            Self::Decide { campaign, .. }
            | Self::Advance { campaign }
            | Self::Recover { campaign, .. } => Some(campaign),
            Self::Resume { .. }
            | Self::Restart { .. }
            | Self::Gates { .. }
            | Self::Unexplained { .. }
            | Self::NextRun
            | Self::Ask(_) => None,
        }
    }

    /// What only the owner can say is fixed, if this waits for that.
    pub(super) fn waits_for_a_fix(&self) -> Option<&RecoveryState> {
        match self {
            Self::Recover { recovery, .. } => {
                Some(recovery).filter(|state| state.is_pending() && !can_pass(state.kind))
            }
            _ => None,
        }
    }
}

/// Whether a fault of this kind can pass without anyone doing something.
///
/// An agent picks the kind, and it has reported a moment without a name server
/// as each of the first four. A check is cheaper than a question.
fn can_pass(kind: RecoveryKind) -> bool {
    match kind {
        RecoveryKind::RunnerUnavailable
        | RecoveryKind::EnvironmentUnavailable
        | RecoveryKind::CapabilityUnavailable
        | RecoveryKind::AccessUnavailable => true,
        RecoveryKind::MissingEvidence | RecoveryKind::UnmetPrecondition => false,
    }
}

/// The key of the obligation to advance the campaign `name`.
pub(super) fn advance_key(name: &str) -> String {
    format!("advance:{name}")
}

/// Whether `item` is an advance of a campaign that the executive started.
pub(super) fn is_own_advance(item: &WorkItem) -> bool {
    item.root_type() == Some(&EventType::CampaignAdvanceRequested)
        && item
            .started_root
            .as_ref()
            .or(item.pending_root.as_ref())
            .is_some_and(|root| root.payload_str("operator_origin") == Some(EXECUTIVE_AUTHORITY))
}

/// Whether the owner stopped `item`, rather than Foundry or its campaign.
fn stopped_by_owner(item: &WorkItem) -> bool {
    item.state == WorkItemState::Cancelled
        && item.operator_action.as_ref().is_some_and(|action| {
            matches!(action.command.as_str(), "cancel" | "close")
                && action.origin != EXECUTIVE_AUTHORITY
        })
}

/// A question about work Foundry has no rule for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Ask {
    pub question: String,
    /// What went wrong, as the ledger recorded it.
    pub why: String,
    /// What closing it means, as the owner reads it.
    pub close: String,
    pub act: Option<Act>,
}

/// What Foundry can do about it when the owner says so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Act {
    /// Run the workflow of this failed item again.
    Repeat { item: String, name: String },
    /// Queue this item without the dependencies that can never land.
    Release { item: String },
}

#[derive(Clone, Debug)]
pub(super) struct Obligation {
    /// Names the obligation for as long as it lasts.
    pub key: String,
    pub project: String,
    pub title: String,
    pub opened_at: Option<UtcDateTime>,
    /// Every work item that belongs to it.
    pub items: BTreeSet<String>,
    /// Its open items: what closing it closes.
    pub open: Vec<String>,
    /// The open tasks a new attempt continues, so that its landing settles them.
    pub continues: Vec<String>,
    /// Work on it is waiting or running.
    pub busy: bool,
    /// Why the last attempt stopped.
    pub stopped: Option<String>,
    /// Why the owner is asked before Foundry tries anything.
    pub ask_first: Option<String>,
    pub need: Need,
}

impl Obligation {
    /// Whether nothing happens here before the owner has answered.
    pub(super) fn asks_first(&self) -> bool {
        self.ask_first.is_some() || matches!(self.need, Need::Ask(_))
    }
}

/// Why an item needs no more work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Moot {
    /// A later good run did the same work.
    Overtaken,
    /// Nothing is owed any more. The text is the reason its closing records.
    Closed(String),
}

#[derive(Default)]
pub(super) struct Sensed {
    /// Oldest first.
    pub obligations: Vec<Obligation>,
    /// Stopped items that need no more work, to settle without a repair.
    pub leftovers: BTreeMap<String, Moot>,
    /// Stopped items that no obligation covers, with who holds each and why.
    pub held: BTreeMap<String, Care>,
    /// Items that wait for another stopped item, by the item they wait for.
    pub behind: BTreeMap<String, String>,
}

/// Whether the executive started `item` under its standing authority.
pub(super) fn is_executive_work(item: &WorkItem) -> bool {
    item.origin.contains(EXECUTIVE_AUTHORITY)
        || item
            .operator_action
            .as_ref()
            .is_some_and(|action| action.origin == EXECUTIVE_AUTHORITY)
}

pub(super) fn is_active(item: &WorkItem) -> bool {
    item.state.is_waiting() || item.occupies_slot()
}

/// The objective a person or a campaign wrote.
pub(in crate::service) fn original_objective(objective: &str) -> &str {
    objective.split(GUIDANCE).next().unwrap_or(objective)
}

/// The items `item` directly follows.
fn parents(item: &WorkItem) -> impl Iterator<Item = &str> {
    item.resumes
        .as_deref()
        .into_iter()
        .chain(item.continues.iter().map(String::as_str))
        .chain(item.follow_up.iter().map(|owed| owed.of.as_str()))
        .chain(
            item.source
                .iter()
                .filter(|source| source.kind == WorkSourceKind::WorkItem)
                .map(|source| source.reference.as_str()),
        )
}

/// Group task work into chains of continuations, each oldest first.
pub(super) fn chains(ledger: &WorkItemStore) -> Vec<Vec<&WorkItem>> {
    let work: Vec<&WorkItem> = ledger
        .items
        .iter()
        .filter(|item| item.kind.is_task_shaped() || item.kind == WorkItemKind::FollowUp)
        .collect();
    let index: BTreeMap<&str, usize> =
        work.iter().enumerate().map(|(at, item)| (item.id.as_str(), at)).collect();
    let mut group: Vec<usize> = (0..work.len()).collect();
    let root = |group: &[usize], mut at: usize| {
        while group[at] != at {
            at = group[at];
        }
        at
    };
    for (at, item) in work.iter().enumerate() {
        for parent in parents(item).filter_map(|id| index.get(id)) {
            if work[*parent].project == item.project {
                let (from, to) = (root(&group, at), root(&group, *parent));
                group[from] = to;
            }
        }
    }
    let mut chains: BTreeMap<usize, Vec<&WorkItem>> = BTreeMap::new();
    for (at, item) in work.iter().enumerate() {
        chains.entry(root(&group, at)).or_default().push(item);
    }
    let mut chains: Vec<_> = chains.into_values().collect();
    for chain in &mut chains {
        chain.sort_by_key(|item| (item.submitted_at, item.id.clone()));
    }
    chains
}

/// Whether a repair, or the owner through one, may take this open item on.
fn is_owed(item: &WorkItem) -> bool {
    if item.kept_by_campaign_cancel() || is_staged(item) {
        return false;
    }
    match (item.kind, item.state) {
        (WorkItemKind::FollowUp, state) => state.is_open(),
        (WorkItemKind::Task, WorkItemState::Preserved | WorkItemState::Failed) => true,
        // A blocked repair is the same obligation, still open.
        (WorkItemKind::Task, WorkItemState::NeedsDecision) => {
            is_executive_work(item) && item.pending_root.is_none()
        }
        _ => false,
    }
}

/// How a chain continues: from the newest preserved work, else from its
/// follow-up, else from trunk. Preserved work that no longer rebases onto
/// trunk starts again from trunk.
fn continuation(owed: &[&WorkItem]) -> Option<Need> {
    let newest = owed.last()?;
    let conflicted = newest.state != WorkItemState::Preserved && newest.reason.contains("conflict");
    let resumable = owed
        .iter()
        .rev()
        .find(|item| item.state == WorkItemState::Preserved && !conflicted)
        .or_else(|| owed.iter().rev().find(|item| item.kind == WorkItemKind::FollowUp));
    Some(resumable.map_or_else(
        || Need::Restart {
            objective: original_objective(&newest.objective).to_owned(),
        },
        |item| Need::Resume {
            item: item.id.clone(),
        },
    ))
}

fn stopped_reason(owed: &[&WorkItem]) -> Option<String> {
    let last = owed.iter().rev().find(|item| item.kind != WorkItemKind::FollowUp)?;
    let kept = last
        .disposition
        .as_ref()
        .and_then(|kept| kept.preservation_ref.as_deref())
        .map_or_else(String::new, |at| format!(" Its work is kept at {at}."));
    Some(format!("{}.{kept}", last.reason.trim_end_matches('.')))
}

fn chain_title(project: &str, root: &WorkItem, owed: &[&WorkItem]) -> String {
    let red = owed.iter().any(|item| {
        item.follow_up
            .as_ref()
            .is_some_and(|owed| matches!(owed.obligation, FollowUpObligation::TrunkCi { .. }))
    });
    let title = if red {
        format!("CI is failing on the main branch of {project}")
    } else {
        let what = if owed.iter().any(|item| item.kind == WorkItemKind::FollowUp) {
            "Work left over"
        } else {
            "Unfinished work"
        };
        format!(
            "{what} in {project}: {}",
            wording::headline(original_objective(&root.objective))
        )
    };
    wording::brief(&title, wording::TITLE_LIMIT)
}

fn ids(items: &[&WorkItem]) -> Vec<String> {
    items.iter().map(|item| item.id.clone()).collect()
}

/// What a chain owes through its `owed` open items, if anything.
pub(super) fn chain_obligation(chain: &[&WorkItem], owed: &[&WorkItem]) -> Option<Obligation> {
    let root = chain.first()?;
    let need = continuation(owed)?;
    Some(Obligation {
        key: format!("work:{}", root.id),
        project: root.project.clone(),
        title: chain_title(&root.project, root, owed),
        opened_at: Some(root.submitted_at),
        items: chain.iter().map(|item| item.id.clone()).collect(),
        continues: ids(owed),
        open: ids(owed),
        busy: chain.iter().any(|item| is_active(item)),
        stopped: stopped_reason(owed),
        ask_first: None,
        need,
    })
}

/// A project whose newest finished maintenance run failed.
struct Failing<'a> {
    /// Consecutive failed runs, newest first.
    runs: Vec<&'a WorkItem>,
    running: bool,
}

impl Facts<'_> {
    pub(super) fn healable(&self, project: &str) -> Option<&ProjectEntry> {
        self.registry
            .find_project(project)
            .filter(|entry| entry.skip.is_none() && self.policy.heals(project))
    }

    /// Whether a live campaign or initiative will act on this chain itself.
    pub(super) fn is_steered(&self, chain: &[&WorkItem]) -> bool {
        chain.iter().any(|item| {
            let campaign = item
                .campaign_name()
                .and_then(|name| self.campaigns.find(name))
                .is_some_and(|campaign| !campaign.status.is_terminal());
            let initiative = item
                .source
                .as_ref()
                .filter(|source| source.kind == WorkSourceKind::Initiative)
                .and_then(|source| self.campaigns.find_initiative(&source.reference))
                .is_some_and(|initiative| !initiative.status.is_terminal());
            campaign || initiative
        })
    }

    /// Finished maintenance runs of `project` that could change it, newest first.
    pub(super) fn finished_runs(&self, project: &str) -> Vec<&WorkItem> {
        let mut runs: Vec<_> = self
            .ledger
            .items
            .iter()
            .filter(|item| {
                item.kind == WorkItemKind::Maintenance
                    && item.project == project
                    && matches!(item.state, WorkItemState::Landed | WorkItemState::Failed)
                    && item
                        .started_root
                        .as_ref()
                        .is_none_or(|root| root.throttle.permits_mutation())
            })
            .collect();
        runs.sort_by_key(|item| std::cmp::Reverse((item.submitted_at, item.id.clone())));
        runs
    }

    fn failing_maintenance(&self) -> BTreeMap<&str, Failing<'_>> {
        self.registry
            .projects
            .iter()
            .filter(|entry| self.healable(&entry.name).is_some())
            .filter_map(|entry| {
                let runs: Vec<_> = self
                    .finished_runs(&entry.name)
                    .into_iter()
                    .take_while(|run| run.state == WorkItemState::Failed)
                    .collect();
                let running = self.ledger.items.iter().any(|item| {
                    item.kind == WorkItemKind::Maintenance
                        && item.project == entry.name
                        && is_active(item)
                });
                (!runs.is_empty()).then_some((entry.name.as_str(), Failing { runs, running }))
            })
            .collect()
    }

    /// Whether `run` is one of several projects the same nightly failed
    /// without a gate result.
    pub(super) fn is_fleet_failure(&self, run: &WorkItem) -> bool {
        let night =
            |item: &WorkItem| item.started_root.as_ref().and_then(|root| root.gather_id.clone());
        let Some(this) = night(run) else {
            return false;
        };
        let projects: BTreeSet<&str> = self
            .ledger
            .items
            .iter()
            .filter(|item| {
                item.kind == WorkItemKind::Maintenance
                    && item.state == WorkItemState::Failed
                    && night(item).as_ref() == Some(&this)
                    && self.runs.get(&item.id) == Some(&RunFailure::NoGate)
            })
            .map(|item| item.project.as_str())
            .collect();
        projects.len() >= FLEET
    }

    /// What the failing runs of `project` ask for, or `None` while the next
    /// nightly may still settle them.
    fn maintenance_need(&self, project: &str, failing: &Failing<'_>) -> Option<Need> {
        let maintains = self.healable(project)?.actions.maintain;
        let newest = failing.runs.first()?;
        // The next run may still settle these: it tries again, and it
        // maintains the project first where that is enabled.
        let hopeful = |failure: &RunFailure| match failure {
            RunFailure::NoGate => true,
            RunFailure::WithoutMaintenance(_) => maintains,
            RunFailure::AfterMaintenance(_) => false,
        };
        let failure = self.runs.get(&newest.id)?;
        let recurring = failing.runs.get(..UNEXPLAINED_RUNS).is_some_and(|nights| {
            nights.iter().all(|run| self.runs.get(&run.id).is_some_and(hopeful))
        });
        if hopeful(failure) && !recurring {
            return None;
        }
        let gates = match failure {
            RunFailure::AfterMaintenance(gates) | RunFailure::WithoutMaintenance(gates) => {
                Some(gates)
            }
            RunFailure::NoGate => None,
        };
        if let Some(gates) = gates {
            return Some(Need::Gates {
                run: newest.id.clone(),
                gates: gates.clone(),
            });
        }
        (!self.is_fleet_failure(newest)).then(|| Need::Unexplained {
            run: newest.id.clone(),
            reason: newest.reason.clone(),
        })
    }

    fn maintenance_obligation(
        &self,
        project: &str,
        failing: &Failing<'_>,
        repairs: &[&Vec<&WorkItem>],
    ) -> Option<Obligation> {
        let newest = failing.runs.first()?;
        let first = failing.runs.last()?;
        let work = || repairs.iter().flat_map(|chain| chain.iter().copied());
        // A landed repair stands until a newer run fails.
        if work().any(|item| {
            item.kind == WorkItemKind::Task
                && item.state == WorkItemState::Landed
                && item.settled_at >= newest.settled_at
        }) {
            return None;
        }
        let need = match self.maintenance_need(project, failing) {
            None if !repairs.is_empty() => Need::NextRun,
            need => need?,
        };
        let mut owed: Vec<_> = work().filter(|item| is_owed(item)).collect();
        owed.sort_by_key(|item| item.submitted_at);
        let continues = ids(&owed);
        let mut open = ids(&failing.runs);
        open.extend(continues.iter().cloned());
        Some(Obligation {
            key: format!("maintenance:{}", first.id),
            project: project.to_owned(),
            title: if failing.runs.len() > 1 {
                format!("Maintenance keeps failing in {project}")
            } else {
                format!("Maintenance failed in {project}")
            },
            opened_at: Some(first.submitted_at),
            items: open.iter().cloned().chain(work().map(|item| item.id.clone())).collect(),
            open,
            continues,
            busy: failing.running || work().any(is_active),
            stopped: stopped_reason(&owed),
            ask_first: None,
            need,
        })
    }

    fn escalations(&self) -> impl Iterator<Item = Obligation> {
        self.campaigns
            .campaigns
            .iter()
            .filter(|campaign| {
                campaign.status == CampaignStatus::Escalated
                    && campaign.initiative.is_none()
                    && self.healable(&campaign.project).is_some()
            })
            .map(|campaign| {
                let escalated_at = campaign.open_escalation.as_ref().map(|open| open.escalated_at);
                let when = escalated_at.map_or_else(
                    || format!("cycle {}", campaign.cycles_completed),
                    |at| at.to_rfc3339(),
                );
                Obligation {
                    key: format!("escalation:{}:{when}", campaign.name),
                    project: campaign.project.clone(),
                    title: format!("{} needs a decision", campaign.name),
                    opened_at: escalated_at,
                    items: BTreeSet::new(),
                    open: Vec::new(),
                    continues: Vec::new(),
                    busy: false,
                    stopped: None,
                    ask_first: None,
                    need: Need::Decide {
                        campaign: campaign.name.clone(),
                        escalated_at,
                    },
                }
            })
    }

    /// Whether an advance or a cycle of the campaign `name` waits or runs.
    pub(super) fn is_moving(&self, name: &str) -> bool {
        campaign_ops::find_campaign_work_in_flight(name, self.ledger, self.tracked).is_some()
    }

    /// Whether `campaign` continues once CI on the main branch has finished.
    pub(super) fn awaits_trunk_ci(&self, campaign: &Campaign) -> bool {
        let project = &campaign.project;
        !self.ledger.trunk_ci_pending(project).is_empty()
            && self
                .ledger
                .campaigns_awaiting_trunk_ci(project)
                .iter()
                .any(|(waiting, _)| *waiting == campaign.name)
    }

    /// Whether `campaign` should be moving and the executive may see to it.
    fn is_ours(&self, campaign: &Campaign) -> bool {
        campaign.status == CampaignStatus::Active
            && campaign.initiative.is_none()
            && self.healable(&campaign.project).is_some()
    }

    fn work_of<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a WorkItem> {
        self.ledger.items.iter().filter(move |item| item.campaign_name() == Some(name))
    }

    /// What `campaign` owes while an operational recovery stops it, and until
    /// the advance that a recheck asked for has ended.
    ///
    /// A failed recheck records a new recovery, so the key names the campaign
    /// and the cycle it cannot get past, never the recovery.
    pub(super) fn recovery_obligation(&self, campaign: &Campaign) -> Option<Obligation> {
        let recovery = campaign.recovery.as_ref().filter(|_| self.is_ours(campaign))?;
        let name = &campaign.name;
        let moving = self.is_moving(name) || self.awaits_trunk_ci(campaign);
        let busy = match &recovery.resolution {
            None => moving,
            Some(resolved) => {
                let mut since =
                    self.work_of(name).filter(|item| item.submitted_at >= resolved.resolved_at);
                match (since.next(), since.next()) {
                    // The daemon stopped before the advance was admitted.
                    (None, _) => moving || self.is_fresh(resolved.resolved_at),
                    (Some(_), None) if moving => true,
                    // Its cycle, or the campaign's end, is on its way.
                    (Some(advance), None)
                        if advance.state == WorkItemState::Landed && self.is_recent(advance) =>
                    {
                        true
                    }
                    _ => return None,
                }
            }
        };
        Some(Obligation {
            key: format!("recovery:{name}:{}", campaign.cycles_completed),
            project: campaign.project.clone(),
            title: format!("The campaign {name} is blocked"),
            opened_at: Some(recovery.recorded_at),
            items: BTreeSet::new(),
            open: Vec::new(),
            continues: Vec::new(),
            busy,
            stopped: Some(recovery.detail.clone()),
            ask_first: None,
            need: Need::Recover {
                campaign: name.clone(),
                recovery: recovery.clone(),
            },
        })
    }

    /// A campaign that has started, may still run cycles, and has nothing that
    /// would continue it. One that never ran a cycle waits for its owner.
    fn idle_obligation(&self, campaign: &Campaign) -> Option<Obligation> {
        let name = &campaign.name;
        if !self.is_ours(campaign)
            || campaign.cycles_completed == 0
            || campaign.cycles_completed >= campaign.budget.max_cycles
            || campaign.recovery.as_ref().is_some_and(RecoveryState::is_pending)
        {
            return None;
        }
        // Its record stays open until the advance it started has ended.
        let busy = self.work_of(name).any(|item| is_active(item) && is_own_advance(item));
        let moves = self.is_moving(name)
            || self.awaits_trunk_ci(campaign)
            || self.work_of(name).any(|item| self.is_recent(item));
        if moves && !busy {
            return None;
        }
        let newest = self.work_of(name).max_by_key(|item| item.settled_at)?;
        Some(Obligation {
            key: advance_key(name),
            project: campaign.project.clone(),
            title: format!("The campaign {name} has stopped"),
            opened_at: newest.settled_at,
            items: BTreeSet::new(),
            open: Vec::new(),
            continues: Vec::new(),
            busy,
            stopped: Some("The campaign is active, but none of its work waits or runs.".into()),
            ask_first: stopped_by_owner(newest).then(|| {
                "Its last work was cancelled or closed by hand, and nothing else continues it."
                    .to_owned()
            }),
            need: Need::Advance {
                campaign: name.clone(),
            },
        })
    }

    /// The maintenance run a chain of the executive's repairs answers.
    pub(super) fn answered_run(&self, chain: &[&WorkItem]) -> Option<&WorkItem> {
        chain
            .iter()
            .filter(|item| is_executive_work(item))
            .flat_map(|item| parents(item))
            .filter_map(|id| self.ledger.find(id))
            .find(|parent| parent.kind == WorkItemKind::Maintenance)
    }

    /// Everything Foundry owes, and who holds every other stopped item.
    pub(super) fn sense(&self) -> Sensed {
        let failing = self.failing_maintenance();
        let all = chains(self.ledger);
        let mut repairs: BTreeMap<&str, Vec<&Vec<&WorkItem>>> = BTreeMap::new();
        let mut sensed = Sensed::default();
        for chain in &all {
            let Some(root) = chain.first() else { continue };
            if self.healable(&root.project).is_none() || self.is_steered(chain) {
                continue;
            }
            let mut owed: Vec<_> = chain.iter().copied().filter(|item| is_owed(item)).collect();
            if let Some(run) = self.answered_run(chain) {
                if failing
                    .get(root.project.as_str())
                    .is_some_and(|failing| failing.runs.iter().any(|failed| failed.id == run.id))
                {
                    repairs.entry(root.project.as_str()).or_default().push(chain);
                    continue;
                }
                // Maintenance passed since. Only what a landed repair left
                // over is still owed.
                let (left, moot): (Vec<_>, Vec<_>) =
                    owed.into_iter().partition(|item| item.kind == WorkItemKind::FollowUp);
                sensed.leftovers.extend(moot.iter().filter(|item| !is_active(item)).map(|item| {
                    (item.id.clone(), Moot::Closed("A later maintenance run passed.".into()))
                }));
                owed = left;
            }
            sensed.obligations.extend(chain_obligation(chain, &owed));
        }
        for (project, failing) in &failing {
            let repairs = repairs.get(project).map_or(&[][..], Vec::as_slice);
            if let Some(obligation) = self.maintenance_obligation(project, failing, repairs) {
                sensed.obligations.push(obligation);
                continue;
            }
            for chain in repairs {
                let left: Vec<_> = chain
                    .iter()
                    .copied()
                    .filter(|item| item.kind == WorkItemKind::FollowUp && is_owed(item))
                    .collect();
                sensed.obligations.extend(chain_obligation(chain, &left));
            }
        }
        sensed.obligations.extend(self.escalations());
        let campaigns = &self.campaigns.campaigns;
        sensed
            .obligations
            .extend(campaigns.iter().filter_map(|campaign| self.recovery_obligation(campaign)));
        self.place_the_rest(&all, &mut sensed);
        for campaign in campaigns {
            let known = sensed
                .obligations
                .iter()
                .any(|owed| owed.need.campaign() == Some(campaign.name.as_str()));
            if !known {
                sensed.obligations.extend(self.idle_obligation(campaign));
            }
        }
        sensed
            .obligations
            .sort_by(|a, b| (a.opened_at, &a.key).cmp(&(b.opened_at, &b.key)));
        sensed
    }
}
