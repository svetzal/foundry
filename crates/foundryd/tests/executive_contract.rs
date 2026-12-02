//! Shared operator instruction contract, exercised over the real daemon RPCs.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/registered_service.rs"]
mod registered_service;

use foundryd::proto::{ListExecutiveInvestigationsRequest, SubmitExecutiveInstructionRequest};
use serde_json::{Value, json};

#[tokio::test]
async fn instruction_retries_share_one_persisted_receipt() {
    let contract: Value =
        serde_json::from_str(include_str!("../../../contracts/executive-v1.json")).unwrap();
    let submit = &contract["submit"];
    let request = SubmitExecutiveInstructionRequest {
        request_id: submit["request_id"].as_str().unwrap().into(),
        project: submit["project"].as_str().unwrap().into(),
        instruction: submit["instruction"].as_str().unwrap().into(),
        authority: submit["authority"].as_str().unwrap().into(),
    };
    let home = tempfile::tempdir().unwrap();
    let (mut client, server) = registered_service::client(home.path()).await;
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

    server.abort();
    let (mut client, _server) = registered_service::client(home.path()).await;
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
        serde_json::from_str(include_str!("../../../contracts/executive-v1.json")).unwrap();
    let reply = &contract["reply"];
    let request = ReplyExecutiveInvestigationRequest {
        investigation_id: reply["investigation_id"].as_str().unwrap().into(),
        request_id: reply["request_id"].as_str().unwrap().into(),
        evidence: reply["evidence"].as_str().unwrap().into(),
        attention_at: reply["attention_at"].as_str().unwrap().into(),
    };
    let home = tempfile::tempdir().unwrap();
    let journal = json!({"investigations":[{"view":contract["attention"]}]});
    std::fs::write(home.path().join("executive.json"), journal.to_string()).unwrap();
    let (mut client, server) = registered_service::client(home.path()).await;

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
    assert_eq!(receipt.origin, "observation");
    assert_eq!(receipt.authority, "investigate");
    assert_eq!(receipt.state, "queued");
    assert_eq!(receipt.updates.len(), 2);
    assert!(receipt.updates[1].detail.contains(&request.evidence));
    server.abort();

    let (mut client, _server) = registered_service::client(home.path()).await;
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
async fn open_questions_and_active_work_stay_visible_above_recent_history() {
    let home = tempfile::tempdir().unwrap();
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
    std::fs::write(
        home.path().join("executive.json"),
        json!({"investigations":records}).to_string(),
    )
    .unwrap();
    let (mut client, _server) = registered_service::client(home.path()).await;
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
