//! Check the numbered screenplay against Tracker's saved browser checkpoints.
use foundry_sdk::initiative::derive::PublicationRef;
use serde_json::Value;
use tonic::Status;

pub(super) fn verify(
    publication: &Value,
    runs: &Value,
    from: &str,
    execution: &str,
    revision: &str,
) -> Result<(), Status> {
    let pin = PublicationRef::parse(from).ok().flatten().ok_or_else(|| {
        Status::failed_precondition("journey evidence requires a numbered publication")
    })?;
    if publication["version"] != pin.version || revision.trim().is_empty() {
        return Err(Status::failed_precondition(
            "expected the original publication and reviewed revision",
        ));
    }
    if execution.len() != 36 || uuid::Uuid::parse_str(execution).is_err() {
        return Err(Status::invalid_argument("expected a journey execution UUID"));
    }
    let Some(journey) = publication["snapshot"]["journeys"]
        .as_array()
        .and_then(|items| items.iter().find(|j| j["id"] == pin.journey))
    else {
        return Err(Status::failed_precondition("the publication has no matching journey"));
    };
    let runs = runs
        .as_array()
        .ok_or_else(|| Status::failed_precondition("expected journey runs by viewport"))?;
    let mut sizes = std::collections::HashSet::new();
    for run in runs {
        if !run["execution_id"]
            .as_str()
            .is_some_and(|id| id.eq_ignore_ascii_case(execution))
        {
            return Err(Status::failed_precondition("journey run belongs to another execution"));
        }
        if run["revision"] != revision {
            return Err(Status::failed_precondition(
                "journey run revision differs from the reviewed revision",
            ));
        }
        let size = run["viewport_key"].as_str().unwrap_or_default();
        if !matches!(size, "desktop" | "tablet" | "mobile")
            || !sizes.insert(size)
            || run["journey_id"] != pin.journey
            || !matches_link(run, journey)
        {
            return Err(Status::failed_precondition(
                "journey run does not match the published actor, journey and viewport",
            ));
        }
        check_steps(run, journey, pin.interaction)?;
    }
    if sizes.is_empty() {
        return Err(Status::failed_precondition("no current journey run for that execution"));
    }
    Ok(())
}

// The v1 CLI exposes the actor only in the owner's link. Tracker IDs use
// letters, digits, underscores and hyphens, which need no URL decoding.
fn matches_link(run: &Value, journey: &Value) -> bool {
    let Some(query) = run["web_url"].as_str().and_then(|url| url.split_once('?')).map(|(_, q)| q)
    else {
        return false;
    };
    [
        ("actor", &journey["actor"]),
        ("journey", &journey["id"]),
        ("viewport", &run["viewport_key"]),
    ]
    .iter()
    .all(|(key, expected)| {
        let mut values = query
            .split('&')
            .filter_map(|part| part.split_once('='))
            .filter_map(|(name, value)| (name == *key).then_some(value));
        values.next().is_some_and(|value| !value.is_empty() && *expected == value)
            && values.next().is_none()
    })
}

fn check_steps(run: &Value, journey: &Value, interaction: &str) -> Result<(), Status> {
    let mut illustrated = false;
    let mut last = 0;
    let steps = run["steps"]
        .as_array()
        .ok_or_else(|| Status::failed_precondition("missing journey checkpoints"))?;
    for step in steps {
        let position = step["position"]
            .as_u64()
            .and_then(|p| usize::try_from(p).ok())
            .unwrap_or_default();
        if position <= last
            || !step["interaction_id"].is_string()
            || journey["steps"][position - 1] != step["interaction_id"]
        {
            return Err(Status::failed_precondition(
                "journey checkpoint differs from the published step",
            ));
        }
        last = position;
        if step["result"] != "passed" {
            return Err(Status::failed_precondition(
                "the journey includes an unsuccessful checkpoint",
            ));
        }
        illustrated |= step["interaction_id"] == interaction && step["has_image"] == true;
    }
    if !illustrated {
        return Err(Status::failed_precondition(
            "the selected interaction needs a passing checkpoint with a screenshot",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SOURCE: &str = "et:publication:7:journey:travel:interaction:search";
    const EXECUTION: &str = "1bf43e1f-b8b0-4276-9eac-201692aea50d";
    const REVISION: &str = "0123456789012345678901234567890123456789";

    // Same repeated interaction and one-based positions as Tracker's
    // JourneyRunControllerTest. The CLI excludes actor_id from SavedRun.
    fn publication() -> Value {
        json!({"version":7,"snapshot":{"journeys":[{"id":"travel","actor":"guest","steps":["search","book","search"]}]}})
    }

    fn run(size: &str) -> Value {
        json!({"journey_id":"travel","revision":REVISION,"viewport_key":size,
          "execution_id":EXECUTION,"web_url":format!("http://localhost/products/1?view=journeys&actor=guest&viewport={size}&journey=travel"),
          "steps":[{"position":3,"interaction_id":"search","result":"passed","test":"search.results","has_image":true}]})
    }

    #[test]
    fn accepts_sparse_evidence_at_a_repeated_interaction_in_each_captured_size() {
        let runs = json!([run("desktop"), run("mobile")]);
        verify(&publication(), &runs, SOURCE, EXECUTION, REVISION).unwrap();
        assert!(verify(&publication(), &runs, SOURCE, EXECUTION, "stale").is_err());
        assert!(verify(&publication(), &runs, SOURCE, "invalid", REVISION).is_err());
        assert!(verify(&publication(), &runs, "et:journey:travel", EXECUTION, REVISION).is_err());
        assert!(
            verify(&publication(), &runs, &SOURCE.replace('7', "8"), EXECUTION, REVISION).is_err()
        );
        assert!(verify(&publication(), &json!([]), SOURCE, EXECUTION, REVISION).is_err());
    }

    #[test]
    fn another_passing_viewport_cannot_mask_bad_evidence() {
        for (field, value) in [
            ("/revision", json!("other")),
            ("/execution_id", json!("different")),
            ("/viewport_key", json!("desktop")),
            ("/journey_id", json!("other")),
            (
                "/web_url",
                json!("http://localhost/?journey=travel&viewport=mobile&actor=staff"),
            ),
            ("/steps/0/has_image", json!(false)),
            ("/steps/0/position", json!(0)),
            ("/steps/0/position", json!(2)),
            ("/steps/0/result", json!("failed")),
            ("/steps/0/result", json!("skipped")),
            (
                "/steps",
                json!([{"position":2,"interaction_id":"book","result":"passed","has_image":true}]),
            ),
        ] {
            let mut other = run("mobile");
            *other.pointer_mut(field).unwrap() = value;
            let runs = json!([run("desktop"), other]);
            assert!(verify(&publication(), &runs, SOURCE, EXECUTION, REVISION).is_err(), "{field}");
        }
    }
}
