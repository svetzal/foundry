//! Resume the same investigation when its operator supplies the requested evidence.

use super::FoundryService;
use crate::proto::{ExecutiveInvestigation, ReplyExecutiveInvestigationRequest};
use tonic::Status;

impl FoundryService {
    pub(in crate::service) async fn reply_to_investigation(
        &self,
        request: ReplyExecutiveInvestigationRequest,
    ) -> Result<ExecutiveInvestigation, Status> {
        let reply_id = uuid::Uuid::parse_str(&request.request_id)
            .map_err(|_| Status::invalid_argument("request_id must be a UUID"))?
            .to_string();
        if request.evidence.trim().is_empty() || request.evidence.len() > 16_000 {
            return Err(Status::invalid_argument("reply must contain evidence within 16000 bytes"));
        }

        let detail = format!("Operator response: {}", request.evidence);
        let (receipt, changed) = self
            .executive
            .edit(|records| {
                let record = records
                    .iter_mut()
                    .find(|r| r.view.id == request.investigation_id)
                    .ok_or_else(|| Status::not_found("investigation not found"))?;
                let history = &record.view.updates;
                if let Some(&index) = record.replies.get(&reply_id) {
                    let original = index.checked_sub(1).and_then(|i| history.get(i));
                    if history.get(index).is_none_or(|u| u.detail != detail)
                        || original.is_none_or(|u| u.at != request.attention_at)
                    {
                        return Err(Status::already_exists(
                            "reply ID belongs to different evidence",
                        ));
                    }
                    return Ok(((record.view.clone(), false), false));
                }
                if record.view.state != "needs_attention" || !record.view.target_id.is_empty() {
                    return Err(Status::failed_precondition(
                        "this investigation is not awaiting an executive reply",
                    ));
                }
                if history.last().is_none_or(|u| u.at != request.attention_at) {
                    return Err(Status::failed_precondition(
                        "the question has changed; review its latest update",
                    ));
                }
                record.replies.insert(reply_id, history.len());
                record.probe = None;
                record.retry_count = 0;
                record.retry_after = None;
                record.update("queued", detail);
                Ok(((record.view.clone(), true), true))
            })
            .await?;
        if changed {
            self.announce_executive(&receipt);
            self.executive.wake.notify_one();
        }
        Ok(receipt)
    }
}
