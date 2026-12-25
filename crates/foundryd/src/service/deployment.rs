//! Ask the configured installation which build answered this request.
//! Only the challenge goes over the wire. The endpoint must supply the
//! project, installation and revision independently of the journey runner.

use std::{collections::HashMap, process::Command};

use foundry_sdk::{files, paths};
use serde::Deserialize;
use tonic::{Status, codegen::http::Uri};

pub(super) fn observe(project: &str, installation: &str, revision: &str) -> Result<(), Status> {
    let config = files::read_to_string(paths::foundry_home().join("deployment-targets.json"))
        .map_err(|_| Status::failed_precondition("cannot read deployment targets"))?;
    let url = endpoint(&config, project, installation)?;
    let challenge = uuid::Uuid::new_v4().to_string();
    let unavailable = || Status::unavailable("could not observe the running deployment");
    let output = Command::new("curl")
        .args([
            "-q",
            "--silent",
            "--globoff",
            "--proto",
            "=https,http",
            "--noproxy",
            "127.0.0.1,::1",
            "--max-time",
            "10",
            "--max-filesize",
            "16384",
            "--write-out",
            "\n%{http_code}",
            "--url",
        ])
        .arg(format!("{url}?challenge={challenge}"))
        .output()
        .map_err(|_| unavailable())?;
    if !output.status.success() {
        return Err(unavailable());
    }
    verify(&output.stdout, project, installation, revision, &challenge)
}

fn endpoint(config: &str, project: &str, installation: &str) -> Result<String, Status> {
    // The label is visible in Tracker. The URL stays on the daemon.
    if !(1..=48).contains(&installation.len())
        || installation.starts_with('-')
        || installation.ends_with('-')
        || !installation
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err(Status::invalid_argument("expected a short lowercase installation slug"));
    }
    let invalid = || Status::failed_precondition("invalid deployment target configuration");
    let mut targets: HashMap<String, HashMap<String, String>> =
        serde_json::from_str(config).map_err(|_| invalid())?;
    let url = targets
        .get_mut(project)
        .and_then(|group| group.remove(installation))
        .ok_or_else(|| Status::failed_precondition("unknown deployment target for this project"))?;
    let uri = url.parse::<Uri>().map_err(|_| invalid())?;
    let authority = uri.authority().ok_or_else(invalid)?;
    let local = matches!(authority.host(), "127.0.0.1" | "[::1]");
    if url.contains(['?', '#', '\\'])
        || authority.as_str().contains('@')
        || authority.host().is_empty()
        || !(uri.scheme_str() == Some("https") || (local && uri.scheme_str() == Some("http")))
    {
        return Err(invalid());
    }
    Ok(url)
}

#[derive(Deserialize)]
struct Observation {
    project: String,
    installation: String,
    revision: String,
    challenge: String,
}

fn verify(
    response: &[u8],
    project: &str,
    installation: &str,
    revision: &str,
    challenge: &str,
) -> Result<(), Status> {
    let body = response
        .strip_suffix(b"\n200")
        .ok_or_else(|| Status::unavailable("deployment endpoint did not return HTTP 200"))?;
    let observed: Observation = serde_json::from_slice(body)
        .map_err(|_| Status::failed_precondition("invalid deployment observation"))?;
    if observed.challenge != challenge {
        return Err(Status::failed_precondition("deployment observation is not fresh"));
    }
    if observed.project != project || observed.installation != installation {
        return Err(Status::failed_precondition(
            "deployment observation belongs to another target",
        ));
    }
    if observed.revision != revision || revision.is_empty() {
        return Err(Status::failed_precondition(
            "running deployment differs from the reviewed revision",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_project_and_installation_select_a_daemon_owned_endpoint() {
        let config = r#"{"demo":{"primary":"https://demo.test/version","local-1":"http://127.0.0.1:4567","dev":"http://[::1]/identity"}}"#;
        for (label, expected) in [
            ("primary", "https://demo.test/version"),
            ("local-1", "http://127.0.0.1:4567"),
            ("dev", "http://[::1]/identity"),
        ] {
            assert_eq!(endpoint(config, "demo", label).unwrap(), expected);
        }
        assert!(endpoint(config, "other", "primary").is_err());
        assert!(endpoint(config, "demo", "missing").is_err());
        assert!(endpoint("{}", "demo", "primary").is_err());
        assert!(endpoint("invalid", "demo", "primary").is_err());
    }

    #[test]
    fn reject_private_labels_and_unsafe_endpoint_forms_without_echoing_them() {
        for label in [
            "",
            "API",
            "-dev",
            "dev-",
            "invalid\nlabel",
            "user@example.test",
            &"a".repeat(49),
        ] {
            let config = json!({"demo":{(label):"https://demo.test"}}).to_string();
            assert_eq!(
                endpoint(&config, "demo", label).unwrap_err().code(),
                tonic::Code::InvalidArgument
            );
        }
        for url in [
            "http://demo.test",
            "http://localhost",
            "http://127.0.0.1.demo.test",
            "http://demo.test@127.0.0.1",
            "https://user:secret@demo.test",
            "file:///etc",
            "/version",
            "https://demo.test?secret",
            "https://demo.test#secret",
            "https://demo.test\\other",
        ] {
            let config = json!({"demo":{"primary":url}}).to_string();
            let error = endpoint(&config, "demo", "primary").unwrap_err();
            assert!(!error.message().contains(url));
        }
    }

    #[test]
    fn only_a_fresh_successful_response_for_this_installation_and_build_counts() {
        let observed = json!({"project":"demo","installation":"primary","revision":"reviewed","challenge":"fresh"});
        let check = |body: &str| verify(body.as_bytes(), "demo", "primary", "reviewed", "fresh");
        assert!(check(&format!("{observed}\n200")).is_ok());
        for field in ["project", "installation", "revision", "challenge"] {
            let mut changed = observed.clone();
            changed[field] = json!("other");
            assert!(check(&format!("{changed}\n200")).is_err(), "{field}");
        }
        assert!(check(&format!("{observed}\n302")).is_err());
        assert!(check(&format!("{observed}\n500")).is_err());
        assert!(check("{}\n200").is_err());
        assert!(check("bad response\n200").is_err());
    }
}
