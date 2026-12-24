//! Settle the obligations Foundry senses: repair them, or ask the owner.
use super::{
    FoundryService,
    maintenance::{RunFailure, run_failure},
    obligations::{Facts, GUIDANCE, Need, Obligation, Sensed, is_active, is_executive_work},
    policy::ExecutivePolicy,
    store::{Answer, Record},
    wording,
};
use crate::proto::{ExecutiveInvestigation, ExecutiveQuestion};
use crate::service::{
    executive_actions::{self, TaskRequest},
    work_item_ops::{self, DirectedResume, ResumeSource, ScheduleHints},
};
use foundry_sdk::{
    campaign::{CampaignStore, EXECUTIVE_AUTHORITY, escalation::resolve_open_escalations},
    time::{SignedDuration, UtcDateTime},
    work_item::{WorkItem, WorkItemKind, WorkItemState, WorkItemStore},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use tonic::Status;

/// Repairs of one obligation before the owner is asked, and again after each
/// time the owner asks for another try.
const ATTEMPTS: usize = 2;
/// Who the ledger names for work the owner asked for by answering a question.
pub(super) const OWNER_ANSWER: &str = "Owner answer to Foundry executive";

/// How long a settled run may lack its trace before it counts as lost.
const TRACE_GRACE_SECS: i64 = 600;

/// What the executive has done about one standing obligation.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Standing {
    /// The obligation this record is about.
    pub key: String,
    /// When the escalation behind a decision was raised.
    pub escalated_at: Option<UtcDateTime>,
    pub attempts: Vec<Attempt>,
    /// How many attempts may be made in all, once the owner has said so.
    pub allowed: Option<usize>,
    /// What the owner added to the next attempt.
    pub guidance: String,
    /// A decision written down before it is recorded on its campaign.
    pub decision: Option<Decided>,
}

/// One repair, reserved here before its work item exists.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Attempt {
    pub trace: String,
    pub item: Option<String>,
    /// Why it could not be started at all.
    pub error: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Decided {
    pub campaign: String,
    pub escalated_at: Option<UtcDateTime>,
    pub decision: String,
    pub outcome: String,
}

/// The stores as one pass read them, and what they owe.
pub(super) struct Survey {
    pub ledger: WorkItemStore,
    pub campaigns: CampaignStore,
    pub sensed: Sensed,
}

fn internal(error: impl std::fmt::Display) -> Status {
    Status::internal(error.to_string())
}

/// Whether trying the same thing again later can succeed.
pub(super) fn is_transient(status: &Status) -> bool {
    matches!(
        status.code(),
        tonic::Code::Unavailable
            | tonic::Code::DeadlineExceeded
            | tonic::Code::Aborted
            | tonic::Code::Internal
    )
}

/// The newest failed maintenance runs of each project, which say whether its
/// maintenance needs a repair.
fn runs_to_explain(ledger: &WorkItemStore) -> Vec<&WorkItem> {
    let mut failed: BTreeMap<&str, Vec<&WorkItem>> = BTreeMap::new();
    for item in ledger.items.iter().filter(|item| {
        item.kind == WorkItemKind::Maintenance && item.state == WorkItemState::Failed
    }) {
        failed.entry(item.project.as_str()).or_default().push(item);
    }
    failed
        .into_values()
        .flat_map(|mut runs| {
            runs.sort_by_key(|run| std::cmp::Reverse(run.submitted_at));
            runs.into_iter().take(3)
        })
        .collect()
}

fn guidance(obligation: &Obligation, owner: &str) -> String {
    let mut text = String::new();
    if let Some(reason) = &obligation.stopped {
        let _ = write!(
            text,
            "Earlier work on this stopped with this recorded reason:\n{}\n\
             Resolve that blocker yourself where you can. Report it as blocked only when it needs \
             something outside this repository.",
            wording::clip(reason, 3000)
        );
    }
    if !owner.is_empty() {
        let _ = write!(text, "\nThe owner added: {owner}");
    }
    if text.is_empty() {
        text
    } else {
        format!("{GUIDANCE}{}", text.trim_start())
    }
}

/// The objective of a repair that starts from trunk.
fn objective(obligation: &Obligation) -> Option<String> {
    let project = &obligation.project;
    match &obligation.need {
        Need::Restart { objective } => Some(objective.clone()),
        Need::Gates { gates, .. } => {
            let mut text = format!(
                "Make every required quality gate of {project} pass.\n\n\
                 Nightly maintenance of {project} failed because these required gates failed:"
            );
            for gate in gates {
                let _ = write!(text, "\n\nGATE: {}\nOUTPUT:\n{}", gate.command, gate.output.trim());
            }
            text.push_str(
                "\n\nMake the smallest change that makes every required gate pass. FORBIDDEN \
                 MOVES: weakening, skipping or reconfiguring any gate. If the cause is a fault of \
                 this host, such as a missing tool or an expired login, report it as blocked \
                 instead of working around it.",
            );
            Some(text)
        }
        Need::Unexplained { reason, .. } => Some(format!(
            "Find out why nightly maintenance of {project} keeps failing, and fix it if the cause \
             is in this repository.\n\nThe recorded reason of the last run:\n{reason}\n\nNo quality \
             gate reported a failure. FORBIDDEN MOVES: weakening, skipping or reconfiguring any \
             gate. If the cause is a fault of this host, such as an expired login or the network, \
             report it as blocked instead of working around it."
        )),
        Need::Resume { .. } | Need::NextRun | Need::Decide { .. } => None,
    }
}

fn repair_question(obligation: &Obligation, why: &str) -> ExecutiveQuestion {
    let project = &obligation.project;
    let maintenance = matches!(obligation.need, Need::Gates { .. } | Need::Unexplained { .. });
    let (text, close) = if maintenance {
        (
            format!("Should Foundry keep trying to repair {project}?"),
            "Close the failed runs and stop trying. A later failed night starts this again.",
        )
    } else {
        (
            format!("Should Foundry keep trying to finish this work in {project}?"),
            "Close the unfinished work and stop trying.",
        )
    };
    ExecutiveQuestion {
        text,
        background: wording::brief(why, 600),
        options: vec![
            wording::option(
                "retry",
                "Try again",
                "Start another repair, with anything you add as guidance.",
                true,
            ),
            wording::option("close", "Leave it", close, false),
        ],
    }
}

fn outcome_of_landing(record: &Record, ledger: &WorkItemStore) -> Option<String> {
    let landed = record.standing.attempts.iter().any(|attempt| {
        attempt
            .item
            .as_deref()
            .and_then(|id| ledger.find(id))
            .is_some_and(|item| item.state == WorkItemState::Landed)
    });
    landed.then(|| {
        if record.standing.key.starts_with("maintenance:") {
            format!("Repaired what made maintenance fail in {}.", record.view.project)
        } else {
            format!("Finished the work in {} and landed it.", record.view.project)
        }
    })
}

/// Whether `record` is about `obligation`, by name or through a repair.
pub(super) fn concerns(record: &Record, obligation: &Obligation) -> bool {
    record.is_standing()
        && (record.standing.key == obligation.key
            || record.standing.attempts.iter().any(|attempt| {
                attempt.item.as_ref().is_some_and(|id| obligation.items.contains(id))
            }))
}

/// Bring the journal's standing records in line with `survey`. Returns the
/// record of each obligation, in obligation order.
fn match_records(
    records: &mut Vec<Record>,
    survey: &Survey,
) -> (Vec<Option<String>>, HashSet<String>) {
    let mut changed = HashSet::new();
    let mut used: BTreeSet<usize> = BTreeSet::new();
    let mut matched = Vec::new();
    for obligation in &survey.sensed.obligations {
        let found = records
            .iter()
            .position(|record| record.is_standing() && record.standing.key == obligation.key)
            .or_else(|| records.iter().position(|record| concerns(record, obligation)))
            .filter(|at| !used.contains(at));
        let at = match found {
            Some(at) => {
                let record = &mut records[at];
                if record.view.state == "completed" {
                    record.update("queued", "This needs work again.".into());
                    changed.insert(record.view.id.clone());
                }
                at
            }
            // Someone else is already on it.
            None if obligation.busy => {
                matched.push(None);
                continue;
            }
            None => {
                let (decision, escalated_at) = match &obligation.need {
                    Need::Decide {
                        campaign,
                        escalated_at,
                    } => (Some(campaign.clone()), *escalated_at),
                    _ => (None, None),
                };
                let mut record = Record::queued(ExecutiveInvestigation {
                    id: executive_actions::identity(
                        b"foundry.executive.obligation/v1",
                        obligation.key.as_bytes(),
                    )
                    .to_string(),
                    project: obligation.project.clone(),
                    authority: "investigate".into(),
                    origin: "standing".into(),
                    kind: if decision.is_some() {
                        "decision"
                    } else {
                        "repair"
                    }
                    .into(),
                    title: wording::plain(&obligation.title),
                    campaign: decision.unwrap_or_default(),
                    ..Default::default()
                });
                record.standing.key.clone_from(&obligation.key);
                record.standing.escalated_at = escalated_at;
                changed.insert(record.view.id.clone());
                records.push(record);
                records.len() - 1
            }
        };
        used.insert(at);
        matched.push(Some(records[at].view.id.clone()));
    }
    for (at, record) in records.iter_mut().enumerate() {
        let settled = record.is_standing()
            && !used.contains(&at)
            && record.view.state != "completed"
            && record.answer.is_none()
            && record.standing.decision.is_none();
        if settled {
            let outcome = outcome_of_landing(record, &survey.ledger);
            record.complete("Nothing is left to do here.", outcome);
            changed.insert(record.view.id.clone());
        }
        // Earlier versions investigated escalations from the ops digest.
        let superseded = record.is_untouched_observation()
            && record.view.state != "completed"
            && ["campaign_escalated", "campaign_completed"].iter().any(|kind| {
                record
                    .view
                    .instruction
                    .starts_with(&format!("Investigate the {kind} observation."))
            });
        if superseded {
            record.complete("Foundry now follows the campaign itself.", None);
            changed.insert(record.view.id.clone());
        }
    }
    (matched, changed)
}

impl FoundryService {
    /// Read the stores and sense what they owe under `policy`.
    pub(super) async fn survey(&self, policy: &ExecutivePolicy) -> Result<Survey, Status> {
        let known = self.executive.run_failures.lock().await.clone();
        let (ledger_path, campaigns_path, events_dir) = (
            self.work_items_path.clone(),
            self.campaigns_path.clone(),
            self.events_dir.clone(),
        );
        let traces = self.ctx.trace_store.clone();
        let registry = self
            .ctx
            .registry
            .read()
            .map_err(|_| internal("registry lock poisoned"))?
            .clone();
        let policy = policy.clone();
        let recent = UtcDateTime::now() - SignedDuration::from_secs(TRACE_GRACE_SECS);
        let (survey, runs) = tokio::task::spawn_blocking(move || {
            let ledger = work_item_ops::load_store(&ledger_path)?;
            let mut campaigns = CampaignStore::load(&campaigns_path).map_err(internal)?;
            resolve_open_escalations(&mut campaigns.campaigns, &events_dir).map_err(internal)?;
            let mut runs = BTreeMap::new();
            for run in runs_to_explain(&ledger) {
                let failure = known.get(&run.id).cloned().or_else(|| {
                    let root = run.started_root.as_ref()?;
                    traces.get(&root.id).map(|trace| run_failure(&trace))
                });
                // The trace is stored just after the run settles.
                let settling = run.settled_at.is_some_and(|at| at > recent);
                if let Some(failure) = failure.or((!settling).then_some(RunFailure::NoGate)) {
                    runs.insert(run.id.clone(), failure);
                }
            }
            let sensed = Facts {
                ledger: &ledger,
                campaigns: &campaigns,
                registry: &registry,
                policy: &policy,
                runs: &runs,
            }
            .sense();
            Ok::<_, Status>((
                Survey {
                    ledger,
                    campaigns,
                    sensed,
                },
                runs,
            ))
        })
        .await
        .map_err(internal)??;
        *self.executive.run_failures.lock().await = runs;
        Ok(survey)
    }

    /// Open, reopen and complete standing records. Returns the record id of
    /// each obligation, or none where someone else is already at work.
    pub(super) async fn follow_obligations(
        &self,
        survey: &Survey,
    ) -> Result<Vec<Option<String>>, Status> {
        let (matched, changed) = self
            .executive
            .edit(|records| {
                let (matched, changed) = match_records(records, survey);
                let views: Vec<_> = records
                    .iter()
                    .filter(|record| changed.contains(&record.view.id))
                    .map(|record| record.view.clone())
                    .collect();
                let dirty = !views.is_empty();
                Ok(((matched, views), dirty))
            })
            .await?;
        for view in &changed {
            self.announce_executive(view);
        }
        for id in &survey.sensed.leftovers {
            let closed = self
                .close_open_item(id, "A later maintenance run passed.", EXECUTIVE_AUTHORITY)
                .await;
            if let Err(error) = closed {
                // Best-effort: the item stays open and the next pass tries
                // again; the obligations must not wait for it.
                tracing::warn!(item_id = %id, %error, "could not close a repair maintenance no longer needs");
            }
        }
        Ok(matched)
    }

    async fn close_open_item(&self, id: &str, reason: &str, origin: &str) -> Result<(), Status> {
        work_item_ops::cancel_item(
            &self.work_items_path,
            &self.campaigns_path,
            &self.ctx,
            id.to_owned(),
            reason.to_owned(),
            origin.to_owned(),
            true,
        )
        .await
        .map(|_| ())
    }

    /// Take one repair a step further. `active` counts the executive's repairs
    /// that wait or run.
    pub(super) async fn repair(
        &self,
        record: &mut Record,
        obligation: &Obligation,
        survey: &Survey,
        policy: &ExecutivePolicy,
        active: &mut usize,
    ) -> Result<(), Status> {
        for attempt in record.standing.attempts.iter_mut().filter(|a| a.item.is_none()) {
            // The daemon may have stopped between the admission and this note.
            attempt.item = survey
                .ledger
                .items
                .iter()
                .find(|item| {
                    item.trace_id.as_ref() == Some(&attempt.trace)
                        && !work_item_ops::is_staged(item)
                })
                .map(|item| item.id.clone());
        }
        let repair = record.standing.attempts.last().and_then(|attempt| attempt.item.clone());
        if let Some(shown) = repair.or_else(|| obligation.open.last().cloned()) {
            record.view.work_item_id = shown;
        }
        if obligation.busy {
            record.update("waiting", "Work on this is queued or running.".into());
            return self.persist_executive(record).await;
        }
        if matches!(obligation.need, Need::NextRun) {
            record.update("waiting", "Waiting for the next maintenance run.".into());
            return self.persist_executive(record).await;
        }
        if record.view.state == "needs_attention" {
            return Ok(());
        }
        let reserved = record
            .standing
            .attempts
            .last()
            .is_some_and(|attempt| attempt.item.is_none() && attempt.error.is_none());
        if !reserved {
            if let Some(why) = why_ask(&record.standing, obligation, &survey.ledger) {
                record.ask(repair_question(obligation, &why));
                return self.persist_executive(record).await;
            }
            if *active >= policy.max_active_repairs {
                record.update("queued", "Waiting for another repair to finish.".into());
                return self.persist_executive(record).await;
            }
            let number = record.standing.attempts.len() + 1;
            let trace = executive_actions::identity(
                b"foundry.executive.repair/v1",
                format!("{}#{number}", record.view.id).as_bytes(),
            );
            record.standing.attempts.push(Attempt {
                trace: trace.simple().to_string(),
                ..Attempt::default()
            });
            record.update("investigating", format!("Starting repair {number}."));
            self.persist_executive(record).await?;
        }
        *active += 1;
        let started = self.start_repair(record, obligation).await;
        let Some(attempt) = record.standing.attempts.last_mut() else {
            return Err(internal("the reserved repair disappeared"));
        };
        match started {
            Ok(item) => {
                record.view.work_item_id.clone_from(&item);
                attempt.item = Some(item);
                record.standing.guidance.clear();
                record.settle_retries();
                record.update("waiting", "A repair is queued.".into());
            }
            Err(error) if is_transient(&error) => return Err(error),
            Err(error) => {
                attempt.error = Some(error.message().to_owned());
                record
                    .update("queued", format!("The repair could not start: {}.", error.message()));
            }
        }
        self.persist_executive(record).await
    }

    async fn start_repair(
        &self,
        record: &Record,
        obligation: &Obligation,
    ) -> Result<String, Status> {
        let trace = record
            .standing
            .attempts
            .last()
            .map(|attempt| attempt.trace.clone())
            .ok_or_else(|| internal("no repair is reserved"))?;
        let guidance = guidance(obligation, &record.standing.guidance);
        if let Need::Resume { item } = &obligation.need {
            let directed = DirectedResume {
                origin: EXECUTIVE_AUTHORITY.into(),
                trace,
                guidance,
                continues: obligation.continues.clone(),
            };
            return self.resume_directed(item, directed).await;
        }
        let objective =
            objective(obligation).ok_or_else(|| internal("this obligation has no repair"))?;
        let parent = match &obligation.need {
            Need::Gates { run, .. } | Need::Unexplained { run, .. } => Some(run.clone()),
            _ => obligation.continues.last().cloned(),
        };
        self.queue_repair_task(TaskRequest {
            trace,
            project: obligation.project.clone(),
            objective: format!("{objective}{guidance}"),
            origin: EXECUTIVE_AUTHORITY.into(),
            provider: None,
            continues: obligation.continues.clone(),
            parent,
        })
        .await
    }

    pub(super) async fn queue_repair_task(&self, request: TaskRequest) -> Result<String, Status> {
        let ledger = self.work_items_path.clone();
        self.campaign_operation(move |_, ctx| executive_actions::queue_task(&ledger, ctx, &request))
            .await
    }

    pub(super) async fn resume_directed(
        &self,
        item: &str,
        directed: DirectedResume,
    ) -> Result<String, Status> {
        let child = work_item_ops::admit_resume_with_campaigns(
            &self.work_items_path,
            &self.campaigns_path,
            &self.ctx,
            &self.pacing,
            item.to_owned(),
            ResumeSource::Directed(directed),
            ScheduleHints::default(),
        )
        .await?;
        // The admission is announced before the save that queues the child.
        self.pacing_wake.notify_one();
        Ok(child.id)
    }

    /// Carry out the owner's answer to a repair question.
    pub(super) async fn answer_repair(
        &self,
        record: &mut Record,
        answer: &Answer,
        obligation: Option<&Obligation>,
    ) -> Result<(), Status> {
        let Some(obligation) = obligation else {
            record.complete("This was settled before the answer was carried out.", None);
            return Ok(());
        };
        if answer.option_id == "close" {
            let reason = if answer.text.trim().is_empty() {
                "The owner chose to stop trying."
            } else {
                &answer.text
            };
            for id in &obligation.open {
                self.close_open_item(id, reason, OWNER_ANSWER).await?;
            }
            record.complete(
                "Closed as you asked.",
                Some(format!(
                    "Closed the unfinished work in {} as you asked.",
                    record.view.project
                )),
            );
            return Ok(());
        }
        record.standing.allowed = Some(record.standing.attempts.len() + ATTEMPTS);
        record.standing.guidance.clone_from(&answer.text);
        Ok(())
    }
}

/// How many of the executive's repairs wait or run. A repair an operator
/// holds uses no place.
pub(super) fn active_repairs(ledger: &WorkItemStore) -> usize {
    ledger
        .items
        .iter()
        .filter(|item| {
            is_executive_work(item) && is_active(item) && item.state != WorkItemState::Held
        })
        .count()
}

/// Why the owner is asked instead of starting another repair.
fn why_ask(standing: &Standing, obligation: &Obligation, ledger: &WorkItemStore) -> Option<String> {
    let last = standing.attempts.last();
    // The owner has just asked for another try.
    if standing.allowed == Some(standing.attempts.len() + ATTEMPTS) {
        return None;
    }
    if let Some(item) = last.and_then(|a| a.item.as_deref()).and_then(|id| ledger.find(id))
        && item.state == WorkItemState::Cancelled
    {
        return Some(format!("The last repair was stopped by hand: {}", item.reason));
    }
    if let Need::Unexplained { reason, .. } = &obligation.need
        && standing.allowed.is_none()
        && last.is_none()
    {
        return Some(format!(
            "Maintenance failed three times in a row and no quality gate says why. The last run \
             said: {reason}"
        ));
    }
    if standing.attempts.len() < standing.allowed.unwrap_or(ATTEMPTS) {
        return None;
    }
    let reason = last
        .and_then(|attempt| attempt.error.clone())
        .or_else(|| obligation.stopped.clone())
        .unwrap_or_else(|| match &obligation.need {
            Need::Gates { gates, .. } => format!(
                "These gates still fail: {}",
                gates.iter().map(|gate| gate.command.as_str()).collect::<Vec<_>>().join(", ")
            ),
            _ => "Each repair landed and left more to do.".into(),
        });
    Some(format!(
        "Foundry tried {} times. The last one stopped: {reason}",
        standing.attempts.len()
    ))
}
