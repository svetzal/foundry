//! A reconciliation report is a sighting. An investigation belongs to a condition.
use super::{ExecutiveInvestigation, FoundryService, Record};
use foundry_sdk::{event::Event, payload::WorkReconcileCompletedPayload, time::UtcDateTime};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tonic::Status;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Finding {
    category: String,
    identity: String,
    pub detail: String,
    first_seen: UtcDateTime,
    last_seen: UtcDateTime,
    sightings: u64,
    pub revision: u64,
    pub resolved: bool,
    previous: String,
}

impl Record {
    pub(super) fn display_view(mut self) -> ExecutiveInvestigation {
        if let Some(f) = self.finding {
            self.view.finding = Some(crate::proto::ExecutiveFinding {
                category: f.category,
                identity: f.identity,
                first_seen: f.first_seen.to_rfc3339(),
                last_seen: f.last_seen.to_rfc3339(),
                sightings: f.sightings,
                resolved: f.resolved,
                previous_investigation: f.previous,
            });
        }
        self.view
    }
}

type Condition = (String, String, String);

fn reported_conditions(
    report: &WorkReconcileCompletedPayload,
    project: &str,
) -> BTreeMap<Condition, String> {
    let mut seen = BTreeMap::new();
    for f in &report.findings {
        if matches!(
            f.category.as_str(),
            "unresolved" | "broken_item" | "orphan_branch" | "orphan_worktree"
        ) {
            seen.insert(
                (f.project.clone(), f.category.clone(), f.identity.clone()),
                f.detail.clone(),
            );
        }
    }
    for error in &report.errors {
        seen.insert((project.to_owned(), "inspection_error".into(), error.clone()), error.clone());
    }
    seen
}

impl FoundryService {
    pub(super) async fn observe_reconciliation(&self, event: &Event) -> Result<(), Status> {
        let report: WorkReconcileCompletedPayload =
            event.parse_payload().map_err(|e| Status::invalid_argument(e.to_string()))?;
        let mut seen = reported_conditions(&report, &event.project);
        let at = event.occurred_at;
        let views = self
            .executive
            .edit_journal(|journal| {
                let cursor = (at, event.id.clone());
                if journal.last_reconciliation.as_ref().is_some_and(|last| last >= &cursor) {
                    return Ok((Vec::new(), false));
                }
                journal.last_reconciliation = Some(cursor);
                let mut changes = Vec::new();
                for r in &mut journal.investigations {
                    let Some(f) = &mut r.finding else { continue };
                    if f.resolved {
                        continue;
                    }
                    let key = (r.view.project.clone(), f.category.clone(), f.identity.clone());
                    if let Some(detail) = seen.remove(&key) {
                        f.last_seen = at;
                        f.sightings += 1;
                        if f.detail != detail {
                            f.detail.clone_from(&detail);
                            f.revision += 1;
                            r.view.instruction = instruction(&key, &detail);
                            r.retry_count = 0;
                            r.retry_after = None;
                            r.probe = None;
                            r.update("queued", format!("Reassess changed evidence: {detail}"));
                        }
                    } else if report.success && report.errors.is_empty() {
                        f.resolved = true;
                        r.update(
                            "completed",
                            "A complete reconciliation no longer reports this condition.".into(),
                        );
                    } else {
                        continue;
                    }
                    changes.push(r.view.clone());
                }
                for (key, detail) in seen {
                    let mut r = Record::queued(ExecutiveInvestigation {
                        id: uuid::Uuid::new_v4().to_string(),
                        instruction: instruction(&key, &detail),
                        origin: "observation".into(),
                        authority: "investigate".into(),
                        project: key.0.clone(),
                        ..Default::default()
                    });
                    let previous = journal
                        .investigations
                        .iter()
                        .rev()
                        .find(|p| {
                            p.view.project == key.0
                                && p.finding
                                    .as_ref()
                                    .is_some_and(|f| f.category == key.1 && f.identity == key.2)
                        })
                        .map(|p| p.view.id.clone())
                        .unwrap_or_default();
                    r.finding = Some(Finding {
                        category: key.1,
                        identity: key.2,
                        detail,
                        first_seen: at,
                        last_seen: at,
                        sightings: 1,
                        revision: 1,
                        resolved: false,
                        previous,
                    });
                    changes.push(r.view.clone());
                    journal.investigations.push(r);
                }
                Ok((changes, true))
            })
            .await?;
        for view in &views {
            self.announce_executive(view);
        }
        if views.iter().any(|v| v.state == "queued") {
            self.executive.wake.notify_one();
        }
        Ok(())
    }
}

fn instruction(key: &Condition, detail: &str) -> String {
    format!(
        "Assess the {} reconciliation finding for {} in {}. Use action report to explain the finding, or attention for a specific operator decision. Foundry monitors this condition on subsequent reconciliations.\n{}",
        key.1, key.2, key.0, detail
    )
}
