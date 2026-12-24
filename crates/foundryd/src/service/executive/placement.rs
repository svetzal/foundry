//! Give every stopped item that no obligation covers exactly one place.
//!
//! [`Facts::place`] is exhaustive over what an item can be, and every branch
//! returns a [`Place`], so no stopped item is ever passed over.
use super::{
    care::Care,
    maintenance::RunFailure,
    obligations::{
        Act, Ask, Facts, Moot, Need, Obligation, Sensed, UNEXPLAINED_RUNS, advance_key,
        chain_obligation, is_active, is_executive_work, is_own_advance, original_objective,
    },
    wording,
};
use crate::service::{campaign_ops, initiative_ops, work_item_ops::is_staged};
use foundry_blocks::dependency_updates::majors;
use foundry_sdk::{
    campaign::{Campaign, CampaignStatus, EXECUTIVE_AUTHORITY},
    event::EventType,
    initiative::Initiative,
    recovery::RecoveryState,
    registry::UpdatePolicy,
    sentinel::SentinelEntry,
    time::{SignedDuration, UtcDateTime},
    work_item::{WorkItem, WorkItemKind, WorkItemState},
    work_source::WorkSourceKind,
};
use std::collections::{BTreeMap, BTreeSet};

/// How long an admission or a campaign's own next step may take before it
/// counts as lost.
const GRACE_SECS: i64 = 600;

/// The project of work that belongs to the host rather than to a repository.
const SYSTEM: &str = "system";

/// Where one stopped item belongs.
enum Place {
    /// Someone already has it, or a scheduled run will take it.
    Held(Care),
    /// The executive settles it, or asks about it.
    Owed(Box<Obligation>),
    /// Nothing is owed any more.
    Moot(Moot),
    /// It waits for this other stopped item.
    Behind(String),
    /// It belongs to this campaign's open escalation.
    Escalated(String),
}

fn foundry(next_step: impl Into<String>) -> Place {
    Place::Held(Care::foundry(next_step))
}

fn owner(next_step: impl Into<String>) -> Place {
    Place::Held(Care::owner(next_step))
}

fn closed(reason: &str) -> Place {
    Place::Moot(Moot::Closed(reason.to_owned()))
}

fn close_command(item: &WorkItem) -> String {
    format!("foundry queue close {} --reason \"<why>\"", item.id)
}

fn is_dry_run(item: &WorkItem) -> bool {
    item.started_root.as_ref().is_some_and(|root| !root.throttle.permits_mutation())
}

/// Whether `item` waits for a decision about a dependency.
fn is_blocked_dependent(item: &WorkItem) -> bool {
    item.state == WorkItemState::NeedsDecision
        && item.started_at.is_none()
        && item.pending_root.is_some()
}

/// Whether the failed run `item` was of a kind that changes no repository and
/// starts no other work, so that its failure owes nobody anything.
///
/// Every other kind of run is asked about, one nobody has thought of included.
fn only_reads(item: &WorkItem) -> bool {
    item.state == WorkItemState::Failed
        && match item.root_type() {
            Some(
                EventType::ValidationRequested
                | EventType::DriftAssessmentRequested
                | EventType::DependencyReviewRequested
                | EventType::CommitDigestStarted
                | EventType::OpsDigestStarted
                | EventType::GreetingRequested,
            ) => true,
            // A scan that may also fix what it finds reserves the projects.
            Some(EventType::SupplyChainScanStarted) => item.reserved_projects.is_empty(),
            _ => false,
        }
}

/// What a workflow is called when a person reads about it.
fn run_name(item: &WorkItem) -> String {
    match item.root_type() {
        Some(EventType::VulnerabilityDetected | EventType::MainBranchAudited) => {
            "security fix".into()
        }
        Some(EventType::PipelineChecked) => "CI repair".into(),
        Some(EventType::ProjectRunStarted | EventType::ProjectMaintenanceRequested) => {
            "maintenance run".into()
        }
        Some(kind) => {
            let tag = kind.to_string();
            let tag = tag.trim_end_matches("_requested").trim_end_matches("_started");
            tag.replace('_', " ")
        }
        None => item.kind.tag().replace('_', " "),
    }
}

/// An obligation about `items` that has no chain of continuations behind it.
fn about(key: String, title: &str, items: &[&WorkItem], need: Need) -> Place {
    let ids: Vec<String> = items.iter().map(|item| item.id.clone()).collect();
    let newest = items.iter().max_by_key(|item| item.submitted_at);
    Place::Owed(Box::new(Obligation {
        key,
        project: items.first().map(|item| item.project.clone()).unwrap_or_default(),
        title: wording::brief(title, wording::TITLE_LIMIT),
        opened_at: items.iter().map(|item| item.submitted_at).min(),
        items: ids.iter().cloned().collect(),
        open: ids,
        continues: Vec::new(),
        busy: false,
        stopped: newest.map(|item| item.reason.clone()),
        ask_first: None,
        need,
    }))
}

/// Add what `new` covers to `known`, which is about the same thing.
fn merge(known: &mut Obligation, new: Obligation) {
    known.opened_at = known.opened_at.min(new.opened_at);
    known.items.extend(new.items);
    known.busy |= new.busy;
    for (into, from) in [
        (&mut known.open, new.open),
        (&mut known.continues, new.continues),
    ] {
        into.extend(from.into_iter().filter(|id| !into.contains(id)).collect::<Vec<_>>());
    }
}

/// Put `item` where `place` says.
fn settle_place(item: &WorkItem, place: Place, sensed: &mut Sensed) {
    let id = item.id.clone();
    match place {
        Place::Held(care) => {
            sensed.held.insert(id, care);
        }
        Place::Moot(moot) => {
            sensed.leftovers.insert(id, moot);
        }
        Place::Behind(other) => {
            sensed.behind.insert(id, other);
        }
        Place::Owed(owed) => {
            match sensed.obligations.iter_mut().find(|known| known.key == owed.key) {
                Some(known) => merge(known, *owed),
                None => sensed.obligations.push(*owed),
            }
        }
        Place::Escalated(name) => {
            let escalation = sensed.obligations.iter_mut().find(
                |owed| matches!(&owed.need, Need::Decide { campaign, .. } if *campaign == name),
            );
            if let Some(owed) = escalation {
                owed.items.insert(id);
            } else {
                sensed.held.insert(
                    id,
                    Care::owner(format!(
                        "The campaign {name} waits for a decision. Read it with \
                         `foundry campaign show {name}`."
                    )),
                );
            }
        }
    }
}

/// Items that wait only for each other can never start.
fn break_waiting_circles(sensed: &mut Sensed) {
    let circular: Vec<String> = sensed
        .behind
        .keys()
        .filter(|start| {
            let mut seen = BTreeSet::new();
            let mut at = *start;
            while let Some(next) = sensed.behind.get(at) {
                if !seen.insert(next) {
                    return true;
                }
                at = next;
            }
            false
        })
        .cloned()
        .collect();
    for id in circular {
        sensed.behind.remove(&id);
        let care = Care::owner(format!(
            "This and the work it waits for wait for each other. Run it anyway with \
             `foundry queue release {id}`."
        ));
        sensed.held.insert(id, care);
    }
}

impl Facts<'_> {
    /// Give every stopped item without an obligation its place.
    pub(super) fn place_the_rest(&self, chains: &[Vec<&WorkItem>], sensed: &mut Sensed) {
        let chain_of: BTreeMap<&str, &[&WorkItem]> = chains
            .iter()
            .flat_map(|chain| chain.iter().map(|item| (item.id.as_str(), chain.as_slice())))
            .collect();
        let placed: BTreeSet<String> = sensed
            .obligations
            .iter()
            .flat_map(|owed| owed.items.iter().cloned())
            .chain(sensed.leftovers.keys().cloned())
            .collect();
        for item in self.ledger.items.iter().filter(|item| {
            item.state.is_open() && !item.kept_by_campaign_cancel() && !placed.contains(&item.id)
        }) {
            let alone = [item];
            let chain = chain_of.get(item.id.as_str()).copied().unwrap_or(&alone);
            let place = self.permitted(item, self.place(item, chain));
            settle_place(item, place, sensed);
        }
        break_waiting_circles(sensed);
    }

    /// Why Foundry may not act on work in `project`, if it may not.
    fn forbids(&self, project: &str) -> Option<String> {
        if let Some(reason) = self.policy.forbids(project) {
            return Some(reason);
        }
        if project == SYSTEM {
            return None;
        }
        match self.registry.find_project(project) {
            None => Some(format!("{project} is not a registered project")),
            Some(entry) => entry
                .skip
                .as_ref()
                .map(|why| format!("{project} is skipped in the registry: {why}")),
        }
    }

    /// Hand `place` to the owner when it asks Foundry to act and it may not.
    fn permitted(&self, item: &WorkItem, place: Place) -> Place {
        let acts = match &place {
            Place::Owed(_) | Place::Moot(_) | Place::Escalated(_) => true,
            Place::Held(_) | Place::Behind(_) => false,
        };
        match self.forbids(&item.project).filter(|_| acts) {
            None => place,
            Some(why) => {
                let known = self.registry.find_project(&item.project).is_some();
                let resumable = known
                    && (item.state == WorkItemState::Preserved
                        || item.kind == WorkItemKind::FollowUp);
                let continued = if resumable {
                    format!("`foundry queue resume {}` or ", item.id)
                } else {
                    String::new()
                };
                owner(format!(
                    "{}. Settle this yourself with {continued}`{}`.",
                    wording::brief(&why, 200),
                    close_command(item)
                ))
            }
        }
    }

    /// Where `item` belongs. `chain` is the work it continues or is
    /// continued by, itself included.
    fn place(&self, item: &WorkItem, chain: &[&WorkItem]) -> Place {
        if self.ledger.overtaking_run(item).is_some() {
            return Place::Moot(Moot::Overtaken);
        }
        if is_dry_run(item) {
            return closed("A dry run changes nothing, so nothing is left to do.");
        }
        if is_blocked_dependent(item) {
            return self.place_dependent(item);
        }
        match item.kind {
            WorkItemKind::Task
            | WorkItemKind::FollowUp
            | WorkItemKind::CampaignCycle
            | WorkItemKind::MajorUpgrade => self.place_task(item, chain),
            WorkItemKind::Maintenance => self.place_maintenance(item),
            WorkItemKind::Workflow => self.place_workflow(item),
            WorkItemKind::Release | WorkItemKind::Remediation => self.ask_about_run(item),
        }
    }

    /// An item the scheduler stopped because something it waits for did not land.
    fn place_dependent(&self, item: &WorkItem) -> Place {
        let stuck: Vec<_> = item
            .depends_on
            .iter()
            .filter_map(|id| match self.ledger.find(id) {
                Some(ahead)
                    if ahead.state == WorkItemState::Landed
                        || ahead.state.is_waiting()
                        || ahead.is_running() =>
                {
                    None
                }
                Some(ahead) if ahead.state.is_open() && !ahead.kept_by_campaign_cancel() => {
                    Some(Some(ahead))
                }
                _ => Some(None),
            })
            .collect();
        if stuck.is_empty() && !item.depends_on.is_empty() {
            return foundry("What this waits for is under way again. The scheduler queues it.");
        }
        if let Some(Some(ahead)) = stuck.first()
            && stuck.iter().all(Option::is_some)
        {
            return Place::Behind(ahead.id.clone());
        }
        let headline = wording::headline(original_objective(&item.objective));
        about(
            format!("release:{}", item.id),
            &format!("Work in {} waits for something that will not land: {headline}", item.project),
            &[item],
            Need::Ask(Ask {
                question: format!(
                    "Should Foundry run this work in {} without what it waits for?",
                    item.project
                ),
                why: format!("{headline}. {}", item.reason),
                close: "Close this work without running it.".into(),
                act: Some(Act::Release {
                    item: item.id.clone(),
                }),
            }),
        )
    }

    pub(super) fn is_recent(&self, item: &WorkItem) -> bool {
        item.settled_at.is_some_and(|at| self.is_fresh(at))
    }

    /// Whether `at` is so recent that the next step may still be on its way.
    pub(super) fn is_fresh(&self, at: UtcDateTime) -> bool {
        at > self.now - SignedDuration::from_secs(GRACE_SECS)
    }

    fn place_task(&self, item: &WorkItem, chain: &[&WorkItem]) -> Place {
        if is_staged(item) {
            return if self.is_recent(item) {
                foundry("Foundry is still admitting this.")
            } else {
                closed("It was never admitted, so no work was done.")
            };
        }
        if self.is_steered(chain) {
            return self.place_steered(item, chain);
        }
        if self.answered_run(chain).is_some() && chain.iter().copied().any(is_executive_work) {
            return foundry(format!(
                "Another repair landed. The next maintenance run of {} confirms it.",
                item.project
            ));
        }
        let ask_first = match item.kind {
            WorkItemKind::CampaignCycle if item.state != WorkItemState::Preserved => {
                return closed("Its campaign has ended.");
            }
            WorkItemKind::CampaignCycle => {
                Some("Its campaign has ended and this work was not part of it.".to_owned())
            }
            WorkItemKind::MajorUpgrade => match self.place_upgrade(item) {
                Ok(place) => return place,
                Err(why) => Some(why),
            },
            _ if item.state == WorkItemState::NeedsDecision
                && item.kind == WorkItemKind::Task
                && !is_executive_work(item) =>
            {
                Some(item.reason.clone())
            }
            _ => None,
        };
        match chain_obligation(chain, &[item]) {
            Some(owed) => Place::Owed(Box::new(Obligation { ask_first, ..owed })),
            None => self.ask_about_run(item),
        }
    }

    /// Where a major upgrade belongs, or why the nightly will not take it up.
    fn place_upgrade(&self, item: &WorkItem) -> Result<Place, String> {
        let wanted = majors::parse_objective(original_objective(&item.objective));
        let since = |later: &&WorkItem| later.submitted_at > item.submitted_at;
        if wanted.is_some()
            && self.ledger.items.iter().filter(since).any(|later| {
                later.state == WorkItemState::Landed
                    && later.project == item.project
                    && majors::parse_objective(original_objective(&later.objective)) == wanted
            })
        {
            return Ok(closed("A later task landed this upgrade."));
        }
        let entry = self.registry.find_project(&item.project);
        if entry.is_none_or(|entry| entry.update_policy != Some(UpdatePolicy::Major)) {
            return Err("The project's update policy does not let the nightly take up major \
                        upgrades."
                .into());
        }
        if !self.nightly_runs(&item.project) {
            return Err("No nightly run is scheduled that would take this upgrade up.".into());
        }
        let passed = self
            .finished_runs(&item.project)
            .into_iter()
            .filter(|run| run.ran_well() && Some(run.submitted_at) > item.settled_at)
            .count();
        if passed >= UNEXPLAINED_RUNS {
            return Err(format!("{passed} nightly runs have passed without taking it up again."));
        }
        Ok(foundry(
            "The nightly majors lane takes this upgrade up again while it is wanted.",
        ))
    }

    fn nightly(&self) -> Option<&SentinelEntry> {
        self.sentinel(&EventType::MaintenanceCycleStarted, SYSTEM)
    }

    /// The enabled sentinel that emits `event` for `project` for real.
    fn sentinel(&self, event: &EventType, project: &str) -> Option<&SentinelEntry> {
        self.sentinels.sentinels.iter().find(|entry| {
            entry.enabled
                && entry.emit.event_type == *event
                && entry.emit.project == project
                && entry.emit.throttle.permits_mutation()
        })
    }

    /// Whether the nightly will run `project` without being asked.
    fn nightly_runs(&self, project: &str) -> bool {
        self.nightly().is_some()
            && self.registry.find_project(project).is_some_and(|entry| entry.skip.is_none())
    }

    fn place_maintenance(&self, item: &WorkItem) -> Place {
        let project = &item.project;
        let active = self.ledger.items.iter().any(|other| {
            other.kind == WorkItemKind::Maintenance && other.project == *project && is_active(other)
        });
        if active {
            return foundry(format!("Maintenance of {project} is queued or running."));
        }
        if !self.nightly_runs(project) {
            return self.ask_about_run(item);
        }
        let runs = self.finished_runs(project);
        let good = runs
            .iter()
            .filter(|run| run.ran_well() && run.submitted_at > item.submitted_at)
            .count();
        if good > 0 {
            // Only an open security finding outlives a good run.
            let audits = self.registry.find_project(project).is_some_and(|p| p.actions.audit);
            return if audits && good < UNEXPLAINED_RUNS {
                foundry(format!(
                    "A later run passed without a clean security audit. The next nightly run \
                     with one closes this. After {UNEXPLAINED_RUNS} without one it comes to you."
                ))
            } else {
                self.ask_about_run(item)
            };
        }
        let maintains = self.registry.find_project(project).is_some_and(|p| p.actions.maintain);
        let newest = runs.first().copied().unwrap_or(item);
        let repaired = self.ledger.items.iter().any(|other| {
            is_executive_work(other)
                && other.project == *project
                && other.kind == WorkItemKind::Task
                && other.state == WorkItemState::Landed
                && other.settled_at >= newest.settled_at
        });
        if repaired {
            return foundry("A repair landed. The next nightly run confirms it.");
        }
        let recurring = self.failed_in_a_row(item) >= UNEXPLAINED_RUNS;
        match self.runs.get(&newest.id) {
            None => foundry("Foundry reads why this run failed once its record is stored."),
            Some(RunFailure::WithoutMaintenance(_)) if maintains && !recurring => foundry(format!(
                "The next nightly run maintains {project} first, so it can repair this itself."
            )),
            Some(RunFailure::NoGate) if self.is_fleet_failure(newest) => foundry(
                "Several projects failed that night for one reason. The next nightly run tries \
                 again.",
            ),
            Some(RunFailure::NoGate) if !recurring => foundry(format!(
                "No quality gate failed. The next nightly run tries again. Foundry stops \
                 waiting after {UNEXPLAINED_RUNS} failures in a row."
            )),
            // The executive repairs these wherever it may act.
            Some(_) => self.ask_about_run(item),
        }
    }

    fn place_workflow(&self, item: &WorkItem) -> Place {
        let Some(root) = item.started_root.as_ref().or(item.pending_root.as_ref()) else {
            return self.ask_about_run(item);
        };
        let kind = &root.event_type;
        let again = match kind {
            EventType::CampaignAdvanceRequested | EventType::InitiativeAdvanceRequested => {
                return self.place_steered(item, &[item]);
            }
            EventType::ValidationRequested if self.nightly_runs(&item.project) => {
                Some(format!("The next nightly run checks {} again.", item.project))
            }
            EventType::MaintenanceSummaryRequested
                if item.project == SYSTEM && self.nightly().is_some() =>
            {
                Some("The next nightly run writes its own summary.".to_owned())
            }
            _ => self
                .sentinel(kind, &item.project)
                .map(|entry| format!("The next scheduled {} run does this again.", entry.name)),
        };
        match again {
            Some(again) if self.failed_in_a_row(item) < UNEXPLAINED_RUNS => foundry(format!(
                "{again} A good run closes this. After {UNEXPLAINED_RUNS} failures in a row it \
                 comes to you."
            )),
            None if only_reads(item) => {
                // Whoever started it sees the failure first.
                if self.is_recent(item) && self.forbids(&item.project).is_none() {
                    foundry("It only reads, so there is nothing to repair. Foundry closes it soon.")
                } else {
                    closed(
                        "It only reads, so its failure left nothing to repair. Run it again when \
                         you need it.",
                    )
                }
            }
            _ => self.ask_about_run(item),
        }
    }

    /// How many runs like `item` have failed since the last good one, or since
    /// the owner last closed one. Failures Foundry closed itself still count.
    fn failed_in_a_row(&self, item: &WorkItem) -> usize {
        let mut runs: Vec<&WorkItem> = self
            .ledger
            .items
            .iter()
            .filter(|run| run.project == item.project && !is_dry_run(run))
            .filter(|run| {
                let same = run.kind == item.kind
                    && (item.kind == WorkItemKind::Maintenance
                        || run.root_type() == item.root_type());
                // The nightly checks what a validation checks.
                let nightly = run.kind == WorkItemKind::Maintenance
                    && run.ran_well()
                    && item.root_type() == Some(&EventType::ValidationRequested);
                same || nightly
            })
            .collect();
        runs.sort_by_key(|run| std::cmp::Reverse((run.submitted_at, &run.id)));
        let mut failed = 0;
        for run in runs {
            let closed = run
                .operator_action
                .as_ref()
                .filter(|action| action.previous_state == WorkItemState::Failed);
            match (run.state, closed) {
                (WorkItemState::Failed, _) => failed += 1,
                (WorkItemState::Cancelled, Some(by)) if by.origin == EXECUTIVE_AUTHORITY => {
                    failed += 1;
                }
                (WorkItemState::Landed, _) | (WorkItemState::Cancelled, Some(_)) => break,
                _ => {}
            }
        }
        failed
    }

    /// Work that belongs to a campaign or an initiative.
    fn place_steered(&self, item: &WorkItem, chain: &[&WorkItem]) -> Place {
        let campaign = chain
            .iter()
            .filter_map(|item| item.campaign_name())
            .filter_map(|name| self.campaigns.find(name))
            .find(|campaign| !campaign.status.is_terminal());
        let named = |item: &&WorkItem| {
            let root = item.started_root.as_ref().or(item.pending_root.as_ref());
            root.and_then(|root| root.payload_str("initiative").map(str::to_owned))
                .or_else(|| {
                    item.source
                        .as_ref()
                        .filter(|source| source.kind == WorkSourceKind::Initiative)
                        .map(|source| source.reference.clone())
                })
        };
        let initiative = campaign
            .and_then(|campaign| campaign.initiative.clone())
            .or_else(|| chain.iter().find_map(named))
            .and_then(|name| self.campaigns.find_initiative(&name))
            .filter(|initiative| !initiative.status.is_terminal());
        match (campaign, initiative) {
            (Some(campaign), initiative) => self.place_campaign(item, campaign, initiative),
            (None, Some(initiative)) => self.place_initiative(initiative, None),
            (None, None) => closed("The campaign or initiative it belongs to has ended."),
        }
    }

    fn place_campaign(
        &self,
        item: &WorkItem,
        campaign: &Campaign,
        initiative: Option<&Initiative>,
    ) -> Place {
        let name = &campaign.name;
        let advance = |busy| {
            let mut place = about(
                advance_key(name),
                &format!("The campaign {name} has stopped"),
                &[item],
                Need::Advance {
                    campaign: name.clone(),
                },
            );
            if let Place::Owed(owed) = &mut place {
                owed.busy = busy;
            }
            place
        };
        if let Some(mut owed) = self.recovery_obligation(campaign) {
            owed.items.insert(item.id.clone());
            owed.open.push(item.id.clone());
            return Place::Owed(Box::new(owed));
        }
        if self.is_moving(name) {
            return if self.forbids(&item.project).is_none() && initiative.is_none() {
                advance(true)
            } else {
                foundry(format!("The campaign {name} is working on this."))
            };
        }
        if self.awaits_trunk_ci(campaign) {
            return foundry(format!(
                "The campaign {name} continues once CI on the main branch has finished."
            ));
        }
        if let Some(initiative) = initiative {
            return self.place_initiative(initiative, Some(campaign));
        }
        if campaign.status == CampaignStatus::Escalated {
            return Place::Escalated(name.clone());
        }
        if campaign.status == CampaignStatus::Paused {
            return owner(format!(
                "The campaign {name} is paused. Continue it with `foundry campaign resume \
                 {name}`."
            ));
        }
        // Only where Foundry may not act. Elsewhere it is the recovery's own obligation.
        if campaign.recovery.as_ref().is_some_and(RecoveryState::is_pending) {
            return owner(format!(
                "The campaign {name} waits for something outside its project. Read it with \
                 `foundry campaign show {name}`."
            ));
        }
        // Nothing but the executive follows up its own failed advance.
        if self.is_recent(item) && !is_own_advance(item) {
            return foundry(format!("The campaign {name} is about to continue."));
        }
        advance(false)
    }

    fn place_initiative(&self, initiative: &Initiative, member: Option<&Campaign>) -> Place {
        let name = &initiative.name;
        if let Some(steer) = initiative_ops::steering_work_in_flight(name, self.ledger, &[]) {
            return foundry(format!(
                "Steering of the initiative {name} is {}. It decides what happens next.",
                steer.state
            ));
        }
        if initiative.recovery.as_ref().is_some_and(RecoveryState::is_pending) {
            return owner(format!(
                "The initiative {name} waits for something outside its projects. Read it with \
                 `foundry initiative show {name}`."
            ));
        }
        let mut questions = initiative.open_questions.iter().chain(&initiative.deferred_questions);
        let asked = questions.find(|question| {
            member.is_none_or(|member| {
                question.members.is_empty() || question.members.contains(&member.name)
            })
        });
        if let Some(asked) = asked {
            return owner(format!(
                "The initiative {name} asks: {} Answer it with `foundry initiative show {name}`.",
                wording::brief(&asked.question, 200)
            ));
        }
        if initiative.completion_proposal.is_some() {
            return owner(format!(
                "The initiative {name} waits for you to confirm that it is finished. Read it \
                 with `foundry initiative show {name}`."
            ));
        }
        let hold = member
            .and_then(|member| initiative.holds.iter().find(|hold| hold.member == member.name));
        if let (Some(hold), Some(member)) = (hold, member) {
            return if hold.until.is_empty() || hold.owner {
                owner(format!(
                    "The initiative {name} holds {0}. Continue it with `foundry initiative \
                     advance {name} --member {0}`.",
                    member.name
                ))
            } else {
                foundry(format!(
                    "The initiative {name} holds {} until {} is proven.",
                    member.name,
                    hold.until.join(", ")
                ))
            };
        }
        if let Some(member) = member.filter(|member| member.status == CampaignStatus::Paused) {
            return owner(format!(
                "The campaign {0} is paused. Continue it with `foundry campaign resume {0}`.",
                member.name
            ));
        }
        let working = initiative.steering_enabled
            && initiative.members.iter().any(|member| {
                campaign_ops::find_campaign_work_in_flight(&member.name, self.ledger, &[]).is_some()
            });
        if working {
            return foundry(format!(
                "The initiative {name} decides about this when its current work ends."
            ));
        }
        owner(format!(
            "The initiative {name} has stopped. Continue it with `foundry initiative advance \
             {name}`."
        ))
    }

    /// Nothing in Foundry settles this kind of failure, so the owner decides.
    /// Failures of the same run in the same project share one question.
    fn ask_about_run(&self, item: &WorkItem) -> Place {
        let run = run_name(item);
        let project = &item.project;
        let place = if project == SYSTEM {
            "on this host".to_owned()
        } else {
            format!("in {project}")
        };
        let subject =
            item.root_type().map_or_else(|| item.kind.tag().to_owned(), ToString::to_string);
        let same: Vec<&WorkItem> = self
            .ledger
            .items
            .iter()
            .filter(|other| {
                other.state.is_open()
                    && other.kind == item.kind
                    && other.project == *project
                    && other.root_type() == item.root_type()
            })
            .collect();
        let newest = same.iter().copied().max_by_key(|other| other.submitted_at).unwrap_or(item);
        let count = if same.len() > 1 {
            format!("It has failed {} times. The last time: ", same.len())
        } else {
            String::new()
        };
        about(
            format!("run:{project}:{subject}"),
            &format!("A {run} failed {place}"),
            &[item],
            Need::Ask(Ask {
                question: format!("Should Foundry start the {run} {place} again?"),
                why: format!("{count}{}", newest.reason),
                close: "Close the failed work and do nothing more.".into(),
                act: newest.started_root.is_some().then(|| Act::Repeat {
                    item: newest.id.clone(),
                    name: run,
                }),
            }),
        )
    }
}
