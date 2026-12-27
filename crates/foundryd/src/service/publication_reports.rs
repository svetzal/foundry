//! Publish only confirmed, numbered initiative progress. A single worker owns
//! delivery. No campaign-store lock spans a Tracker operation.
mod summary;
pub(super) use summary::reviewed_revision;

use anyhow::{Result, ensure};
use foundry_sdk::{
    campaign::CampaignStore,
    event::EventType,
    files,
    initiative::{
        Initiative,
        derive::{PublicationRef, derive_from_projection},
    },
    work_item::WorkItemStore,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};
use tokio::{
    process::Command,
    sync::broadcast::error::RecvError,
    time::{MissedTickBehavior, interval, timeout},
};

impl super::FoundryService {
    pub fn start_publication_reports(&self) {
        let path = self.campaigns_path.clone();
        let ledger_path = self.work_items_path.clone();
        let mut events = self.ctx.event_tx.subscribe();
        tokio::spawn(async move {
            let mut retry = interval(Duration::from_secs(60));
            retry.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = retry.tick() => {},
                    event = events.recv() => match event {
                        Err(RecvError::Closed) => break,
                        Err(RecvError::Lagged(_)) => (),
                        Ok(event) if matches!(event.event_type,EventType::InitiativeAdded |
                            EventType::InitiativeDecided | EventType::InitiativeCompleted |
                            EventType::InitiativeCancelled | EventType::InitiativeSteered |
                            EventType::WorkItemSettled | EventType::FindingRecorded | EventType::InitiativeOwnerActionRecorded) => (),
                        Ok(_) => continue,
                    },
                }
                if let Err(error) = publish(&path, &ledger_path).await {
                    tracing::warn!(%error,"could not load publication work");
                }
            }
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Report {
    run_id: String,
    status: String,
    summary: String,
    #[serde(default)]
    revision: Option<String>,
    #[serde(default)]
    execution_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Delivery {
    report: Report,
    confirmed: bool,
}

impl Delivery {
    fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("tmp");
        files::write_synced(&tmp, serde_json::to_vec(self)?)?;
        files::rename(tmp, path)?;
        Ok(())
    }
}

async fn publish(path: &Path, ledger_path: &Path) -> Result<()> {
    let store = CampaignStore::load(path)?;
    if !store.initiatives.iter().any(|i| i.derive_source.is_some()) {
        return Ok(());
    }
    let ledger = WorkItemStore::load(ledger_path)?;
    for initiative in &store.initiatives {
        if let Some(source) = &initiative.derive_source
            && let Ok(Some(pin)) = PublicationRef::parse(&source.from)
            && let Err(error) =
                deliver(path, &store, &ledger, initiative, &pin, Path::new(&source.repo)).await
        {
            tracing::warn!(initiative=%initiative.name,%error,"Tracker report unconfirmed; will retry");
        }
    }
    Ok(())
}

async fn deliver(
    path: &Path,
    store: &CampaignStore,
    ledger: &WorkItemStore,
    initiative: &Initiative,
    pin: &PublicationRef<'_>,
    repo: &Path,
) -> Result<()> {
    let findings = store.list_findings(&initiative.name)?;
    let (status, summary, revision) = summary::describe(initiative, &findings, store, ledger);
    let identity =
        serde_json::to_vec(&(&initiative.name, &initiative.derive_source, initiative.created_at))?;
    let digest = Sha256::digest(identity);
    let run_id = format!("foundry-{}", uuid::Uuid::from_slice(&digest[..16])?);
    let receipt_path = path.with_file_name(format!("{run_id}.json"));
    let desired = Report {
        run_id,
        status: status.into(),
        summary: format!("{}: {summary}", pin.interaction),
        execution_id: revision.as_ref().and_then(|_| {
            initiative.completion_confirmation.as_ref()?.journey_execution_id.clone()
        }),
        revision,
    };
    flush(&receipt_path, desired, |report| async move {
        let bytes = et(repo, &pin.args()).await?;
        let projection = pin.decode(&bytes)?;
        let source = initiative
            .derive_source
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing Tracker source"))?;
        let original =
            derive_from_projection(&projection, &source.from, initiative.projects.clone())?;
        ensure!(
            !initiative.intent_revision.is_empty()
                && original.intent_revision == initiative.intent_revision,
            "Tracker publication differs from the original"
        );
        let mut args = vec![
            "publications".into(),
            "report".into(),
            pin.version.to_string(),
            "--run-id".into(),
            report.run_id.clone(),
            "--status".into(),
            report.status.clone(),
            "--summary".into(),
            report.summary.clone(),
            "--json".into(),
        ];
        if let Some(revision) = &report.revision {
            args.extend(["--revision".into(), revision.clone()]);
        }
        if let Some(execution) = &report.execution_id {
            args.extend(["--execution-id".into(), execution.clone()]);
        }
        let response = et(repo, &args).await?;
        receipt(&response, pin.journey, &report)
    })
    .await
}

fn receipt(bytes: &[u8], journey: &str, expected: &Report) -> Result<Report> {
    let value: serde_json::Value = serde_json::from_slice(bytes)?;
    if expected.execution_id.is_some() {
        ensure!(
            value["evidence"].as_array().is_some_and(|items| items.iter().any(
                |item| item["journey_id"] == journey
                    && item["available"] == true
                    && item["revision"].as_str() == expected.revision.as_deref()
            )),
            "Tracker did not attach the reviewed journey"
        );
    }
    serde_json::from_value(value).map_err(|_| anyhow::anyhow!("invalid Tracker receipt"))
}

async fn et(repo: &Path, args: &[String]) -> Result<Vec<u8>> {
    let output = timeout(
        Duration::from_secs(20),
        Command::new("et").args(args).current_dir(repo).kill_on_drop(true).output(),
    )
    .await??;
    ensure!(output.status.success(), "Tracker command failed");
    Ok(output.stdout)
}

async fn flush<F: Future<Output = Result<Report>>>(
    path: &Path,
    desired: Report,
    mut send: impl FnMut(Report) -> F,
) -> Result<()> {
    let previous = match files::read_to_string(path) {
        Ok(text) => Some(serde_json::from_str::<Delivery>(&text)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(mut last) = previous {
        ensure!(last.report.run_id == desired.run_id, "wrong publication run");
        if !last.confirmed {
            ensure!(send(last.report.clone()).await? == last.report, "Tracker receipt mismatch");
            last.confirmed = true;
            last.save(path)?;
        }
        if last.report == desired || matches!(last.report.status.as_str(), "completed" | "failed") {
            return Ok(());
        }
    }
    let mut next = Delivery {
        report: desired,
        confirmed: false,
    };
    next.save(path)?;
    ensure!(send(next.report.clone()).await? == next.report, "Tracker receipt mismatch");
    next.confirmed = true;
    next.save(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundry_sdk::test_support::MemoryDir;

    fn report(status: &str) -> Report {
        Report {
            run_id: "foundry-test".into(),
            status: status.into(),
            summary: format!("Test {status}"),
            revision: None,
            execution_id: None,
        }
    }

    #[test]
    fn journey_receipt_requires_available_evidence_on_the_reviewed_revision() {
        let mut expected = report("completed");
        expected.execution_id = Some("selected".into());
        expected.revision = Some("reviewed".into());
        let mut value = serde_json::to_value(&expected).unwrap();
        let read =
            |v: &serde_json::Value| receipt(&serde_json::to_vec(v).unwrap(), "browse", &expected);
        assert!(read(&value).is_err());
        value["evidence"] =
            serde_json::json!([{"journey_id":"browse","revision":"reviewed","available":true}]);
        assert_eq!(read(&value).unwrap(), expected);
        for (key, wrong) in [
            ("available", serde_json::json!(false)),
            ("revision", serde_json::json!("other")),
            ("journey_id", serde_json::json!("checkout")),
        ] {
            let mut mismatched = value.clone();
            mismatched["evidence"][0][key] = wrong;
            assert!(read(&mismatched).is_err());
        }
    }

    #[tokio::test]
    async fn lost_receipt_replays_the_exact_request_before_newer_evidence() {
        let dir = MemoryDir::new();
        let path = dir.path().join("delivery.json");
        let mut accepted = Vec::new();
        let mut lost = true;
        let mut tracker = |request: Report| {
            if accepted.last() != Some(&request) {
                accepted.push(request.clone());
            }
            if std::mem::take(&mut lost) {
                return std::future::ready(Err(anyhow::anyhow!("connection dropped")));
            }
            std::future::ready(Ok(request))
        };
        assert!(flush(&path, report("running"), &mut tracker).await.is_err());
        flush(&path, report("blocked"), &mut tracker).await.unwrap();
        flush(&path, report("blocked"), |_| async { anyhow::bail!("duplicate") })
            .await
            .unwrap();
        flush(&path, report("completed"), &mut tracker).await.unwrap();
        flush(&path, report("running"), |_| async { anyhow::bail!("terminal run reopened") })
            .await
            .unwrap();
        assert_eq!(accepted, [report("running"), report("blocked"), report("completed")]);
    }

    #[tokio::test]
    async fn an_unconfirmed_revision_cannot_displace_pending_evidence() {
        let dir = MemoryDir::new();
        let path = dir.path().join("delivery.json");
        let mut completed = report("completed");
        completed.revision = Some("verified".into());
        assert!(
            flush(&path, completed.clone(), |_| async { Ok(report("completed")) })
                .await
                .is_err()
        );
        let mut accepted = None;
        flush(&path, report("running"), |request| {
            accepted = Some(request.clone());
            std::future::ready(Ok(request))
        })
        .await
        .unwrap();
        assert_eq!(accepted, Some(completed));
    }
}
