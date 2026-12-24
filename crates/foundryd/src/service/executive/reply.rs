//! Take an owner's answer once, then carry it out where the question came from.
use super::{
    FoundryService,
    decisions::open_escalation,
    heal::{OWNER_ANSWER, Survey, concerns, is_transient},
    policy::ExecutivePolicy,
    store::{Answer, Record},
    wording,
};
use crate::proto::{
    AdvanceCampaignRequest, AdvanceInitiativeRequest, DecideCampaignRequest,
    DecideInitiativeRequest, EndInitiativeRequest, ExecutiveInvestigation, RecoverRequest,
    ReplyExecutiveInvestigationRequest, foundry_server::Foundry,
};
use crate::service::{executive_actions::TaskRequest, work_item_ops::DirectedResume};
use foundry_sdk::{
    campaign::CampaignStatus,
    executive::ANSWER_PREFIX,
    recovery::RecoveryState,
    work_item::{WorkItemKind, WorkItemState},
};
use tonic::{Request, Status};

/// The option that confirms an initiative's finished outcome.
pub(super) const CONFIRM: &str = "confirm";

impl FoundryService {
    pub(in crate::service) async fn reply_to_investigation(
        &self,
        request: ReplyExecutiveInvestigationRequest,
    ) -> Result<ExecutiveInvestigation, Status> {
        let reply_id = uuid::Uuid::parse_str(&request.request_id)
            .map_err(|_| Status::invalid_argument("request_id must be a UUID"))?
            .to_string();
        let silent = request.evidence.trim().is_empty() && request.option_id.is_empty();
        if silent || request.evidence.len() > 16_000 {
            return Err(Status::invalid_argument(
                "a reply must choose an option or contain text within 16000 bytes",
            ));
        }
        let (receipt, changed) = self
            .executive
            .edit(|records| {
                let record = records
                    .iter_mut()
                    .find(|r| r.view.id == request.investigation_id)
                    .ok_or_else(|| Status::not_found("investigation not found"))?;
                let changed = accept(record, reply_id, &request)?;
                Ok(((record.view.clone(), changed), changed))
            })
            .await?;
        if changed {
            self.announce_executive(&receipt);
            self.executive.wake.notify_one();
        }
        Ok(receipt)
    }

    /// Carry out every accepted answer. One that cannot be carried out goes
    /// back to the owner with the reason.
    pub(super) async fn carry_out_answers(&self) -> Result<(), Status> {
        for mut record in self.executive.records().await? {
            let Some(answer) = record.answer.clone().filter(|_| record.is_due()) else {
                continue;
            };
            let result = async {
                // The owner asked for this, so no policy stands in its way.
                let survey = self.survey(&ExecutivePolicy::default()).await?;
                self.carry_out(&mut record, &answer, &survey).await
            }
            .await;
            match result {
                Ok(()) => record.answer = None,
                Err(error) if is_transient(&error) => {
                    self.retry_later(&mut record, &error).await;
                    continue;
                }
                Err(error) => {
                    record.answer = None;
                    let mut question = answer.asked.clone().unwrap_or_default();
                    question.background = format!(
                        "Your last answer could not be carried out: {}. {}",
                        wording::brief(error.message(), 300),
                        question.background
                    );
                    record.ask(question);
                }
            }
            if let Err(error) = self.persist_executive(&record).await {
                // Best-effort: the answer is still in the journal, and
                // carrying it out again changes nothing twice.
                tracing::warn!(investigation = %record.view.id, %error, "could not record a carried-out answer");
            }
        }
        Ok(())
    }

    async fn carry_out(
        &self,
        record: &mut Record,
        answer: &Answer,
        survey: &Survey,
    ) -> Result<(), Status> {
        if !record.is_standing() {
            return self.answer_target(record, answer, survey).await;
        }
        if record.view.campaign.is_empty() {
            let obligation =
                survey.sensed.obligations.iter().find(|obligation| concerns(record, obligation));
            return self.answer_repair(record, answer, obligation).await;
        }
        let campaign = record.view.campaign.clone();
        let escalated_at = record.standing.escalated_at;
        self.answer_campaign(record, answer, &campaign, escalated_at).await
    }

    /// Pass the answer on to the work an instruction or observation follows.
    async fn answer_target(
        &self,
        record: &mut Record,
        answer: &Answer,
        survey: &Survey,
    ) -> Result<(), Status> {
        let target = record.view.target_id.clone();
        if !record.view.work_item_id.is_empty() {
            let child = self.answer_task(record, answer, &target, survey).await?;
            record.view.work_item_id.clone_from(&child);
            record.view.target_id = child;
        } else if record.view.authority == "campaign" {
            self.answer_followed_campaign(answer, &target, survey).await?;
        } else {
            self.answer_initiative(answer, &target, survey).await?;
        }
        record.update("waiting", "Your answer was passed on. Following the result.".into());
        Ok(())
    }

    async fn answer_task(
        &self,
        record: &Record,
        answer: &Answer,
        target: &str,
        survey: &Survey,
    ) -> Result<String, Status> {
        let item = survey
            .ledger
            .find(target)
            .ok_or_else(|| Status::not_found("the followed work item is gone"))?;
        let trace = super::executive_actions::identity(
            b"foundry.executive.answer/v1",
            format!("{}#{}", record.view.id, record.replies.len()).as_bytes(),
        )
        .simple()
        .to_string();
        let guidance = format!(
            "{}The earlier attempt stopped: {}\nThe owner answered: {}",
            super::obligations::GUIDANCE,
            item.reason,
            answer.words()
        );
        if item.state == WorkItemState::Preserved || item.kind == WorkItemKind::FollowUp {
            let directed = DirectedResume {
                origin: OWNER_ANSWER.into(),
                trace,
                guidance,
                continues: vec![],
            };
            return self.resume_directed(target, directed).await;
        }
        self.queue_repair_task(TaskRequest {
            trace,
            project: item.project.clone(),
            objective: format!(
                "{}{guidance}",
                super::obligations::original_objective(&item.objective)
            ),
            origin: OWNER_ANSWER.into(),
            provider: None,
            continues: vec![target.to_owned()],
            parent: Some(target.to_owned()),
        })
        .await
    }

    async fn answer_followed_campaign(
        &self,
        answer: &Answer,
        name: &str,
        survey: &Survey,
    ) -> Result<(), Status> {
        let campaign = survey
            .campaigns
            .find(name)
            .ok_or_else(|| Status::not_found("the followed campaign is gone"))?;
        if let Some(recovery) = campaign.recovery.as_ref().filter(|state| state.is_pending()) {
            return self
                .recover_campaign(Request::new(recheck(name, recovery, answer)))
                .await
                .map(|_| ());
        }
        if campaign.status == CampaignStatus::Escalated {
            let mut receipt = Record::default();
            let escalated_at = open_escalation(survey, name);
            return self.answer_campaign(&mut receipt, answer, name, escalated_at).await;
        }
        self.decide_campaign(Request::new(DecideCampaignRequest {
            name: name.into(),
            decision: answer.words(),
            add_cycles: 0,
        }))
        .await?;
        self.advance_campaign(Request::new(AdvanceCampaignRequest {
            name: name.into(),
            operator_origin: OWNER_ANSWER.into(),
        }))
        .await
        .map(|_| ())
    }

    async fn answer_initiative(
        &self,
        answer: &Answer,
        name: &str,
        survey: &Survey,
    ) -> Result<(), Status> {
        let initiative = survey
            .campaigns
            .find_initiative(name)
            .ok_or_else(|| Status::not_found("the followed initiative is gone"))?;
        if answer.option_id == CONFIRM {
            let request = EndInitiativeRequest {
                name: name.into(),
                reason: answer.words(),
            };
            return self.complete_initiative(Request::new(request)).await.map(|_| ());
        }
        if let Some(recovery) = initiative.recovery.as_ref().filter(|state| state.is_pending()) {
            return self
                .recover_initiative(Request::new(recheck(name, recovery, answer)))
                .await
                .map(|_| ());
        }
        let asked = initiative.open_questions.first().map(|question| question.id.clone());
        self.decide_initiative(Request::new(DecideInitiativeRequest {
            name: name.into(),
            decision: answer.words(),
            question_ids: asked.into_iter().collect(),
            ..Default::default()
        }))
        .await?;
        self.advance_initiative(Request::new(AdvanceInitiativeRequest {
            name: name.into(),
            member: None,
            operator_origin: OWNER_ANSWER.into(),
        }))
        .await
        .map(|_| ())
    }
}

fn recheck(name: &str, recovery: &RecoveryState, answer: &Answer) -> RecoverRequest {
    RecoverRequest {
        name: name.into(),
        recovery_id: recovery.id.clone(),
        evidence: vec![answer.words()],
    }
}

/// Take one reply. Returns whether it is new: an exact repeat changes nothing.
fn accept(
    record: &mut Record,
    reply_id: String,
    request: &ReplyExecutiveInvestigationRequest,
) -> Result<bool, Status> {
    let said = (request.option_id.clone(), request.evidence.clone());
    let history = &record.view.updates;
    if let Some(&index) = record.replies.get(&reply_id) {
        // Journals of earlier versions kept a reply's words in its update alone.
        let same = record.said.get(&reply_id).map_or_else(
            || {
                request.option_id.is_empty()
                    && history.get(index).is_some_and(|u| u.detail == in_words(&request.evidence))
            },
            |earlier| *earlier == said,
        );
        let original = index.checked_sub(1).and_then(|i| history.get(i));
        if !same || original.is_none_or(|u| u.at != request.attention_at) {
            return Err(Status::already_exists("reply ID belongs to different evidence"));
        }
        return Ok(false);
    }
    if record.view.state != "needs_attention" {
        return Err(Status::failed_precondition("this investigation is not awaiting a reply"));
    }
    if history.last().is_none_or(|u| u.at != request.attention_at) {
        return Err(Status::failed_precondition(
            "the question has changed; review its latest update",
        ));
    }
    let chosen = if request.option_id.is_empty() {
        None
    } else {
        let options = record.view.question.iter().flat_map(|question| &question.options);
        Some(
            options
                .clone()
                .find(|option| option.id == request.option_id)
                .ok_or_else(|| Status::invalid_argument("the question has no such option"))?
                .clone(),
        )
    };
    let detail = chosen.as_ref().map_or_else(
        || in_words(&request.evidence),
        |option| in_words(format!("{}. {}", option.label, request.evidence).trim_end()),
    );
    // Only an open instruction or observation is assessed again. Every other
    // question has work or a campaign behind it that the answer belongs to.
    if record.is_standing() || !record.view.target_id.is_empty() {
        record.answer = Some(Answer {
            option_id: request.option_id.clone(),
            effect: chosen.map(|option| option.effect).unwrap_or_default(),
            text: request.evidence.trim().to_owned(),
            asked: record.view.question.clone(),
        });
    }
    record.replies.insert(reply_id.clone(), record.view.updates.len());
    record.said.insert(reply_id, said);
    record.probe = None;
    record.settle_retries();
    record.update("queued", detail);
    Ok(true)
}

fn in_words(evidence: &str) -> String {
    format!("{ANSWER_PREFIX}{evidence}")
}
