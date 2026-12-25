//! Scope a Tracker publication to the interaction selected for this initiative.

use serde::Deserialize;
use serde_json::Value;

use super::{InitiativeError, IntentProjection, Interaction};

#[derive(Deserialize)]
struct Publication {
    version: u64,
    snapshot: Snapshot,
}

#[derive(Deserialize)]
struct Snapshot {
    goals: Vec<Value>,
    interactions: Vec<Value>,
    journeys: Vec<Value>,
}

fn invalid_json(error: &serde_json::Error) -> InitiativeError {
    InitiativeError::Invalid(format!("invalid Tracker publication: {error}"))
}

/// Read the numbered snapshot from `et publications show N --json`. Only the
/// selected interaction may become work. Keep its journey steps as context.
pub fn projection(
    bytes: &[u8],
    version: u64,
    interaction: &str,
) -> Result<IntentProjection, InitiativeError> {
    let publication: Publication =
        serde_json::from_slice(bytes).map_err(|error| invalid_json(&error))?;
    if version == 0 || publication.version != version {
        return Err(InitiativeError::Invalid(format!(
            "expected a numbered Tracker publication {version}, received {}",
            publication.version
        )));
    }
    let Snapshot {
        mut goals,
        interactions,
        mut journeys,
    } = publication.snapshot;
    let mut matching = interactions.into_iter().filter(|item| item["id"] == interaction);
    let Some(mut selected) = matching.next() else {
        return Err(InitiativeError::NotFound(format!(
            "interaction '{interaction}' missing from publication {version}"
        )));
    };
    if matching.next().is_some() {
        return Err(InitiativeError::Invalid(format!(
            "duplicate interaction '{interaction}' in publication {version}"
        )));
    }

    // Tracker serializes unset priority and success criteria as null.
    if selected["priority"].is_null() {
        selected["priority"] = 0.into();
    }
    let examples = selected["examples"].take();
    let mut item: Interaction =
        serde_json::from_value(selected).map_err(|error| invalid_json(&error))?;
    if !matches!(item.state.as_str(), "create" | "update" | "delete") {
        return Err(InitiativeError::Invalid(format!(
            "interaction '{interaction}' is not actionable in publication {version}"
        )));
    }
    if !examples.is_null() {
        let examples: Vec<Value> =
            serde_json::from_value(examples).map_err(|error| invalid_json(&error))?;
        if !examples.is_empty() {
            item.description.push_str("\nPublished examples: ");
            item.description.push_str(&Value::Array(examples).to_string());
        }
    }

    goals.retain(|goal| item.goals.iter().any(|id| goal["id"] == *id));
    for goal in &mut goals {
        if goal["success_criteria"].is_null() {
            goal["success_criteria"] = "".into();
        }
    }
    journeys.retain(|journey| {
        item.goals.iter().any(|id| journey["goal"] == *id)
            && journey["steps"]
                .as_array()
                .is_some_and(|steps| steps.iter().any(|s| s == interaction))
    });
    Ok(IntentProjection {
        goals: serde_json::from_value(Value::Array(goals)).map_err(|error| invalid_json(&error))?,
        interactions: vec![item],
        journeys: serde_json::from_value(Value::Array(journeys))
            .map_err(|error| invalid_json(&error))?,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::initiative::derive::derive_from_projection;

    fn publication() -> Value {
        json!({"version": 7, "snapshot": {
            "goals": [{"id":"available","description":"Keep my application available","success_criteria":null}],
            "interactions": [
                {"id":"login","state":"create","goals":["available"],"description":"Sign in"},
                {"id":"services","state":"update","goals":["available"],"description":"Check storage",
                 "priority":null,"examples":[{"actor":"client","goal":"available",
                    "givens":["No measurements"],"thens":["Show unknown"]}]},
                {"id":"resize","state":"plan","goals":["available"],"description":"Resize storage"}
            ],
            "journeys":[{"id":"inspect","goal":"available","steps":["login","services"]},
                        {"id":"other","goal":null,"steps":[]}]
        }})
    }

    #[test]
    fn restart_preserves_published_scope_and_rejects_replacement_evidence() {
        use crate::{
            campaign::CampaignStore,
            initiative::{DeriveSource, derive::PublicationRef},
        };
        let from = "et:publication:7:journey:inspect:interaction:services";
        let pin = PublicationRef::parse(from).unwrap().unwrap();
        let snapshot = pin.decode(publication().to_string().as_bytes()).unwrap();
        let projects = vec!["sample".into()];
        let mut definition = derive_from_projection(&snapshot, from, projects.clone()).unwrap();
        definition.derive_source = Some(DeriveSource {
            repo: "sample".into(),
            from: from.into(),
        });
        let name = definition.name.clone();
        let mut store = CampaignStore::default();
        store.add_initiative(definition.clone(), &projects).unwrap();
        let mut restored = CampaignStore::from_json(&store.to_json().unwrap()).unwrap();
        assert!(restored.add_initiative(definition, &projects).is_err());
        let source = restored.initiative_view(&name).unwrap().derive_source.unwrap();
        assert_eq!(source.from, from);
        restored.refresh_derived_intent(&name, &snapshot).unwrap();
        let mut changed = snapshot.clone();
        changed.interactions[0].description = "Draft".into();
        assert!(restored.refresh_derived_intent(&name, &changed).is_err());
        let current = restored.initiative_view(&name).unwrap();
        assert_eq!(current.members.len(), 1);
        assert!(current.members[0].description.as_ref().unwrap().contains("Show unknown"));
        assert!(
            derive_from_projection(&snapshot, &from.replace("inspect", "other"), projects.clone())
                .is_err()
        );
        assert!(
            derive_from_projection(&snapshot, &from.replace("services", "login"), projects)
                .is_err()
        );
        for bad in ["latest", "0", "07"] {
            assert!(PublicationRef::parse(&from.replace('7', bad)).is_err());
        }
    }

    #[test]
    fn journey_context_and_examples_survive_without_admitting_other_work() {
        let snapshot = projection(publication().to_string().as_bytes(), 7, "services").unwrap();
        assert_eq!(snapshot.journeys[0].steps, ["login", "services"]);
        let initiative =
            derive_from_projection(&snapshot, "et:journey:inspect", vec!["p".into()]).unwrap();
        assert_eq!(initiative.members.len(), 1);
        let member = &initiative.members[0];
        assert_eq!(member.name, "services");
        assert_eq!(member.after, Vec::<String>::new());
        assert!(member.description.as_ref().unwrap().contains("Show unknown"));
    }

    #[test]
    fn only_an_unambiguous_actionable_interaction_in_the_requested_version_can_start() {
        let mut input = publication();
        let response = input.to_string();
        for (version, id) in [(8, "services"), (7, "resize"), (7, "absent")] {
            assert!(projection(response.as_bytes(), version, id).is_err());
        }
        input["snapshot"]["interactions"][0]["id"] = "services".into();
        assert!(projection(input.to_string().as_bytes(), 7, "services").is_err());
        assert!(projection(b"{}", 7, "services").is_err());
    }
}
