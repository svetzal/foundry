//! Operator instructions, observations and the obligations Foundry settles
//! itself share one durable journal.
mod assessment;
mod care;
mod conversation;
mod decisions;
mod github;
mod heal;
mod investigation;
mod maintenance;
mod obligations;
mod observations;
mod placement;
mod policy;
mod recovery;
mod reply;
mod repository;
mod store;
mod wording;

use heal::{Dealt, Load, Survey};
use obligations::Need;
pub(super) use obligations::original_objective;
pub(super) use store::Executive;
use store::Record;

use super::{FoundryService, executive_actions};
use crate::proto::{ExecutiveInvestigation, SubmitExecutiveInstructionRequest};
use foundry_sdk::{
    event::{Event, EventType},
    gateway::AgentGateway,
    payload::OpsObservedPayload,
    throttle::Throttle,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::broadcast;
use tonic::Status;

impl FoundryService {
    pub(super) async fn submit_instruction(
        &self,
        req: SubmitExecutiveInstructionRequest,
    ) -> Result<ExecutiveInvestigation, Status> {
        let id = uuid::Uuid::parse_str(&req.request_id)
            .map_err(|_| Status::invalid_argument("request_id must be a UUID"))?
            .to_string();
        let authority = match req.authority.as_str() {
            "" => "investigate",
            a @ ("investigate" | "task" | "campaign" | "initiative") => a,
            _ => return Err(Status::invalid_argument("unknown executive authority")),
        };
        if req.instruction.trim().is_empty() || req.instruction.len() > 16000 {
            return Err(Status::invalid_argument(
                "instruction must contain text and fit within 16000 bytes",
            ));
        }
        if authority != "investigate" && req.project.is_empty() {
            return Err(Status::invalid_argument("delegated work requires a registered project"));
        }
        self.queue_executive(ExecutiveInvestigation {
            id,
            instruction: req.instruction,
            project: req.project,
            origin: "operator".into(),
            authority: authority.into(),
            ..Default::default()
        })
        .await
    }

    async fn queue_executive(
        &self,
        view: ExecutiveInvestigation,
    ) -> Result<ExecutiveInvestigation, Status> {
        let (receipt, created) = self
            .executive
            .edit(|records| {
                if let Some(existing) = records.iter().find(|r| r.view.id == view.id) {
                    if view.origin == "operator"
                        && (existing.view.instruction != view.instruction
                            || existing.view.project != view.project
                            || existing.view.authority != view.authority)
                    {
                        return Err(Status::already_exists(
                            "request ID belongs to a different instruction",
                        ));
                    }
                    return Ok(((existing.view.clone(), false), false));
                }
                if !view.project.is_empty() {
                    let registry = self
                        .ctx
                        .registry
                        .read()
                        .map_err(|_| Status::internal("registry lock poisoned"))?;
                    let project = registry
                        .find_project(&view.project)
                        .ok_or_else(|| Status::not_found("registered project not found"))?;
                    if project.skip.is_some() && view.authority != "investigate" {
                        return Err(Status::failed_precondition("project is skipped"));
                    }
                }
                let record = Record::queued(view);
                let receipt = record.view.clone();
                records.push(record);
                Ok(((receipt, true), true))
            })
            .await?;
        if created {
            self.announce_executive(&receipt);
            self.executive.wake.notify_one();
        }
        Ok(receipt)
    }

    fn announce_executive(&self, view: &ExecutiveInvestigation) {
        self.announce_on_watch(
            &serde_json::json!({"investigation_id": view.id, "state": view.state}),
        );
    }

    /// Tell open pages to read again. With no investigation id, the pass changed
    /// who holds the stopped items in `work_item_ids`, and no record of its own.
    fn announce_on_watch(&self, payload: &serde_json::Value) {
        let event = Event::new(
            EventType::ExecutiveInvestigationUpdated,
            "system".into(),
            Throttle::Full,
            payload.clone(),
        );
        // Best-effort: sending fails only while nobody watches, and a page
        // opened later reads the current state.
        if let Err(error) = self.ctx.event_tx.send(event) {
            tracing::debug!(%error, "nobody is watching executive updates");
        }
    }

    async fn persist_executive(&self, record: &Record) -> Result<(), Status> {
        let changed = self
            .executive
            .edit(|records| {
                let existing = records
                    .iter_mut()
                    .find(|r| r.view.id == record.view.id)
                    .ok_or_else(|| Status::not_found("investigation disappeared"))?;
                if existing.replies != record.replies {
                    return Err(Status::aborted(
                        "new operator evidence superseded this assessment",
                    ));
                }
                let changed = existing.view != record.view
                    || existing.assessment_provider != record.assessment_provider
                    || existing.conversation_id != record.conversation_id
                    || existing.standing != record.standing
                    || existing.answer != record.answer
                    || existing.dispatch_ready != record.dispatch_ready
                    || existing.probe != record.probe
                    || existing.retry_after != record.retry_after
                    || existing.diagnosed_target_failure != record.diagnosed_target_failure
                    || existing.recommended_recheck != record.recommended_recheck
                    || existing.recovery_checks != record.recovery_checks
                    || existing.retry_count != record.retry_count
                    || existing.maintenance_project != record.maintenance_project;
                if changed {
                    // A question can arrive while this assessment is in flight.
                    let exchanges = std::mem::take(&mut existing.view.exchanges);
                    *existing = record.clone();
                    existing.view.exchanges = exchanges;
                }
                Ok((changed, changed))
            })
            .await?;
        if changed {
            self.announce_executive(&record.view);
        }
        Ok(())
    }

    /// Start the daemon's single investigation worker and subscribe to operational evidence.
    pub fn start_executive(&self, agent: Arc<dyn AgentGateway>) {
        let service = self.clone();
        let mut events = self.ctx.event_tx.subscribe();
        tokio::spawn(async move {
            let mut catch_up = tokio::time::interval(Duration::from_secs(60));
            catch_up.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let received = tokio::select! {
                    _ = catch_up.tick() => {
                        if let Err(error) = service.replay_observations().await {
                            tracing::warn!(%error, "executive observation replay failed");
                        }
                        continue;
                    }
                    result = events.recv() => result,
                };
                match received {
                    Ok(event) => {
                        if let Err(error) = service.observe_executive_event(&event).await {
                            tracing::warn!(%error, "executive could not record observation");
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => tracing::warn!(
                        n,
                        "executive event subscription lagged; the journal replay will recover missed observations"
                    ),
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        let service = self.clone();
        tokio::spawn(async move {
            loop {
                if let Err(error) = service.executive_pass(agent.as_ref()).await {
                    tracing::error!(%error, "executive sweep failed");
                }
                tokio::select! {
                    () = service.executive.wake.notified() => {},
                    () = tokio::time::sleep(Duration::from_secs(60)) => {},
                }
            }
        });
    }

    async fn observe_executive_event(&self, event: &Event) -> Result<(), Status> {
        if !event.throttle.permits_mutation() {
            return Ok(());
        }
        match event.event_type {
            EventType::OpsObserved => {
                let evidence: OpsObservedPayload =
                    event.parse_payload().map_err(|e| Status::invalid_argument(e.to_string()))?;
                if evidence.proceed && evidence.anomaly_present {
                    for fact in evidence.events.iter().filter(|e| {
                        evidence.anomaly_ids.contains(&e.id)
                            || (evidence.anomaly_ids.is_empty()
                                && e.urgency.as_deref() == Some("P0"))
                    }) {
                        // Foundry reads these from its own stores, and an
                        // initiative's open question already waits for the owner.
                        if matches!(
                            fact.event_type.as_str(),
                            "work_reconcile_anomaly"
                                | "campaign_escalated"
                                | "campaign_completed"
                                | "initiative_question_overdue"
                        ) {
                            continue;
                        }
                        self.queue_executive(ExecutiveInvestigation {
                            id: format!("obs-{}", fact.id),
                            instruction: format!(
                                "Investigate the {} observation. {}",
                                fact.event_type,
                                fact.summary
                                    .as_deref()
                                    .unwrap_or("No summary was supplied.")
                                    .chars()
                                    .take(2000)
                                    .collect::<String>()
                            ),
                            origin: "observation".into(),
                            authority: "investigate".into(),
                            ..Default::default()
                        })
                        .await?;
                    }
                }
            }
            EventType::WorkItemSettled
            | EventType::WorkItemStarted
            | EventType::WorkItemCancelled
            | EventType::CampaignCompleted
            | EventType::InitiativeCompleted
            | EventType::CampaignEscalated
            | EventType::InitiativeSteered
            | EventType::CampaignCancelled
            | EventType::InitiativeCancelled => self.executive.wake.notify_one(),
            _ => {}
        }
        Ok(())
    }

    async fn executive_pass(&self, agent: &dyn AgentGateway) -> Result<(), Status> {
        self.answer_questions(agent).await?;
        self.carry_out_answers().await?;
        let policy = match self.executive_policy().await {
            Ok(policy) => policy,
            Err(error) => {
                // Best-effort: an unreadable policy permits nothing, so
                // standing records stay as they are until it is repaired.
                tracing::warn!(%error, "executive takes no action of its own");
                policy::ExecutivePolicy::unreadable()
            }
        };
        let survey = match self.survey(&policy).await {
            Ok(survey) => survey,
            Err(error) => {
                // Best-effort: nothing is sensed or changed, and the next
                // pass reads the stores again.
                tracing::warn!(%error, "executive could not read what Foundry owes");
                return self.follow_records(agent, None).await;
            }
        };
        if policy.unreadable {
            self.publish_care(&survey, &policy, &[]).await?;
            return self.follow_records(agent, None).await;
        }
        let matched = self.follow_obligations(&survey).await?;
        self.publish_care(&survey, &policy, &matched).await?;
        self.repair_obligations(&survey, &policy, &matched).await?;
        self.follow_records(agent, Some((&survey, &matched))).await?;
        // Last, because a judgement takes minutes.
        self.decide_escalations(&survey, &matched, agent).await
    }

    /// Let every later read of the ledger say who holds each stopped item.
    async fn publish_care(
        &self,
        survey: &Survey,
        policy: &policy::ExecutivePolicy,
        dealt: &[Dealt],
    ) -> Result<(), Status> {
        let records = self.executive.records().await?;
        let changed = self.executive.watch(|watch| watch.publish(survey, policy, dealt, &records));
        if !changed.is_empty() {
            self.announce_on_watch(&serde_json::json!({
                "investigation_id": "",
                "state": "",
                "work_item_ids": changed,
            }));
        }
        Ok(())
    }

    async fn repair_obligations(
        &self,
        survey: &Survey,
        policy: &policy::ExecutivePolicy,
        matched: &[Dealt],
    ) -> Result<(), Status> {
        let mut records = self.executive.records().await?;
        let mut load = Load::of(&survey.ledger, &records);
        for (obligation, dealt) in survey.sensed.obligations.iter().zip(matched) {
            if matches!(obligation.need, Need::Decide { .. }) {
                continue;
            }
            let record = records
                .iter_mut()
                .find(|r| Some(r.view.id.as_str()) == dealt.record() && r.answer.is_none());
            let Some(record) = record.filter(|r| r.is_due()) else {
                continue;
            };
            if let Err(error) = self.repair(record, obligation, survey, policy, &mut load).await {
                self.retry_later(record, &error).await;
            }
        }
        Ok(())
    }

    async fn decide_escalations(
        &self,
        survey: &Survey,
        matched: &[Dealt],
        agent: &dyn AgentGateway,
    ) -> Result<(), Status> {
        for mut record in self.executive.records().await? {
            if !record.is_standing() || record.answer.is_some() || !record.is_due() {
                continue;
            }
            let escalation = survey
                .sensed
                .obligations
                .iter()
                .zip(matched)
                .find(|(_, dealt)| dealt.record() == Some(&record.view.id))
                .map(|(obligation, _)| &obligation.need);
            let result = if record.standing.decision.is_some() {
                self.record_decision(&mut record).await
            } else if let Some(Need::Decide { campaign, .. }) = escalation
                && record.view.state != "needs_attention"
            {
                self.judge(&mut record, campaign, survey, agent).await
            } else {
                Ok(())
            };
            if let Err(error) = result {
                self.retry_later(&mut record, &error).await;
            }
        }
        Ok(())
    }

    /// Leave `record` for a later pass, longer after each failure.
    async fn retry_later(&self, record: &mut Record, error: &Status) {
        tracing::warn!(investigation = %record.view.id, %error, "executive check failed");
        let detail: String = error.message().chars().take(1500).collect();
        record.retry_count = record.retry_count.saturating_add(1);
        let delay = (1_i64 << record.retry_count.min(10)).min(360) * 60;
        record.retry_after = Some(
            foundry_sdk::time::UtcDateTime::now()
                + foundry_sdk::time::SignedDuration::from_secs(delay),
        );
        let phase = if record.view.target_id.is_empty() || record.diagnosed_target_failure.is_some()
        {
            "investigating"
        } else {
            "waiting"
        };
        record.update(
            phase,
            format!("Could not complete this check: {detail}. Retrying in {} minutes.", delay / 60),
        );
        self.save_later(record).await;
    }

    async fn save_later(&self, record: &Record) {
        if let Err(error) = self.persist_executive(record).await {
            // Best-effort: the journal keeps the record as it was, and the
            // next pass starts from there. The other records must not wait.
            tracing::warn!(investigation = %record.view.id, %error, "could not record an executive check");
        }
    }

    /// Whether Foundry is already settling what `record` follows.
    fn is_covered(record: &Record, survey: &Survey, dealt: &[Dealt]) -> bool {
        let target = &record.view.target_id;
        matches!(record.view.state.as_str(), "waiting" | "needs_attention")
            && survey.sensed.obligations.iter().zip(dealt).any(|(obligation, dealt)| {
                *dealt != Dealt::Followed(record.view.id.clone())
                    && (obligation.items.contains(target)
                        || (record.view.authority == "campaign"
                            && dealt.record().is_some()
                            && obligation.need.campaign() == Some(target.as_str())))
            })
    }

    /// Assess instructions and observations, and follow the work they started.
    async fn follow_records(
        &self,
        agent: &dyn AgentGateway,
        survey: Option<(&Survey, &[Dealt])>,
    ) -> Result<(), Status> {
        for mut record in self.executive.records().await? {
            if record.is_standing() || record.answer.is_some() || !record.is_due() {
                continue;
            }
            if survey.is_some_and(|(survey, dealt)| Self::is_covered(&record, survey, dealt)) {
                record.update("waiting", "Foundry is already working on this.".into());
                self.save_later(&record).await;
                continue;
            }
            if let Err(error) = self.advance_record(&mut record, agent).await {
                if heal::is_transient(&error) {
                    self.retry_later(&mut record, &error).await;
                } else {
                    tracing::warn!(investigation=%record.view.id, %error, "executive assessment failed");
                    record.update("failed", error.message().chars().take(1500).collect());
                    self.save_later(&record).await;
                }
            }
        }
        Ok(())
    }

    async fn follow_maintenance(&self, record: &mut Record) -> Result<(), Status> {
        if record.view.target_id.is_empty()
            && matches!(record.view.state.as_str(), "waiting" | "needs_attention")
            && let Some(project) = &record.maintenance_project
        {
            let since = record
                .view
                .updates
                .first()
                .and_then(|u| foundry_sdk::time::UtcDateTime::parse_from_rfc3339(&u.at).ok())
                .ok_or_else(|| Status::data_loss("missing investigation start time"))?;
            let path = self.work_items_path.clone();
            let project = project.clone();
            let next = tokio::task::spawn_blocking(move || {
                let ledger = foundry_sdk::work_item::WorkItemStore::load(&path)
                    .map_err(|e| Status::internal(e.to_string()))?;
                Ok::<_, Status>(
                    ledger
                        .items
                        .into_iter()
                        .filter(|i| {
                            i.project == project
                                && i.kind == foundry_sdk::work_item::WorkItemKind::Maintenance
                                && i.submitted_at >= since
                        })
                        .max_by_key(|i| i.submitted_at),
                )
            })
            .await
            .map_err(|e| Status::internal(e.to_string()))??;
            if let Some(item) = next {
                record.view.target_id.clone_from(&item.id);
                record.view.work_item_id = item.id;
                record.update(
                    "waiting",
                    format!("Following representative maintenance on {}.", item.project),
                );
                self.persist_executive(record).await?;
            }
        }
        Ok(())
    }

    async fn advance_record(
        &self,
        record: &mut Record,
        agent: &dyn AgentGateway,
    ) -> Result<(), Status> {
        self.follow_maintenance(record).await?;
        if !record.view.target_id.is_empty()
            && matches!(record.view.state.as_str(), "waiting" | "needs_attention" | "failed")
        {
            let kind = if record.view.work_item_id.is_empty() {
                record.view.authority.clone()
            } else {
                "task".to_owned()
            };
            let (state, detail) =
                executive_actions::observe(self, &kind, &record.view.target_id).await?;
            if state != "failed" {
                record.diagnosed_target_failure = None;
            }
            if state == "needs_attention"
                && kind == "campaign"
                && record.view.origin == "operator"
                && self.try_campaign_recovery(record, agent).await?
            {
                return self.persist_executive(record).await;
            }
            if state == "failed" {
                if record.diagnosed_target_failure.as_deref() == Some(&detail) {
                    return Ok(());
                }
                record.update("investigating", format!("Linked {kind} stopped: {detail}"));
                record.diagnosed_target_failure = Some(detail);
                self.persist_executive(record).await?;
            } else {
                if state == "needs_attention" && detail == executive_actions::CONFIRM_COMPLETION {
                    let mut question = wording::open_question("Is this initiative finished?");
                    question.background.clone_from(&detail);
                    question.options = vec![wording::option(
                        reply::CONFIRM,
                        "Yes, it is finished",
                        "The owner confirmed the recorded evidence.",
                        true,
                    )];
                    record.ask(question);
                } else {
                    record.update(&state, detail);
                }
                return self.persist_executive(record).await;
            }
        }
        if !matches!(record.view.state.as_str(), "queued" | "investigating") {
            return Ok(());
        }
        if !record.dispatch_ready {
            let provider = match record.assessment_provider {
                Some(provider) => provider,
                None => self.executive_policy().await?.assessment_provider,
            };
            record.assessment_provider = Some(provider);
            record.update("investigating", format!("Checking Foundry evidence with {provider}."));
            self.persist_executive(record).await?;
            self.assess_executive(record, agent).await?;
        }
        if record.dispatch_ready {
            let target = executive_actions::dispatch(
                self,
                &record.view.id,
                &record.view.project,
                &record.view.authority,
                &record.view.instruction,
            )
            .await?;
            if record.view.authority == "task" {
                record.view.work_item_id.clone_from(&target);
            }
            record.view.target_id.clone_from(&target);
            record.dispatch_ready = false;
            record.update(
                "waiting",
                format!("Following {} {target} through its outcome.", record.view.authority),
            );
        }
        self.persist_executive(record).await
    }
}

#[cfg(test)]
mod tests;
