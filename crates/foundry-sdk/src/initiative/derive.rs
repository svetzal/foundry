//! Read-only derivation of staged initiative candidates from Epilogue Tracker.

pub mod checkpoint;
pub mod publication;
pub mod reconciliation;
use checkpoint::Checkpoint;

use sha2::{Digest, Sha256};
use std::path::Path;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use super::{
    DoneEvidence, Initiative, InitiativeBudget, InitiativeError, InitiativeMember,
    InitiativeStatus, MemberKind,
};

/// A numbered publication selects one interaction within one journey.
#[derive(Debug)]
pub struct PublicationRef<'a> {
    pub version: u64,
    pub journey: &'a str,
    pub interaction: &'a str,
}

impl<'a> PublicationRef<'a> {
    pub fn parse(from: &'a str) -> Result<Option<Self>, InitiativeError> {
        if !from.starts_with("et:publication:") {
            return Ok(None);
        }
        let parts: Vec<_> = from.split(':').collect();
        if let [
            "et",
            "publication",
            number,
            "journey",
            journey,
            "interaction",
            interaction,
        ] = parts.as_slice()
            && let Ok(version) = number.parse::<u64>()
            && version > 0
            && version.to_string() == *number
            && !journey.trim().is_empty()
            && !interaction.trim().is_empty()
        {
            return Ok(Some(Self {
                version,
                journey,
                interaction,
            }));
        }
        Err(InitiativeError::Invalid(
            "expected et:publication:<number>:journey:<id>:interaction:<id>".into(),
        ))
    }

    pub fn args(&self) -> [String; 4] {
        [
            "publications".into(),
            "show".into(),
            self.version.to_string(),
            "--json".into(),
        ]
    }

    pub fn decode(&self, bytes: &[u8]) -> Result<IntentProjection, InitiativeError> {
        publication::projection(bytes, self.version, self.interaction)
    }
}

pub async fn read_source(repo: &Path, from: &str) -> Result<Checkpoint, InitiativeError> {
    if !from.starts_with("et:publication:") {
        return Ok(Checkpoint {
            projection: read_projection(repo).await?,
            stop: None,
        });
    }
    let repo = repo.to_owned();
    let from = from.to_owned();
    tokio::task::spawn_blocking(move || {
        let pin = PublicationRef::parse(&from)?
            .ok_or_else(|| InitiativeError::Invalid("missing publication".into()))?;
        pin.inspect(|args| {
            let output = std::process::Command::new("et")
                .args(args)
                .current_dir(&repo)
                .output()
                .map_err(|e| {
                    InitiativeError::Persistence(format!("read Tracker publication: {e}"))
                })?;
            if !output.status.success() {
                return Err(InitiativeError::Persistence(format!(
                    "cannot read Tracker {}",
                    args.join(" ")
                )));
            }
            Ok(output.stdout)
        })
    })
    .await
    .map_err(|error| InitiativeError::Persistence(error.to_string()))?
}

/// Neutral committed projection accepted before consulting the et CLI.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IntentProjection {
    pub goals: Vec<Goal>,
    pub interactions: Vec<Interaction>,
    pub journeys: Vec<Journey>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Goal {
    pub id: String,
    #[serde(default)]
    pub state: String,
    pub description: String,
    #[serde(default)]
    pub success_criteria: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Interaction {
    pub id: String,
    pub description: String,
    pub state: String,
    #[serde(default)]
    pub priority: i64,
    #[serde(default)]
    pub goals: Vec<String>,
    #[serde(default)]
    pub goal: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Journey {
    pub id: String,
    pub goal: String,
    #[serde(default)]
    pub steps: Vec<String>,
}

/// Read the requested publication or resolve working intent from Git or Tracker.
/// No credentials are read by Foundry and no et state is changed.
pub async fn derive(
    repo: &Path,
    from: &str,
    projects: Vec<String>,
) -> Result<Initiative, InitiativeError> {
    let projection = read_source(repo, from).await?.current()?;
    let mut initiative = derive_from_projection(&projection, from, projects)?;
    initiative.derive_source = Some(super::DeriveSource {
        repo: repo.to_string_lossy().into_owned(),
        from: from.into(),
    });
    Ok(initiative)
}

/// Where a repository may commit its intent projection, in the order Foundry
/// prefers them.
const PROJECTION_PATHS: [&str; 3] = [
    ".et/projection.json",
    ".alloy/projections/et.json",
    ".alloy/projections/epilogue.json",
];

/// The projection `git show HEAD:<path>` printed, or `None` when the commit
/// holds no such file.
fn committed_projection(
    path: &str,
    found: bool,
    stdout: &[u8],
) -> Result<Option<IntentProjection>, InitiativeError> {
    if !found {
        return Ok(None);
    }
    serde_json::from_slice(stdout).map(Some).map_err(|e| {
        InitiativeError::Invalid(format!("invalid committed intent projection '{path}': {e}"))
    })
}

/// The entities `et list <kind>` printed. `failure` is its exit status when it
/// did not succeed.
fn listed_entities<T: serde::de::DeserializeOwned>(
    kind: &str,
    failure: Option<&str>,
    stdout: &[u8],
) -> Result<Vec<T>, InitiativeError> {
    if let Some(status) = failure {
        return Err(InitiativeError::Persistence(format!("et list {kind} failed ({status})")));
    }
    serde_json::from_slice(stdout)
        .map_err(|e| InitiativeError::Invalid(format!("invalid et {kind} JSON: {e}")))
}

/// Read current intent without changing Tracker state or exposing its credentials.
pub async fn read_projection(repo: &Path) -> Result<IntentProjection, InitiativeError> {
    let mut projection = None;
    for path in PROJECTION_PATHS {
        let output = Command::new("git")
            .args(["show", &format!("HEAD:{path}")])
            .current_dir(repo)
            .output()
            .await
            .map_err(|e| InitiativeError::Persistence(format!("inspect intent projection: {e}")))?;
        projection = committed_projection(path, output.status.success(), &output.stdout)?;
        if projection.is_some() {
            break;
        }
    }
    let projection = match projection {
        Some(projection) => projection,
        None => IntentProjection {
            goals: read_entities(repo, "goals").await?,
            interactions: read_entities(repo, "interactions").await?,
            journeys: read_entities(repo, "journeys").await?,
        },
    };
    Ok(projection)
}

async fn read_entities<T: serde::de::DeserializeOwned>(
    repo: &Path,
    kind: &str,
) -> Result<Vec<T>, InitiativeError> {
    let output = Command::new("et")
        .args(["list", kind, "--all", "--json"])
        .current_dir(repo)
        .output()
        .await
        .map_err(|e| InitiativeError::Persistence(format!("read et {kind}: {e}")))?;
    let failure = (!output.status.success()).then(|| output.status.to_string());
    listed_entities(kind, failure.as_deref(), &output.stdout)
}

fn parse_reference(from: &str) -> Result<Vec<&str>, InitiativeError> {
    let parts: Vec<_> = from.split(':').collect();
    if parts.len() != 3
        || parts[0] != "et"
        || !matches!(parts[1], "goal" | "journey")
        || parts[2].is_empty()
    {
        return Err(InitiativeError::Invalid(
            "--from must be et:goal:<id> or et:journey:<id>".into(),
        ));
    }
    Ok(parts)
}

/// Convert current intent into candidates. Project assignment and audits await steering.
pub fn derive_from_projection(
    projection: &IntentProjection,
    from: &str,
    projects: Vec<String>,
) -> Result<Initiative, InitiativeError> {
    if let Some(pin) = PublicationRef::parse(from)? {
        let mut initiative =
            derive_from_projection(projection, &format!("et:journey:{}", pin.journey), projects)?;
        if initiative.members.len() != 1 || initiative.members[0].name != pin.interaction {
            return Err(InitiativeError::Invalid(
                "expected only the selected published journey interaction".into(),
            ));
        }
        initiative.name =
            format!("{}-publication-{}-{}", pin.journey, pin.version, pin.interaction);
        // A later publication can activate its own campaign while the old record survives.
        initiative.members[0].name = format!("{}-work", initiative.name);
        initiative.intent_revision = hex::encode(Sha256::digest(
            serde_json::to_vec(projection)
                .map_err(|error| InitiativeError::Invalid(error.to_string()))?,
        ));
        initiative.validate()?;
        return Ok(initiative);
    }
    let parts = parse_reference(from)?;
    let selected_journey = if parts[1] == "journey" {
        Some(projection.journeys.iter().find(|j| j.id == parts[2]).ok_or_else(|| {
            InitiativeError::NotFound(format!("et journey '{}' not found", parts[2]))
        })?)
    } else {
        None
    };
    let goal_id = selected_journey.map_or(parts[2], |j| j.goal.as_str());
    let goal = projection
        .goals
        .iter()
        .find(|g| g.id == goal_id)
        .ok_or_else(|| InitiativeError::NotFound(format!("et goal '{goal_id}' not found")))?;
    let mut interactions: Vec<_> = projection
        .interactions
        .iter()
        .filter(|i| {
            matches!(i.state.as_str(), "create" | "update" | "delete")
                && (i.goals.iter().any(|g| g == goal_id) || i.goal.as_deref() == Some(goal_id))
                && selected_journey.is_none_or(|j| j.steps.contains(&i.id))
        })
        .collect();
    interactions.sort_by_key(|i| (i.priority, &i.id));
    let journeys: Vec<_> = projection
        .journeys
        .iter()
        .filter(|j| {
            j.goal == goal_id && selected_journey.is_none_or(|selected| selected.id == j.id)
        })
        .collect();
    let mut members: Vec<_> = interactions
        .iter()
        .map(|i| InitiativeMember {
            kind: MemberKind::Candidate,
            name: i.id.clone(),
            after: vec![],
            intent_ref: Some(format!("et:interaction:{}", i.id)),
            description: Some(i.description.clone()),
            intent_state: Some(i.state.clone()),
            audit_finding_id: None,
        })
        .collect();
    for journey in &journeys {
        let mut previous: Option<String> = None;
        for step in &journey.steps {
            if let Some(member) = members.iter_mut().find(|m| m.name == *step) {
                if let Some(previous) = &previous
                    && !member.after.contains(previous)
                {
                    member.after.push(previous.clone());
                }
                previous = Some(step.clone());
            }
        }
    }
    let mut intent_refs = vec![format!("et:goal:{goal_id}")];
    intent_refs.extend(interactions.iter().map(|i| format!("et:interaction:{}", i.id)));
    intent_refs.extend(journeys.iter().map(|j| format!("et:journey:{}", j.id)));
    let mut done_evidence = vec![];
    if !goal.success_criteria.trim().is_empty() {
        done_evidence.push(DoneEvidence::Review {
            statement: goal.success_criteria.clone(),
        });
    }
    done_evidence.extend(interactions.iter().map(|i| DoneEvidence::Review {
        statement: i.description.clone(),
    }));
    if done_evidence.is_empty() {
        done_evidence.push(DoneEvidence::Review {
            statement: goal.description.clone(),
        });
    }
    let outcome = if goal.success_criteria.trim().is_empty() {
        goal.description.clone()
    } else {
        format!("{}\nSuccess criteria: {}", goal.description, goal.success_criteria)
    };
    let initiative =
        derived_definition(parts[2], outcome, intent_refs, projects, members, done_evidence);
    initiative.validate()?;
    Ok(initiative)
}

fn derived_definition(
    name: &str,
    outcome: String,
    intent_refs: Vec<String>,
    projects: Vec<String>,
    members: Vec<InitiativeMember>,
    done_evidence: Vec<DoneEvidence>,
) -> Initiative {
    Initiative {
        recovery: None,
        name: name.into(),
        outcome,
        created_at: None,
        intent_refs,
        projects,
        brief: None,
        members,
        done_evidence,
        budget: InitiativeBudget::default(),
        authorized_by: None,
        agent_provider: None,
        providers: crate::gateway::StageProviders::default(),
        status: InitiativeStatus::Staged,
        owner_decisions: vec![],
        status_notes: vec![],
        open_questions: vec![],
        deferred_questions: vec![],
        derive_source: None,
        provider_pairings: vec![],
        holds: vec![],
        milestones: vec![],
        task_dispatches: vec![],
        reservations: vec![],
        steering: None,
        steering_history: vec![],
        pending_actions: vec![],
        close_proposals: vec![],
        steering_enabled: false,
        intent_revision: String::new(),
        work_admissions: vec![],
        pairing_base_cycles: None,
        integration_results: vec![],
        completion_proposal: None,
        completion_confirmation: None,
        completion_receipts: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn projection() -> IntentProjection {
        serde_json::from_value(serde_json::json!({"goals":[{"id":"outcome","description":"User succeeds","success_criteria":"User can finish"}],"interactions":[
            {"id":"second","description":"Second","state":"update","priority":2,"goals":["outcome"]},
            {"id":"first","description":"First","state":"create","priority":1,"goals":["outcome"]},
            {"id":"remove","description":"Remove old behavior","state":"delete","priority":3,"goals":["outcome"]},
            {"id":"done","description":"Already there","state":"created","priority":0,"goals":["outcome"]},
            {"id":"unapproved","description":"Not approved","state":"plan","priority":0,"goals":["outcome"]}
        ],"journeys":[{"id":"path","goal":"outcome","steps":["first","done","second"]}]})).unwrap()
    }

    #[test]
    fn goal_derivation_keeps_priority_intent_and_journey_dependencies() {
        let initiative =
            derive_from_projection(&projection(), "et:goal:outcome", vec!["p".into()]).unwrap();
        assert_eq!(
            initiative.members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["first", "second", "remove"]
        );
        assert_eq!(initiative.members[1].after, ["first"]);
        assert!(initiative.members.iter().all(|m| m.kind == MemberKind::Candidate));
        assert!(initiative.outcome.contains("User can finish"));
        assert_eq!(initiative.done_evidence.len(), 4);
        assert!(initiative.intent_refs.contains(&"et:journey:path".into()));
    }

    #[test]
    fn journey_derivation_stages_only_its_intent_steps() {
        let initiative =
            derive_from_projection(&projection(), "et:journey:path", vec!["p".into()]).unwrap();
        assert_eq!(initiative.members.len(), 2);
        assert_eq!(initiative.name, "path");
        assert!(derive_from_projection(&projection(), "goal:outcome", vec!["p".into()]).is_err());
        assert!(
            derive_from_projection(&projection(), "et:goal:missing", vec!["p".into()]).is_err()
        );
    }

    #[tokio::test]
    #[ignore = "integration: real git"]
    async fn committed_projection_is_used_even_without_et_configuration() {
        let repo = tempfile::tempdir().unwrap();
        for args in [
            &["init"][..],
            &["config", "user.name", "Test"],
            &["config", "user.email", "test@example.invalid"],
        ] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(repo.path())
                    .output()
                    .await
                    .unwrap()
                    .status
                    .success()
            );
        }
        crate::files::create_dir(repo.path().join(".et")).unwrap();
        crate::files::write(
            repo.path().join(".et/projection.json"),
            serde_json::to_vec(&projection()).unwrap(),
        )
        .unwrap();
        assert!(
            Command::new("git")
                .args(["add", ".et/projection.json"])
                .current_dir(repo.path())
                .output()
                .await
                .unwrap()
                .status
                .success()
        );
        assert!(
            Command::new("git")
                .args(["commit", "-m", "Project intent"])
                .current_dir(repo.path())
                .output()
                .await
                .unwrap()
                .status
                .success()
        );
        // An uncommitted edit must not alter the committed source of intent.
        crate::files::write(repo.path().join(".et/projection.json"), "invalid working tree")
            .unwrap();
        assert_eq!(
            derive(repo.path(), "et:goal:outcome", vec!["p".into()])
                .await
                .unwrap()
                .members
                .len(),
            3
        );
    }

    #[test]
    fn a_commit_without_the_file_has_no_projection_and_the_next_path_is_tried() {
        assert!(
            committed_projection(PROJECTION_PATHS[0], false, b"fatal: no path")
                .unwrap()
                .is_none()
        );
        let text = serde_json::to_vec(&projection()).unwrap();
        let found = committed_projection(PROJECTION_PATHS[1], true, &text).unwrap().unwrap();
        assert_eq!(serde_json::to_vec(&found).unwrap(), text);
    }

    #[test]
    fn a_malformed_committed_projection_is_an_error_naming_its_path() {
        let error = committed_projection(".et/projection.json", true, b"not json").unwrap_err();
        assert!(
            matches!(&error, InitiativeError::Invalid(text) if text.contains(".et/projection.json"))
        );
    }

    #[test]
    fn a_failed_et_listing_is_an_error_and_never_an_empty_list() {
        let failed = listed_entities::<serde_json::Value>("goals", Some("exit status: 2"), b"[]");
        assert!(matches!(
            failed,
            Err(InitiativeError::Persistence(text)) if text == "et list goals failed (exit status: 2)"
        ));
        assert!(listed_entities::<serde_json::Value>("goals", None, b"{").is_err());
        assert_eq!(
            listed_entities::<serde_json::Value>("goals", None, b"[]").unwrap(),
            Vec::<serde_json::Value>::new()
        );
    }
}
