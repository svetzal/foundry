use std::{
    collections::BTreeMap,
    io::ErrorKind,
    path::PathBuf,
    sync::{Arc, PoisonError, RwLock},
};

use super::{
    care::{Care, Watch},
    heal::Standing,
    maintenance::RunFailure,
    wording,
};
use crate::proto::{ExecutiveInvestigation, ExecutiveQuestion, ExecutiveUpdate};
use foundry_sdk::{time::UtcDateTime, work_item::WorkItem};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify};
use tonic::Status;

/// Only the owner of the daemon's exclusive home lock may write this store.
#[derive(Clone)]
pub(in crate::service) struct Executive {
    path: PathBuf,
    gate: Arc<Mutex<()>>,
    pub(super) wake: Arc<Notify>,
    /// Why each failed maintenance run failed, by work item id. A stored
    /// trace never changes, so it is read once per daemon process.
    pub(super) run_failures: Arc<Mutex<BTreeMap<String, RunFailure>>>,
    /// Who holds each stopped item, as the last pass found it.
    watch: Arc<RwLock<Watch>>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Record {
    pub view: ExecutiveInvestigation,
    #[serde(default)]
    pub assessment_provider: Option<foundry_sdk::gateway::AgentProvider>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    /// What Foundry has done about an obligation it found itself.
    #[serde(default)]
    pub standing: Standing,
    /// The owner's accepted answer, until it has been carried out.
    #[serde(default)]
    pub answer: Option<Answer>,
    /// Map each accepted reply to its queued history entry for exact retry detection.
    #[serde(default)]
    pub replies: BTreeMap<String, usize>,
    /// The option and words of each accepted reply.
    #[serde(default)]
    pub said: BTreeMap<String, (String, String)>,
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
        let detail = if record.is_standing() {
            "Foundry found this and starts on it next."
        } else {
            "Queued for investigation."
        };
        record.update("queued", detail.into());
        record.upgraded()
    }

    pub(super) fn is_standing(&self) -> bool {
        self.view.origin == "standing"
    }

    /// An observation nobody has answered and no work has been linked to.
    pub(super) fn is_untouched_observation(&self) -> bool {
        self.view.origin == "observation"
            && self.view.target_id.is_empty()
            && self.view.work_item_id.is_empty()
            && self.replies.is_empty()
            && self.maintenance_project.is_none()
            && !self.dispatch_ready
    }

    /// Whether no earlier failure asks to wait longer.
    pub(super) fn is_due(&self) -> bool {
        self.retry_after.is_none_or(|at| at <= UtcDateTime::now())
    }

    pub(super) fn settle_retries(&mut self) {
        self.retry_count = 0;
        self.retry_after = None;
    }

    /// Wait for the owner's answer to `question`.
    pub(super) fn ask(&mut self, question: ExecutiveQuestion) {
        self.settle_retries();
        self.update("needs_attention", question.text.clone());
        self.view.question = Some(question);
    }

    /// Finish, saying what changed when something did.
    pub(super) fn complete(&mut self, detail: &str, outcome: Option<String>) {
        self.settle_retries();
        self.update("completed", detail.to_owned());
        self.view.outcome = outcome.unwrap_or_default();
    }

    /// A question belongs to `needs_attention` and an outcome to `completed`.
    fn keep_state_fields(&mut self) {
        if self.view.state != "completed" {
            self.view.outcome.clear();
        }
        if self.view.state != "needs_attention" {
            self.view.question = None;
        } else if self.view.question.is_none() {
            let detail = self.view.updates.last().map_or("", |update| update.detail.as_str());
            self.view.question = Some(wording::open_question(detail));
        }
    }

    /// Fill the fields a record written by an earlier version lacks.
    fn upgraded(mut self) -> Self {
        if self.view.kind.is_empty() {
            self.view.kind = match self.view.origin.as_str() {
                "observation" => "observation",
                "standing" => "repair",
                _ => "instruction",
            }
            .into();
        }
        if self.view.title.is_empty() {
            self.view.title = wording::title(&self.view.instruction);
        }
        self.keep_state_fields();
        self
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
        self.view.question = None;
        self.keep_state_fields();
    }
}

/// An owner's answer to the question a record asked.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Answer {
    /// The chosen option, or empty for an answer in words alone.
    pub option_id: String,
    /// What that option records or does, as the owner read it.
    pub effect: String,
    pub text: String,
    /// The question, to ask again when the answer cannot be carried out.
    pub asked: Option<ExecutiveQuestion>,
}

impl Answer {
    /// The answer as one text: what the option records, then the owner's words.
    pub(super) fn words(&self) -> String {
        match (self.effect.is_empty(), self.text.is_empty()) {
            (true, _) => self.text.clone(),
            (false, true) => self.effect.clone(),
            (false, false) => format!("{}\n\n{}", self.effect, self.text),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Journal {
    #[serde(deserialize_with = "kept_records")]
    investigations: Vec<Record>,
}

/// Starts the id of a record about an initiative's overdue question. That
/// question already waits for the owner.
const OVERDUE_QUESTION: &str = "obs-initiative-question-";

/// Read the journal, dropping records that earlier versions kept of single
/// reconciliation findings and of overdue initiative questions.
fn kept_records<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Vec<Record>, D::Error> {
    #[derive(Deserialize)]
    struct Stored {
        #[serde(default)]
        finding: Option<serde::de::IgnoredAny>,
        #[serde(flatten)]
        record: Record,
    }
    let stored = Vec::<Stored>::deserialize(input)?;
    Ok(stored
        .into_iter()
        .filter(|entry| {
            entry.finding.is_none() && !entry.record.view.id.starts_with(OVERDUE_QUESTION)
        })
        .map(|entry| entry.record.upgraded())
        .collect())
}

impl Executive {
    pub(in crate::service) fn new(path: PathBuf) -> Self {
        Self {
            path,
            gate: Arc::default(),
            wake: Arc::default(),
            run_failures: Arc::default(),
            watch: Arc::default(),
        }
    }

    /// Who holds `item`, from memory alone. `None` for one that has not stopped.
    pub(in crate::service) fn care(&self, item: &WorkItem) -> Option<Care> {
        self.watch.read().unwrap_or_else(PoisonError::into_inner).care(item)
    }

    /// Change what reads are told. Every change replaces whole maps, so a lock
    /// another thread broke still holds a complete answer.
    pub(super) fn watch<T>(&self, change: impl FnOnce(&mut Watch) -> T) -> T {
        change(&mut self.watch.write().unwrap_or_else(PoisonError::into_inner))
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
            .map(|record| record.view)
            .collect();
        // Keep questions for the owner visible above routine activity and history.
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
        let _guard = self.gate.lock().await;
        let mut journal = self.read().await?;
        let (value, dirty) = change(&mut journal.investigations)?;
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
            self.watch(|watch| watch.follow(&journal.investigations));
        }
        Ok(value)
    }
}
