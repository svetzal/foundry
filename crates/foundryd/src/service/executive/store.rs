use std::{collections::BTreeMap, io::ErrorKind, path::PathBuf, sync::Arc};

use crate::proto::{ExecutiveInvestigation, ExecutiveUpdate};
use foundry_sdk::campaign::escalation::EscalationEvent;
use foundry_sdk::time::UtcDateTime;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify};
use tonic::Status;

/// Only the owner of the daemon's exclusive home lock may write this store.
#[derive(Clone)]
pub(in crate::service) struct Executive {
    path: PathBuf,
    gate: Arc<Mutex<()>>,
    pub(super) wake: Arc<Notify>,
    /// What each observed event id was in the event log: a campaign
    /// escalation, or `None` for any other event. Events never change, so an
    /// id is looked up once per daemon process.
    pub(super) escalations: Arc<Mutex<BTreeMap<String, Option<EscalationEvent>>>>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Record {
    pub view: ExecutiveInvestigation,
    #[serde(default)]
    pub finding: Option<super::findings::Finding>,
    /// Map each accepted reply to its queued history entry for exact retry detection.
    #[serde(default)]
    pub replies: BTreeMap<String, usize>,
    /// Written before dispatch, so a restart replays exactly the same admission.
    #[serde(default)]
    pub dispatch_ready: bool,
    /// Native recovery identifiers and cycle outcomes already considered for this campaign.
    #[serde(default)]
    pub recommended_recheck: Option<(String, [u8; 32])>,
    #[serde(default)]
    pub recovery_checks: Vec<(String, [u8; 32])>,
    #[serde(default)]
    pub diagnosed_target_failure: Option<String>,
    #[serde(default)]
    pub retry_count: u8,
    /// Await the next real maintenance item for this registered project.
    #[serde(default)]
    pub maintenance_project: Option<String>,
    #[serde(default)]
    pub retry_after: Option<UtcDateTime>,
    /// Persist the actual evidence before interpreting a diagnostic.
    #[serde(default)]
    pub probe: Option<String>,
}

impl Record {
    pub(super) fn queued(view: ExecutiveInvestigation) -> Self {
        let mut record = Self {
            view,
            ..Self::default()
        };
        record.update("queued", "Queued for investigation.".into());
        record
    }

    pub fn update(&mut self, state: &str, detail: String) {
        if self.view.state == state && self.view.updates.last().is_some_and(|u| u.detail == detail)
        {
            return;
        }
        state.clone_into(&mut self.view.state);
        self.view.updates.push(ExecutiveUpdate {
            at: UtcDateTime::now().to_rfc3339(),
            detail,
        });
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Journal {
    #[serde(default)]
    pub last_reconciliation: Option<(UtcDateTime, String)>,
    pub investigations: Vec<Record>,
}

impl Executive {
    pub(in crate::service) fn new(path: PathBuf) -> Self {
        Self {
            path,
            gate: Arc::default(),
            wake: Arc::default(),
            escalations: Arc::default(),
        }
    }

    async fn read(&self) -> Result<Journal, Status> {
        match foundry_sdk::files::nonblocking::read(&self.path).await {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| Status::data_loss(e.to_string()))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Journal::default()),
            Err(error) => Err(Status::internal(error.to_string())),
        }
    }

    pub(in crate::service) async fn list(&self) -> Result<Vec<ExecutiveInvestigation>, Status> {
        let mut views: Vec<_> = self
            .read()
            .await?
            .investigations
            .into_iter()
            .rev()
            .map(Record::display_view)
            .collect();
        // Keep work that needs a person visible above routine activity and history.
        views.sort_by_key(|v| match v.state.as_str() {
            "needs_attention" => 0,
            "queued" | "investigating" | "waiting" => 1,
            "failed" => 2,
            _ => 3,
        });
        Ok(views)
    }

    pub(super) async fn records(&self) -> Result<Vec<Record>, Status> {
        Ok(self.read().await?.investigations)
    }

    pub(super) async fn edit<T>(
        &self,
        change: impl FnOnce(&mut Vec<Record>) -> Result<(T, bool), Status>,
    ) -> Result<T, Status> {
        self.edit_journal(|journal| change(&mut journal.investigations)).await
    }

    pub(super) async fn edit_journal<T>(
        &self,
        change: impl FnOnce(&mut Journal) -> Result<(T, bool), Status>,
    ) -> Result<T, Status> {
        let _guard = self.gate.lock().await;
        let mut journal = self.read().await?;
        let (value, dirty) = change(&mut journal)?;
        if dirty {
            let temp = self.path.with_extension("json.tmp");
            let bytes =
                serde_json::to_vec(&journal).map_err(|e| Status::internal(e.to_string()))?;
            if let Some(parent) = self.path.parent() {
                foundry_sdk::files::nonblocking::create_dir_all(parent)
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?;
            }
            foundry_sdk::files::nonblocking::write(&temp, bytes)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
            foundry_sdk::files::nonblocking::rename(&temp, &self.path)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
        }
        Ok(value)
    }
}
