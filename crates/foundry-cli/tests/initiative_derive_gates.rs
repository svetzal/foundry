//! `foundry initiative` and the recovery commands against the real service, in
//! process, and against a daemon too old to know the newer decision RPCs.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::path::Path;

use foundry_cli::campaign_commands;
use foundry_cli::initiative_commands::{
    Commands, derive_request, derive_with, run_and_render, run_with,
};
use foundry_cli::origin::operator_origin;
use foundry_cli::proto::foundry_client::FoundryClient;
use foundry_cli::recovery_commands::{Scope, recover, recover_with};
use foundry_sdk::campaign::CampaignStore;
use foundry_sdk::files;
use foundry_sdk::initiative::DoneEvidence;
use foundry_sdk::registry::Registry;
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::test_support::MemoryDir;
use foundryd::proto::foundry_server::FoundryServer;
use foundryd::service::FoundryService;
use serde_json::json;
use support::{NO_DAEMON, registered_service};

fn git(root: &Path, args: &[&str]) {
    assert!(
        std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap()
            .status
            .success()
    );
}

fn intent_repository(root: &Path) {
    std::fs::create_dir(root).unwrap();
    git(root, &["init", "--quiet", "--initial-branch=main"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "test@example.invalid"]);
    std::fs::create_dir(root.join(".et")).unwrap();
    std::fs::write(root.join(".et/projection.json"), json!({"goals":[{"id":"outcome","description":"A usable outcome","success_criteria":"The owner can use the contract","state":"create"}],"interactions":[{"id":"contract","description":"The contract works","state":"create","goals":["outcome"]}],"journeys":[]}).to_string()).unwrap();
    git(root, &["add", ".et/projection.json"]);
    git(root, &["commit", "--quiet", "-m", "Seed synthetic intent"]);
}

/// Model an older server's method table while leaving its legacy decision
/// method live. A client fallback would mutate the seeded store and fail proof.
#[derive(Clone)]
struct DecisionCompatibilityServer {
    inner: FoundryServer<FoundryService>,
    legacy: bool,
}

impl tonic::codegen::Service<tonic::codegen::http::Request<tonic::body::Body>>
    for DecisionCompatibilityServer
{
    type Response = tonic::codegen::http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = tonic::codegen::BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        <FoundryServer<FoundryService> as tonic::codegen::Service<
            tonic::codegen::http::Request<tonic::body::Body>,
        >>::poll_ready(&mut self.inner, cx)
    }

    fn call(
        &mut self,
        mut request: tonic::codegen::http::Request<tonic::body::Body>,
    ) -> Self::Future {
        if self.legacy
            && matches!(
                request.uri().path().rsplit('/').next(),
                Some("RecordInitiativeDecision" | "RecoverCampaign" | "RecoverInitiative")
            )
        {
            *request.uri_mut() = "/foundry.Foundry/UnavailableDecisionMethod".parse().unwrap();
        }
        self.inner.call(request)
    }
}

type Client = FoundryClient<DecisionCompatibilityServer>;

/// The daemon over the stores in `home`, with `source` as its one project.
fn daemon(home: &Path, source: &Path) -> Client {
    daemon_with_legacy_decisions(home, source, false)
}

fn daemon_with_legacy_decisions(home: &Path, source: &Path, legacy: bool) -> Client {
    let registry: Registry = serde_json::from_value(json!({"version":2,"projects":[{"name":"sample","path":source,"stack":"rust","agent":"codex","repo":"local/sample","branch":"main"}]})).unwrap();
    let (_ctx, service) =
        registered_service::service_over(home, registry, SentinelStore::default_seed(), vec![]);
    FoundryClient::new(DecisionCompatibilityServer {
        inner: FoundryServer::new(service),
        legacy,
    })
}

/// Run `command` through `client`, or on the store at `path` when there is none.
async fn run(
    client: Option<&mut Client>,
    path: &Path,
    command: Commands,
) -> anyhow::Result<String> {
    match client {
        Some(client) => {
            run_with(client, command, &|origin| operator_origin(Some("workbench"), origin)).await
        }
        None => run_and_render(command, path, Path::new("unused"), NO_DAEMON, true).await,
    }
}

fn decide(decision: &str, question_ids: Vec<String>) -> Commands {
    Commands::Decide {
        name: "shared".into(),
        decision: decision.into(),
        question_ids,
        members: vec![],
        add_cycles: 0,
    }
}

/// The daemon reads committed intent with Git; what the command asks for is
/// proven on plain data in `initiative_commands`.
#[tokio::test]
#[ignore = "integration: git"]
async fn cli_derives_with_gate_file_preserving_tracker_reviews_and_declared_host_artifacts() {
    let home = tempfile::tempdir().unwrap();
    let source = home.path().join("source");
    intent_repository(&source);
    let file = home.path().join("gates.json");
    std::fs::write(&file, r#"[{"kind":"gate","command":"python3 sample/integrate.py","host":"build-host","required":true,"artifacts":["sample/contract.json"]}]"#).unwrap();
    let mut client = daemon(home.path(), &source);
    let request = || {
        derive_request(
            "et:goal:outcome".into(),
            vec!["sample".into()],
            Some("Test".into()),
            &source,
            Some(&file),
        )
    };
    let output = derive_with(&mut client, request().unwrap()).await.unwrap();
    assert!(output.contains("Derived initiative 'outcome'"));
    let store = CampaignStore::load(&home.path().join("campaigns.json")).unwrap();
    let initiative = store.find_initiative("outcome").unwrap();
    assert!(initiative.done_evidence.iter().any(|evidence| matches!(evidence, DoneEvidence::Review { statement } if statement == "The owner can use the contract")));
    assert!(initiative.done_evidence.iter().any(|evidence| matches!(evidence, DoneEvidence::Review { statement } if statement == "The contract works")));
    let gate = initiative
        .done_evidence
        .iter()
        .find(|evidence| matches!(evidence, DoneEvidence::Gate { .. }))
        .unwrap();
    assert!(
        matches!(gate, DoneEvidence::Gate { command, host, required:true, artifacts } if command == "python3 sample/integrate.py" && host.as_deref() == Some("build-host") && artifacts == &["sample/contract.json"])
    );
    assert!(!initiative.steering_enabled);
    let before = std::fs::read(home.path().join("campaigns.json")).unwrap();
    std::fs::write(&file, r#"[{"kind":"review","statement":"Bypass Tracker"}]"#).unwrap();
    assert!(request().unwrap_err().to_string().contains("only gate declarations"));
    assert_eq!(std::fs::read(home.path().join("campaigns.json")).unwrap(), before);
}

#[tokio::test]
async fn cli_policy_answers_and_notes_preserve_unrelated_questions_online_and_offline() {
    for offline in [false, true] {
        let home = MemoryDir::new();
        let path = home.path().join("campaigns.json");
        let mut store = CampaignStore::default();
        store.add(serde_json::from_value(json!({"name":"member","project":"sample","mission":"Ship contract", "status":"active", "authorized_by":"Test", "done_evidence":[{"kind":"review","statement":"Works"}]})).unwrap()).unwrap();
        store.add_initiative(serde_json::from_value(json!({"name":"shared","outcome":"Works","projects":["sample"],"authorized_by":"Test","members":[{"kind":"campaign","name":"member"}],"done_evidence":[{"kind":"review","statement":"Works"}]})).unwrap(), &["sample".into()]).unwrap();
        let first = store.record_question("shared", "Which API?", &[]).unwrap();
        let second = store.record_question("shared", "Which timeout?", &[]).unwrap();
        store.save(&path).unwrap();
        let mut client = daemon(home.path(), home.path());
        let mut client = (!offline).then_some(&mut client);
        let output = run(client.as_deref_mut(), &path, decide("Keep compatibility", vec![]))
            .await
            .unwrap();
        assert!(output.contains("No questions were answered"));
        let before_note = CampaignStore::load(&path).unwrap();
        assert_eq!(before_note.initiative_view("shared").unwrap().open_questions.len(), 2);
        let note = Commands::Note {
            name: "shared".into(),
            text: "Build passed".into(),
            json: true,
        };
        let output = run(client.as_deref_mut(), &path, note).await.unwrap();
        let note: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(note["status_notes"][0]["text"], "Build passed");
        assert_eq!(note["owner_decisions"].as_array().unwrap().len(), 1);
        assert_eq!(note["open_questions"].as_array().unwrap().len(), 2);
        run(client, &path, decide("Use API v2", vec![first.id.clone()])).await.unwrap();
        let restored = CampaignStore::load(&path).unwrap();
        let current = restored.initiative_view("shared").unwrap();
        assert_eq!(current.open_questions, [second]);
        assert_eq!(current.owner_decisions.last().unwrap().question_ids, [first.id]);
    }
}

#[tokio::test]
async fn cli_refuses_older_decision_rpc_without_falling_back_or_mutating() {
    let home = MemoryDir::new();
    let path = home.path().join("campaigns.json");
    let mut store = CampaignStore::default();
    store.add(serde_json::from_value(json!({"name":"member","project":"sample","mission":"Ship contract", "status":"active", "authorized_by":"Test", "done_evidence":[{"kind":"review","statement":"Works"}]})).unwrap()).unwrap();
    store.add_initiative(serde_json::from_value(json!({"name":"shared","outcome":"Works","projects":["sample"],"authorized_by":"Test","members":[{"kind":"campaign","name":"member"}],"done_evidence":[{"kind":"review","statement":"Works"}]})).unwrap(), &["sample".into()]).unwrap();
    let question = store.record_question("shared", "Which API?", &[]).unwrap();
    store.save(&path).unwrap();
    let before = files::read(&path).unwrap();
    let mut client = daemon_with_legacy_decisions(home.path(), home.path(), true);
    for question_ids in [vec![], vec![question.id.clone()]] {
        let error =
            run(Some(&mut client), &path, decide("Use v2", question_ids)).await.unwrap_err();
        assert!(error.to_string().contains("does not support question-specific"), "{error}");
        assert_eq!(files::read(&path).unwrap(), before);
    }
}

fn recovery_fixture(home: &Path) {
    use foundry_sdk::recovery::RecoveryKind;
    let mut store = CampaignStore::default();
    store.add(serde_json::from_value(json!({"name":"member","project":"sample","mission":"Ship contract", "status":"paused", "authorized_by":"Test", "done_evidence":[{"kind":"review","statement":"Works"}]})).unwrap()).unwrap();
    store.add_initiative(serde_json::from_value(json!({"name":"shared","outcome":"Works","projects":["sample"],"authorized_by":"Test","members":[{"kind":"campaign","name":"member"}],"done_evidence":[{"kind":"review","statement":"Works"}]})).unwrap(), &["sample".into()]).unwrap();
    store
        .record_campaign_recovery(
            "member",
            "recovery_runner",
            RecoveryKind::RunnerUnavailable,
            "Runner transport unavailable",
            foundry_sdk::time::UtcDateTime::now(),
        )
        .unwrap();
    store
        .record_initiative_recovery(
            "shared",
            "recovery_evidence",
            RecoveryKind::MissingEvidence,
            "Current integration proof is missing",
            foundry_sdk::time::UtcDateTime::now(),
        )
        .unwrap();
    store.save(&home.join("campaigns.json")).unwrap();
}

#[tokio::test]
async fn recovery_cli_reads_typed_state_and_preserves_pause_questions_and_policy() {
    let home = MemoryDir::new();
    recovery_fixture(home.path());
    let path = home.path().join("campaigns.json");
    let before = CampaignStore::load(&path).unwrap();
    let mut client = daemon(home.path(), home.path());
    let show = campaign_commands::show_with(&mut client, "member", true).await.unwrap();
    let shown: serde_json::Value = serde_json::from_str(&show).unwrap();
    assert_eq!(shown["recovery"]["kind"], "runner_unavailable");
    let recovered = recover_with(
        &mut client,
        Scope::Campaign,
        "member",
        "recovery_runner",
        vec!["Provider reachable again".into()],
        true,
    )
    .await
    .unwrap();
    let response: serde_json::Value = serde_json::from_str(&recovered).unwrap();
    assert_eq!(response["event_id"], "");
    assert!(response["waiting_reason"].as_str().unwrap().contains("paused"));
    let mut after = CampaignStore::load(&path).unwrap();
    after.find_mut("member").unwrap().recovery.as_mut().unwrap().resolution = None;
    assert_eq!(serde_json::to_value(before).unwrap(), serde_json::to_value(after).unwrap());
}

#[tokio::test]
async fn recovery_cli_refuses_offline_and_older_daemons_without_decision_or_resume_fallback() {
    let home = MemoryDir::new();
    recovery_fixture(home.path());
    let path = home.path().join("campaigns.json");
    let before = files::read(&path).unwrap();
    let mut client = daemon_with_legacy_decisions(home.path(), home.path(), true);
    for (scope, name, id) in [
        (Scope::Campaign, "member", "recovery_runner"),
        (Scope::Initiative, "shared", "recovery_evidence"),
    ] {
        let evidence = || vec!["Prerequisite corrected".to_string()];
        let older = recover_with(&mut client, scope, name, id, evidence(), false)
            .await
            .unwrap_err()
            .to_string();
        assert!(older.contains("does not support typed recovery"), "{older}");
        assert_eq!(files::read(&path).unwrap(), before);
        let offline = recover(NO_DAEMON, true, scope, name, id, evidence(), false)
            .await
            .unwrap_err()
            .to_string();
        assert!(offline.contains("remove --offline"), "{offline}");
        assert_eq!(files::read(&path).unwrap(), before);
    }
}

#[tokio::test]
async fn initiative_show_reports_dependency_readiness_online_and_store_only_offline() {
    let home = MemoryDir::new();
    let path = home.path().join("campaigns.json");
    let mut store = CampaignStore::default();
    for name in ["producer", "consumer"] {
        store.add(serde_json::from_value(json!({"name":name,"project":"sample","mission":"Deliver the whole contract","status":"active","authorized_by":"Test","done_evidence":[{"kind":"review","statement":"Works"}]})).unwrap()).unwrap();
    }
    store.find_mut("producer").unwrap().cycles_landed = 1;
    store.add_initiative(serde_json::from_value(json!({"name":"shared","outcome":"Works","projects":["sample"],"authorized_by":"Test","members":[{"kind":"campaign","name":"producer"},{"kind":"campaign","name":"consumer","after":["producer"]}],"done_evidence":[{"kind":"review","statement":"Works"}]})).unwrap(), &["sample".into()]).unwrap();
    store.save(&path).unwrap();
    let before = files::read(&path).unwrap();
    let mut client = daemon(home.path(), home.path());
    let show = |json| Commands::Show {
        name: "shared".into(),
        json,
    };
    for offline in [false, true] {
        let output = run((!offline).then_some(&mut client), &path, show(true)).await.unwrap();
        let shown: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(shown["readiness"]["live"], !offline);
        let member = shown["readiness"]["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|member| member["member"] == "consumer")
            .unwrap();
        assert_eq!(member["ready"], false);
        assert_eq!(member["dependencies"][0]["milestone"], "completed");
        assert_eq!(member["dependencies"][0]["satisfied"], false);
        assert_eq!(
            shown["open_questions"].as_array().unwrap().as_slice(),
            [] as [serde_json::Value; 0]
        );
        assert_eq!(files::read(&path).unwrap(), before);
    }
    let out = run(Some(&mut client), &path, show(false)).await.unwrap();
    assert!(out.contains("consumer: waiting"));
    assert!(out.contains("producer: waiting for evidence"));
    assert!(out.contains("live store and work ledger"));
    assert_eq!(files::read(&path).unwrap(), before);
}
