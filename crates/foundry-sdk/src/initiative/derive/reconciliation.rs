//! Compare published snapshots, never the draft or mutable implementation reports.

use super::{InitiativeError, PublicationRef};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Change {
    Unrelated,
    Reconsider,
    Withdrawn,
}

#[derive(Deserialize)]
struct Publication {
    version: u64,
    snapshot: Snapshot,
}

#[derive(Deserialize)]
struct Snapshot {
    interactions: Vec<Value>,
    journeys: Vec<Value>,
    goals: Vec<Value>,
    #[serde(default)]
    actors: Vec<Value>,
    #[serde(default)]
    charter: Value,
}

fn invalid() -> InitiativeError {
    InitiativeError::Invalid("invalid or ambiguous published Tracker scope".into())
}

fn snapshot(bytes: &[u8], version: u64) -> Result<Snapshot, InitiativeError> {
    let publication: Publication = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if publication.version != version {
        return Err(invalid());
    }
    Ok(publication.snapshot)
}

fn find<'a>(records: &'a [Value], id: &str) -> Result<Option<&'a Value>, InitiativeError> {
    let mut found = None;
    for record in records {
        let key = record["id"].as_str().filter(|s| !s.is_empty()).ok_or_else(invalid)?;
        if key == id && found.replace(record).is_some() {
            return Err(invalid());
        }
    }
    Ok(found)
}

fn contains(ids: &Value, id: &str) -> Result<bool, InitiativeError> {
    let ids = ids.as_array().ok_or_else(invalid)?;
    if !ids.iter().all(Value::is_string) {
        return Err(invalid());
    }
    Ok(ids.iter().any(|value| value == id))
}

fn revoked(before: &Value, after: &Value) -> bool {
    matches!(after["state"].as_str(), Some("plan" | "discarded" | "deleted"))
        || (after["state"] == "delete" && before["state"] != "delete")
}

/// Compare every later checkpoint to the original authorization. A change to
/// another step's implementation alone does not redefine the selected step.
pub fn compare(
    pin: &PublicationRef<'_>,
    original: &[u8],
    later: &[u8],
    version: u64,
) -> Result<Change, InitiativeError> {
    if version <= pin.version {
        return Err(invalid());
    }
    let old = snapshot(original, pin.version)?;
    let new = snapshot(later, version)?;
    let item = find(&old.interactions, pin.interaction)?.ok_or_else(invalid)?;
    let journey = find(&old.journeys, pin.journey)?.ok_or_else(invalid)?;
    let goal_id = journey["goal"].as_str().ok_or_else(invalid)?;
    let goal = find(&old.goals, goal_id)?.ok_or_else(invalid)?;
    if !contains(&journey["steps"], pin.interaction)?
        || !contains(&item["goals"], goal_id)?
        || !matches!(item["state"].as_str(), Some("create" | "update" | "delete"))
    {
        return Err(invalid());
    }

    let (Some(next), Some(route), Some(outcome)) = (
        find(&new.interactions, pin.interaction)?,
        find(&new.journeys, pin.journey)?,
        find(&new.goals, goal_id)?,
    ) else {
        return Ok(Change::Withdrawn);
    };
    if (item["state"] == "delete" && matches!(next["state"].as_str(), Some("create" | "update")))
        || revoked(item, next)
        || revoked(journey, route)
        || revoked(goal, outcome)
        || !contains(&route["steps"], pin.interaction)?
        || !contains(&next["goals"], goal_id)?
    {
        return Ok(Change::Withdrawn);
    }
    if !matches!(next["state"].as_str(), Some("create" | "update" | "delete" | "created")) {
        return Err(invalid());
    }
    let mut changed =
        item != next || journey != route || goal != outcome || old.charter != new.charter;
    for actor in [&journey["actor"], &item["performed_by"]] {
        if actor.is_null() {
            continue;
        }
        let id = actor.as_str().ok_or_else(invalid)?;
        let before = find(&old.actors, id)?.ok_or_else(invalid)?;
        let Some(after) = find(&new.actors, id)? else {
            return Ok(Change::Withdrawn);
        };
        if revoked(before, after) {
            return Ok(Change::Withdrawn);
        }
        // Tracker also lists every other goal for this actor.
        changed |= ["name", "description", "state"]
            .iter()
            .any(|field| before[*field] != after[*field]);
    }
    Ok(if changed {
        Change::Reconsider
    } else {
        Change::Unrelated
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn publication(version: u64) -> Value {
        json!({"version":version,"snapshot":{
            "actors":[{"id":"client","name":"Client","goals":["available"]}],
            "goals":[{"id":"available","description":"Keep my app available"}],
            "journeys":[{"id":"inspect","actor":"client","goal":"available","steps":["login","services"],"narrative":"Read"}],
            "interactions":[
                {"id":"login","description":"Sign in","state":"create"},
                {"id":"services","state":"create","goals":["available"],"performed_by":"client",
                 "description":"See storage","examples":[{"thens":["Show unknown"]}]}
            ]
        }})
    }

    fn review(later: &Value) -> Result<Change, InitiativeError> {
        let pin = PublicationRef {
            version: 7,
            journey: "inspect",
            interaction: "services",
        };
        compare(&pin, publication(7).to_string().as_bytes(), later.to_string().as_bytes(), 8)
    }

    #[test]
    fn other_work_for_the_same_actor_does_not_interrupt_delivery() {
        let mut later = publication(8);
        later["reports"] = json!([{"status":"running"}]);
        later["snapshot"]["interactions"][0]["description"] = "Login with email".into();
        later["snapshot"]["actors"][0]["goals"] = json!(["available", "bill"]);
        assert_eq!(review(&later).unwrap(), Change::Unrelated);
    }

    #[test]
    fn changed_experience_or_examples_need_reconsideration() {
        for path in [
            "/actors/0/name",
            "/goals/0/description",
            "/journeys/0/narrative",
            "/interactions/1/description",
            "/interactions/1/examples/0/thens/0",
        ] {
            let mut later = publication(8);
            *later["snapshot"].pointer_mut(path).unwrap() = "Changed".into();
            assert_eq!(review(&later).unwrap(), Change::Reconsider, "{path}");
        }
    }

    #[test]
    fn withdrawal_wins_over_an_edit() {
        for (path, replacement) in [
            ("/interactions", json!([])),
            ("/journeys", json!([])),
            ("/goals", json!([])),
            ("/journeys/0/steps", json!(["login"])),
            ("/interactions/1/goals", json!([])),
            ("/interactions/1/state", json!("delete")),
            ("/interactions/1/state", json!("plan")),
        ] {
            let mut later = publication(8);
            later["snapshot"]["interactions"][1]["description"] = "Changed".into();
            *later["snapshot"].pointer_mut(path).unwrap() = replacement;
            assert_eq!(review(&later).unwrap(), Change::Withdrawn, "{path}");
        }
    }

    #[test]
    fn publishing_a_new_request_to_keep_an_item_withdraws_pending_deletion() {
        let pin = PublicationRef {
            version: 7,
            journey: "inspect",
            interaction: "services",
        };
        let mut old = publication(7);
        old["snapshot"]["interactions"][1]["state"] = "delete".into();
        let original = old.to_string();
        let mut later = old;
        later["version"] = 8.into();
        let check = |new: &Value| {
            compare(&pin, original.as_bytes(), new.to_string().as_bytes(), 8).unwrap()
        };
        assert_eq!(check(&later), Change::Unrelated);
        later["snapshot"]["interactions"][1]["state"] = "update".into();
        assert_eq!(check(&later), Change::Withdrawn);
    }

    #[test]
    fn invalid_publications_do_not_authorize_a_decision() {
        assert!(review(&publication(9)).is_err());
        let mut later = publication(8);
        later["snapshot"]["interactions"][0]["id"] = "services".into();
        assert!(review(&later).is_err());
        later["snapshot"]["interactions"] = Value::Null;
        assert!(review(&later).is_err());
    }
}
