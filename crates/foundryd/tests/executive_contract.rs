//! Shared operator instruction contract, exercised over the real daemon RPCs.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/registered_service.rs"]
mod registered_service;

use foundryd::proto::{ListExecutiveInvestigationsRequest, SubmitExecutiveInstructionRequest};
use serde_json::{Value, json};

#[tokio::test]
async fn instruction_retries_share_one_persisted_receipt() {
    let contract: Value =
        serde_json::from_str(include_str!("../../../contracts/executive-v2.json")).unwrap();
    let submit = &contract["submit"];
    let request = SubmitExecutiveInstructionRequest {
        request_id: submit["request_id"].as_str().unwrap().into(),
        project: submit["project"].as_str().unwrap().into(),
        instruction: submit["instruction"].as_str().unwrap().into(),
        authority: submit["authority"].as_str().unwrap().into(),
    };
    let home = foundry_sdk::test_support::MemoryDir::new();
    let mut client = registered_service::client(home.path());
    let mut invalid = request.clone();
    invalid.authority = contract["invalid_authority"].as_str().unwrap().into();
    let error = client.submit_executive_instruction(invalid).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    let receipt = client
        .submit_executive_instruction(request.clone())
        .await
        .unwrap()
        .into_inner()
        .investigation
        .unwrap();
    assert_ne!(receipt.id, "");
    assert_eq!(
        json!({"project":receipt.project,"instruction":receipt.instruction,
        "origin":receipt.origin,"authority":receipt.authority}),
        contract["receipt"]
    );

    let mut client = registered_service::client(home.path());
    let retry = client
        .submit_executive_instruction(request.clone())
        .await
        .unwrap()
        .into_inner()
        .investigation
        .unwrap();
    assert_eq!(retry.id, receipt.id);
    let mut conflict = request;
    conflict.instruction = contract["conflicting_instruction"].as_str().unwrap().into();
    let error = client.submit_executive_instruction(conflict).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::AlreadyExists);
    let items = client
        .list_executive_investigations(ListExecutiveInvestigationsRequest {})
        .await
        .unwrap()
        .into_inner()
        .investigations;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, receipt.id);
}

#[tokio::test]
async fn operator_reply_resumes_once_and_preserves_the_investigation_authority() {
    use foundryd::proto::ReplyExecutiveInvestigationRequest;

    let contract: Value =
        serde_json::from_str(include_str!("../../../contracts/executive-v2.json")).unwrap();
    let reply = &contract["reply"];
    let request = ReplyExecutiveInvestigationRequest {
        investigation_id: reply["investigation_id"].as_str().unwrap().into(),
        request_id: reply["request_id"].as_str().unwrap().into(),
        evidence: reply["evidence"].as_str().unwrap().into(),
        attention_at: reply["attention_at"].as_str().unwrap().into(),
        option_id: String::new(),
    };
    let home = foundry_sdk::test_support::MemoryDir::new();
    let journal = json!({"investigations":[{"view":contract["attention"]}]});
    foundry_sdk::files::write(home.path().join("executive.json"), journal.to_string()).unwrap();
    let mut client = registered_service::client(home.path());

    let mut stale = request.clone();
    stale.attention_at = "2026-11-20T08:31:02Z".into();
    assert_eq!(
        client.reply_executive_investigation(stale).await.unwrap_err().code(),
        tonic::Code::FailedPrecondition
    );
    let receipt = client
        .reply_executive_investigation(request.clone())
        .await
        .unwrap()
        .into_inner()
        .investigation
        .unwrap();
    assert_eq!(receipt.id, request.investigation_id);
    assert_eq!(receipt.origin, "standing");
    assert_eq!(receipt.question, None);
    assert_eq!(receipt.authority, "investigate");
    assert_eq!(receipt.state, "queued");
    assert_eq!(receipt.updates.len(), 2);
    assert!(receipt.updates[1].detail.contains(&request.evidence));

    let mut client = registered_service::client(home.path());
    let retry = client
        .reply_executive_investigation(request.clone())
        .await
        .unwrap()
        .into_inner()
        .investigation
        .unwrap();
    assert_eq!(retry, receipt);
    let mut conflict = request;
    conflict.evidence = "Different evidence".into();
    assert_eq!(
        client.reply_executive_investigation(conflict).await.unwrap_err().code(),
        tonic::Code::AlreadyExists
    );
}

#[tokio::test]
async fn a_question_is_answered_by_one_of_its_options() {
    use foundryd::proto::ReplyExecutiveInvestigationRequest;

    let contract: Value =
        serde_json::from_str(include_str!("../../../contracts/executive-v2.json")).unwrap();
    let text = |field: &str| contract["choice"][field].as_str().unwrap().to_owned();
    let request = ReplyExecutiveInvestigationRequest {
        investigation_id: text("investigation_id"),
        request_id: text("request_id"),
        evidence: text("evidence"),
        attention_at: text("attention_at"),
        option_id: text("option_id"),
    };
    let home = foundry_sdk::test_support::MemoryDir::new();
    let journal = json!({"investigations":[
        {"view":contract["healed"]}, {"view":contract["attention"]}]});
    foundry_sdk::files::write(home.path().join("executive.json"), journal.to_string()).unwrap();
    let mut client = registered_service::client(home.path());

    let served = client
        .list_executive_investigations(ListExecutiveInvestigationsRequest {})
        .await
        .unwrap()
        .into_inner()
        .investigations;
    let asked = served[0].question.as_ref().unwrap();
    let expected = &contract["attention"]["question"];
    assert_eq!(asked.text, expected["text"]);
    assert_eq!(asked.background, expected["background"]);
    let options: Vec<_> = asked
        .options
        .iter()
        .map(|o| json!({"id":o.id,"label":o.label,"effect":o.effect,"recommended":o.recommended}))
        .collect();
    assert_eq!(json!(options), expected["options"]);
    let healed = &served[1];
    assert_eq!(
        json!({"kind":healed.kind,"title":healed.title,"campaign":healed.campaign,"outcome":healed.outcome}),
        json!({"kind":contract["healed"]["kind"],"title":contract["healed"]["title"],
            "campaign":contract["healed"]["campaign"],"outcome":contract["healed"]["outcome"]})
    );

    let mut unknown = request.clone();
    unknown.option_id = contract["unknown_option"].as_str().unwrap().into();
    let error = client.reply_executive_investigation(unknown).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    let mut silent = request.clone();
    silent.option_id.clear();
    let error = client.reply_executive_investigation(silent).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);

    let receipt = client
        .reply_executive_investigation(request.clone())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(receipt.investigation.as_ref().unwrap().state, "queued");
    let retry = client
        .reply_executive_investigation(request.clone())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(retry, receipt);
    let mut conflict = request;
    conflict.option_id = "retry".into();
    let error = client.reply_executive_investigation(conflict).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::AlreadyExists);
}

#[tokio::test]
async fn open_questions_and_active_work_stay_visible_above_recent_history() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let records: Vec<_> = [
        "needs_attention",
        "waiting",
        "investigating",
        "failed",
        "completed",
    ]
    .iter()
    .map(|state| json!({"view":{"id":state,"state":state}}))
    .collect();
    foundry_sdk::files::write(
        home.path().join("executive.json"),
        json!({"investigations":records}).to_string(),
    )
    .unwrap();
    let mut client = registered_service::client(home.path());
    let ordered: Vec<_> = client
        .list_executive_investigations(ListExecutiveInvestigationsRequest {})
        .await
        .unwrap()
        .into_inner()
        .investigations
        .into_iter()
        .map(|i| i.state)
        .collect();
    assert_eq!(
        ordered,
        [
            "needs_attention",
            "investigating",
            "waiting",
            "failed",
            "completed"
        ]
    );
}
