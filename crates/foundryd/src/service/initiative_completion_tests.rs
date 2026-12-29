#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use foundry_sdk::initiative::{DoneEvidence, IntegrationGateResult, OutcomeReview};
use foundry_sdk::test_support::{MemoryDir, MemoryGit};
use serde_json::json;
use std::cell::{Cell, RefCell};

struct FakeTracker {
    intent: RefCell<IntentProjection>,
    calls: RefCell<Vec<String>>,
    fail_goal: Cell<bool>,
    lose_receipt: Cell<bool>,
}

impl Tracker for FakeTracker {
    fn read(&self, _repo: &Path) -> Result<IntentProjection, Status> {
        Ok(self.intent.borrow().clone())
    }
    fn close(&self, _repo: &Path, reference: &str, expected: &str) -> Result<(), Status> {
        self.calls.borrow_mut().push(reference.into());
        let (kind, id) = close_reference(reference)?;
        if kind == "goal" && self.fail_goal.get() {
            return Err(Status::unavailable("synthetic Tracker failure"));
        }
        let mut projection = self.intent.borrow_mut();
        if kind == "goal" {
            projection.goals.iter_mut().find(|goal| goal.id == id).unwrap().state = expected.into();
        } else {
            projection
                .interactions
                .iter_mut()
                .find(|interaction| interaction.id == id)
                .unwrap()
                .state = expected.into();
        }
        if self.lose_receipt.replace(false) {
            return Err(Status::unavailable(
                "synthetic process ended after Tracker accepted close",
            ));
        }
        Ok(())
    }
}

struct Fixture {
    home: MemoryDir,
    git: std::sync::Arc<MemoryGit>,
    repo: std::path::PathBuf,
    path: std::path::PathBuf,
    ledger: std::path::PathBuf,
    registry: Registry,
    tracker: FakeTracker,
}

fn prepared_outcome_store(
    git: &std::sync::Arc<MemoryGit>,
    repo: &Path,
    registry: &Registry,
    projection: &IntentProjection,
    journey: bool,
) -> CampaignStore {
    let from = if journey {
        "et:journey:path"
    } else {
        "et:goal:outcome"
    };
    let mut initiative = derive_from_projection(projection, from, vec!["sample".into()]).unwrap();
    initiative.name = "proof".into();
    initiative.authorized_by = Some("Owner".into());
    initiative.derive_source = Some(foundry_sdk::initiative::DeriveSource {
        repo: repo.to_string_lossy().into(),
        from: from.into(),
    });
    let mut store = CampaignStore::default();
    store.add_initiative(initiative, &["sample".into()]).unwrap();
    store.refresh_derived_intent("proof", projection).unwrap();
    store
        .find_initiative_mut("proof")
        .unwrap()
        .done_evidence
        .push(DoneEvidence::Gate {
            command: "true".into(),
            host: None,
            required: true,
            artifacts: vec![],
        });
    let context = foundry_blocks::blocks::capture_initiative_external_context_with(
        git.commands().as_ref(),
        store.find_initiative("proof").unwrap(),
        registry,
    )
    .unwrap();
    let snapshot = store.outcome_snapshot("proof", context.repositories).unwrap();
    let gate_index = store.find_initiative("proof").unwrap().done_evidence.len() - 1;
    store
        .record_integration_result(
            "proof",
            IntegrationGateResult {
                id: "gate_pass".into(),
                gate_index,
                host: "synthetic".into(),
                command: "true".into(),
                snapshot: snapshot.clone(),
                passed: true,
                exit_code: Some(0),
                report: "capture.md".into(),
                artifacts: vec![],
                recorded_at: UtcDateTime::now(),
            },
        )
        .unwrap();
    let reviews = store
        .find_initiative("proof")
        .unwrap()
        .done_evidence
        .iter()
        .filter_map(|evidence| match evidence {
            DoneEvidence::Review { statement } => Some(OutcomeReview {
                statement: statement.clone(),
                affirmed: true,
                evidence: vec!["read-only synthetic outcome evidence".into()],
            }),
            DoneEvidence::Gate { .. } => None,
        })
        .collect();
    store.propose_completion("proof", "done_proof", snapshot, reviews).unwrap();
    store
}

impl Fixture {
    fn new(extra: Vec<serde_json::Value>, journey: bool) -> Self {
        let home = MemoryDir::new();
        let git = MemoryGit::new();
        let repo = home.path().join("repo");
        foundry_sdk::files::create_dir(&repo).unwrap();
        git.git(&repo, &["init", "--quiet", "--initial-branch=main"]);
        git.git(&repo, &["config", "user.name", "Test"]);
        git.git(&repo, &["config", "user.email", "test@example.invalid"]);
        let mut interactions = vec![
            json!({"id":"contract", "description":"The contract works", "state":"create", "goals":["outcome"]}),
        ];
        interactions.extend(extra);
        let projection: IntentProjection = serde_json::from_value(json!({"goals":[{"id":"outcome", "description":"A usable outcome", "success_criteria":"The owner can use it", "state":"create"}], "interactions":interactions, "journeys":[{"id":"path", "goal":"outcome", "steps":["contract"]}]})).unwrap();
        foundry_sdk::files::create_dir(repo.join(".et")).unwrap();
        foundry_sdk::files::write(
            repo.join(".et/projection.json"),
            serde_json::to_vec(&projection).unwrap(),
        )
        .unwrap();
        git.git(&repo, &["add", ".et/projection.json"]);
        git.git(&repo, &["commit", "--quiet", "-m", "Seed synthetic intent"]);
        let origin = home.path().join("origin.git");
        git.git(
            &repo,
            &[
                "init",
                "--quiet",
                "--bare",
                "--initial-branch=main",
                origin.to_str().unwrap(),
            ],
        );
        git.git(&repo, &["remote", "add", "origin", origin.to_str().unwrap()]);
        git.git(&repo, &["push", "--quiet", "origin", "main"]);
        let registry: Registry = serde_json::from_value(json!({"version":2,"projects":[{"name":"sample", "path":repo, "stack":"rust", "agent":"codex", "repo":"local/sample", "branch":"main"}]})).unwrap();
        let store = prepared_outcome_store(&git, &repo, &registry, &projection, journey);
        let path = home.path().join("campaigns.json");
        let ledger = home.path().join("work-items.json");
        store.save(&path).unwrap();
        Self {
            home,
            git,
            repo,
            path,
            ledger,
            registry,
            tracker: FakeTracker {
                intent: RefCell::new(projection),
                calls: RefCell::new(vec![]),
                fail_goal: Cell::new(false),
                lose_receipt: Cell::new(false),
            },
        }
    }
    fn complete(&self) -> Result<(crate::proto::Initiative, bool), Status> {
        let commands = self.git.commands();
        complete_with(
            self.stores(commands.as_ref()),
            "proof",
            "Owner verified outcome",
            Evidence::default(),
            &self.tracker,
        )
    }
    fn recover(&self) -> Result<Vec<foundry_sdk::event::Event>, Status> {
        let commands = self.git.commands();
        recover_with(self.stores(commands.as_ref()), &self.tracker)
    }
    fn stores<'a>(&'a self, commands: &'a RepositoryCommands) -> Stores<'a> {
        Stores {
            commands,
            path: &self.path,
            ledger: &self.ledger,
            registry: &self.registry,
        }
    }
    fn view(&self) -> Initiative {
        CampaignStore::load(&self.path).unwrap().initiative_view("proof").unwrap()
    }
}

#[test]
fn failed_goal_close_retains_confirmation_and_interaction_receipt_then_retry_finishes() {
    let fixture = Fixture::new(vec![], false);
    fixture.tracker.fail_goal.set(true);
    assert_eq!(fixture.complete().unwrap_err().code(), tonic::Code::Unavailable);
    let held = fixture.view();
    assert_ne!(held.status, InitiativeStatus::Completed);
    assert_eq!(held.completion_receipts.len(), 1);
    assert!(held.completion_confirmation.unwrap().last_error.is_some());
    fixture.tracker.fail_goal.set(false);
    let (completed, changed) = fixture.complete().unwrap();
    assert!(changed);
    assert_eq!(completed.status, "completed");
    assert_eq!(completed.completion_receipts.len(), 2);
    assert_eq!(
        fixture
            .tracker
            .calls
            .borrow()
            .iter()
            .filter(|reference| reference.as_str() == "et:interaction:contract")
            .count(),
        1
    );
    let bytes = foundry_sdk::files::read(&fixture.path).unwrap();
    assert!(!fixture.complete().unwrap().1);
    assert_eq!(foundry_sdk::files::read(&fixture.path).unwrap(), bytes);
}

#[test]
fn restart_resumes_only_owner_confirmed_completion_and_recovers_accepted_close_without_reclosing() {
    let fixture = Fixture::new(vec![], false);
    assert!(
        fixture.recover().unwrap().is_empty(),
        "a fresh store has no completion to recover"
    );
    assert!(fixture.tracker.calls.borrow().is_empty());
    fixture.tracker.lose_receipt.set(true);
    fixture.complete().unwrap_err();
    assert!(
        fixture.view().completion_receipts.is_empty(),
        "expected `fixture.view().completion_receipts` to be empty: {:?}",
        fixture.view().completion_receipts
    );
    assert_eq!(fixture.tracker.intent.borrow().interactions[0].state, "created");
    let recovered = fixture.recover().unwrap();
    assert!(
        recovered
            .iter()
            .any(|event| event.event_type == foundry_sdk::event::EventType::InitiativeCompleted)
    );
    assert_eq!(fixture.view().status, InitiativeStatus::Completed);
    assert_eq!(
        fixture
            .tracker
            .calls
            .borrow()
            .iter()
            .filter(|reference| reference.as_str() == "et:interaction:contract")
            .count(),
        1
    );
}

#[test]
fn withdrawn_or_changed_intent_cannot_be_closed_under_old_evidence() {
    for withdrawal in [true, false] {
        let fixture = Fixture::new(vec![], false);
        if withdrawal {
            fixture.tracker.intent.borrow_mut().interactions[0].state = "discarded".into();
        } else {
            fixture.tracker.intent.borrow_mut().interactions[0].description =
                "A changed contract".into();
        }
        assert_eq!(fixture.complete().unwrap_err().code(), tonic::Code::FailedPrecondition);
        assert!(fixture.tracker.calls.borrow().is_empty());
        assert_ne!(fixture.view().status, InitiativeStatus::Completed);
    }
}

#[test]
fn current_goal_children_must_settle_approved_intent_outside_a_selected_journey() {
    let fixture = Fixture::new(
        vec![
            json!({"id":"other", "description":"Another required interaction", "state":"create", "goals":["outcome"]}),
        ],
        true,
    );
    assert_eq!(fixture.complete().unwrap_err().code(), tonic::Code::FailedPrecondition);
    assert_eq!(fixture.tracker.intent.borrow().goals[0].state, "create");
    assert!(
        !fixture
            .tracker
            .calls
            .borrow()
            .iter()
            .any(|reference| reference == "et:goal:outcome")
    );
    assert_ne!(fixture.view().status, InitiativeStatus::Completed);
}

#[test]
fn unapproved_and_discarded_children_do_not_block_goal_reality() {
    let fixture = Fixture::new(
        vec![
            json!({"id":"later", "description":"Future work", "state":"plan", "goals":["outcome"]}),
            json!({"id":"withdrawn", "description":"Withdrawn work", "state":"discarded", "goals":["outcome"]}),
        ],
        true,
    );
    assert_eq!(fixture.complete().unwrap().0.status, "completed");
    assert_eq!(fixture.tracker.calls.borrow().len(), 2);
}

#[test]
fn a_new_trunk_invalidates_done_evidence_before_confirmation_or_tracker_writes() {
    let fixture = Fixture::new(vec![], false);
    foundry_sdk::files::write(fixture.repo.join("new.txt"), "A changed trunk").unwrap();
    fixture.git.git(&fixture.repo, &["add", "new.txt"]);
    fixture.git.git(&fixture.repo, &["commit", "--quiet", "-m", "Change trunk"]);
    assert_eq!(fixture.complete().unwrap_err().code(), tonic::Code::FailedPrecondition);
    assert!(fixture.view().completion_confirmation.is_none());
    assert!(fixture.tracker.calls.borrow().is_empty());
}

#[test]
fn origin_advancing_after_the_gate_cannot_be_hidden_by_an_unchanged_local_trunk() {
    let fixture = Fixture::new(vec![], false);
    let peer = fixture.home.path().join("peer");
    fixture.git.git(
        fixture.home.path(),
        &[
            "clone",
            "--quiet",
            fixture.home.path().join("origin.git").to_str().unwrap(),
            peer.to_str().unwrap(),
        ],
    );
    fixture.git.git(&peer, &["config", "user.name", "Other author"]);
    fixture.git.git(&peer, &["config", "user.email", "other@example.invalid"]);
    foundry_sdk::files::write(peer.join("changed.txt"), "Remote changed").unwrap();
    fixture.git.git(&peer, &["add", "changed.txt"]);
    fixture.git.git(&peer, &["commit", "--quiet", "-m", "Advance remote trunk"]);
    fixture.git.git(&peer, &["push", "--quiet", "origin", "main"]);
    assert_eq!(fixture.complete().unwrap_err().code(), tonic::Code::FailedPrecondition);
    assert!(fixture.view().completion_confirmation.is_none());
    assert!(fixture.tracker.calls.borrow().is_empty());
}

#[test]
fn unavailable_origin_prevents_completion_with_saved_gate_evidence() {
    let fixture = Fixture::new(vec![], false);
    fixture.git.git(&fixture.repo, &["remote", "remove", "origin"]);
    assert_eq!(fixture.complete().unwrap_err().code(), tonic::Code::Unavailable);
    assert!(fixture.view().completion_confirmation.is_none());
    assert!(fixture.tracker.calls.borrow().is_empty());
}

#[test]
fn a_failed_required_gate_after_review_cannot_be_bypassed_by_the_owner() {
    let fixture = Fixture::new(vec![], false);
    let mut store = CampaignStore::load(&fixture.path).unwrap();
    let mut failed = store.find_initiative("proof").unwrap().integration_results[0].clone();
    failed.id = "gate_fail".into();
    failed.passed = false;
    failed.exit_code = Some(1);
    store.record_integration_result("proof", failed).unwrap();
    store.save(&fixture.path).unwrap();
    assert_eq!(fixture.complete().unwrap_err().code(), tonic::Code::FailedPrecondition);
    assert!(fixture.tracker.calls.borrow().is_empty());
    assert!(fixture.view().completion_confirmation.is_none());
}

#[test]
fn queued_and_held_initiative_tasks_block_owner_completion() {
    use foundry_sdk::work_item::{
        WorkItem, WorkItemKind, WorkItemSpec, WorkItemState, WorkItemStore, WorkLane,
    };
    for state in [
        WorkItemState::Queued,
        WorkItemState::Held,
        WorkItemState::Running,
    ] {
        let fixture = Fixture::new(vec![], false);
        let mut item = WorkItem::submitted(
            WorkItemSpec {
                project: "sample".into(),
                objective: "Owned task".into(),
                kind: WorkItemKind::Task,
                lane: WorkLane::Campaign,
                origin: "synthetic".into(),
                trace_id: None,
            },
            UtcDateTime::now(),
        )
        .with_source(Some(foundry_sdk::work_source::WorkSource::initiative("proof", 0)));
        item.state = state;
        let mut ledger = WorkItemStore::default();
        ledger.items.push(item);
        ledger.save(&fixture.ledger).unwrap();
        assert_eq!(fixture.complete().unwrap_err().code(), tonic::Code::FailedPrecondition);
        assert!(fixture.tracker.calls.borrow().is_empty());
        assert!(fixture.view().completion_confirmation.is_none());
    }
}

#[test]
fn ad_hoc_completion_requires_review_and_gates_but_never_invokes_tracker() {
    let fixture = Fixture::new(vec![], false);
    let mut store = CampaignStore::load(&fixture.path).unwrap();
    let initiative = store.find_initiative_mut("proof").unwrap();
    initiative.derive_source = None;
    initiative.intent_refs.clear();
    initiative.members.clear();
    initiative.completion_proposal = None;
    store.save(&fixture.path).unwrap();
    assert_eq!(fixture.complete().unwrap_err().code(), tonic::Code::FailedPrecondition);
    let context = foundry_blocks::blocks::capture_initiative_external_context_with(
        fixture.git.commands().as_ref(),
        store.find_initiative("proof").unwrap(),
        &fixture.registry,
    )
    .unwrap();
    let snapshot = store.outcome_snapshot("proof", context.repositories).unwrap();
    let mut result = store.find_initiative("proof").unwrap().integration_results[0].clone();
    result.id = "ad_hoc_gate".into();
    result.snapshot = snapshot.clone();
    store.record_integration_result("proof", result).unwrap();
    let reviews = store
        .find_initiative("proof")
        .unwrap()
        .done_evidence
        .iter()
        .filter_map(|evidence| match evidence {
            DoneEvidence::Review { statement } => Some(OutcomeReview {
                statement: statement.clone(),
                affirmed: true,
                evidence: vec!["Synthetic review".into()],
            }),
            DoneEvidence::Gate { .. } => None,
        })
        .collect();
    store.propose_completion("proof", "ad_hoc_done", snapshot, reviews).unwrap();
    store.save(&fixture.path).unwrap();
    assert_eq!(fixture.complete().unwrap().0.status, "completed");
    assert!(fixture.tracker.calls.borrow().is_empty());
}

#[test]
fn a_trunk_is_current_only_when_a_fresh_origin_names_the_same_revision() {
    use tonic::Code::{FailedPrecondition, Unavailable};
    let refusal = |fetched, local, origin| {
        current_trunk(fetched, local, origin)
            .err()
            .map(|status| (status.code(), status.message().to_owned()))
    };
    let absent = "initiative origin does not contain its registered trunk";

    assert_eq!(refusal(true, Some("a\n"), Some("a\n")), None);
    let unfetched = "initiative origin fetch failed; completion requires current trunk evidence";
    for revisions in [None, Some("a\n")] {
        assert_eq!(
            refusal(false, revisions, revisions),
            Some((Unavailable, unfetched.into())),
            "revisions read before a failed fetch prove nothing"
        );
    }
    for (local, origin) in [(None, Some("a\n")), (Some("a\n"), None), (None, None)] {
        assert_eq!(
            refusal(true, local, origin),
            Some((FailedPrecondition, absent.into())),
            "{local:?} {origin:?}"
        );
    }
    let changed =
        "initiative origin has changed since outcome review; update the trunk and steer again";
    assert_eq!(
        refusal(true, Some("a\n"), Some("b\n")),
        Some((FailedPrecondition, changed.into()))
    );
}

#[test]
fn only_missing_viewports_can_be_skipped_when_reading_journey_runs() {
    let args = &["runs", "show", "inspect"];
    let absent = br#"{"success":false,"error":"Journey run not found"}"#;
    assert!(super::decode_tracker(args, false, absent).unwrap().is_null());
    assert!(super::decode_tracker(&["publications", "show"], false, absent).is_err());
    assert!(
        super::decode_tracker(args, false, br#"{"success":false,"error":"Forbidden"}"#).is_err()
    );
    assert!(super::decode_tracker(args, true, b"invalid").is_err());
}

#[test]
fn restart_preserves_the_installation_and_a_retry_cannot_change_or_drop_it() {
    let work: Initiative = serde_json::from_value(json!({
        "name":"sample","outcome":"done","projects":["app"],
        "done_evidence":[{"kind":"gate","command":"check"}],
        "completion_confirmation":{"proposal_id":"p","reason":"reviewed",
            "confirmed_at":"2026-12-24T00:00:00Z","journey_execution_id":"run",
            "deployment_installation":"pilot"}
    }))
    .unwrap();
    let saved = Evidence {
        execution: Some("run"),
        installation: Some("pilot"),
    };
    assert_eq!(Evidence::default().resolve(&work).unwrap(), saved);
    assert_eq!(saved.resolve(&work).unwrap(), saved);
    for installation in [None, Some("other")] {
        assert!(
            Evidence {
                installation,
                ..saved
            }
            .resolve(&work)
            .is_err()
        );
    }
}
