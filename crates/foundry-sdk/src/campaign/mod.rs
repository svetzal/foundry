use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::StoreError;
use crate::payload::{LandBlocked, TaskRunCompletedPayload, TaskVerdict};
use crate::store_file;

pub mod escalation;
pub mod report;
pub mod transition;
pub use escalation::CampaignEscalation;
pub use transition::{
    EXECUTIVE_AUTHORITY, OwnerOption, Transition, TransitionError, owner_options,
};

/// How many recent objectives a campaign remembers.
///
/// This is formation's working memory, not an archive — every objective is
/// already durable in the `CampaignAdvanceCompleted` event stream. Eight
/// matches the depth of the trunk snapshot's own `git log -8`, stays small
/// against the default twenty-cycle budget, and is deep enough to expose a
/// restatement: an agent re-cutting cycle one's objective at cycle nine has
/// been re-cutting it at the cycles in between too.
const OBJECTIVE_HISTORY_LIMIT: usize = 8;

fn default_version() -> u32 {
    1
}

fn default_max_cycles() -> u64 {
    20
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CampaignStore {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub campaigns: Vec<Campaign>,
    #[serde(default)]
    pub initiatives: Vec<crate::initiative::Initiative>,
    #[serde(default)]
    pub findings: Vec<crate::initiative::Finding>,
}

impl Default for CampaignStore {
    fn default() -> Self {
        Self {
            version: default_version(),
            campaigns: vec![],
            initiatives: vec![],
            findings: vec![],
        }
    }
}

impl CampaignStore {
    /// Decode the store from the text of its file. Blank text is an empty store.
    ///
    /// # Errors
    ///
    /// Fails when `text` is not valid JSON for this store.
    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(text)
    }

    /// Encode the store as the text of its file.
    ///
    /// # Errors
    ///
    /// Fails when serialization fails, which it does not for this type.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn load(path: &Path) -> Result<Self, StoreError> {
        match store_file::read(path)? {
            Some(text) => Self::from_json(&text).map_err(store_file::json_at(path)),
            None => Ok(Self::default()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), StoreError> {
        store_file::replace(path, &self.to_json().map_err(store_file::json_at(path))?)
    }

    #[must_use]
    pub fn find(&self, name: &str) -> Option<&Campaign> {
        self.campaigns.iter().find(|campaign| campaign.name == name)
    }

    pub fn find_mut(&mut self, name: &str) -> Option<&mut Campaign> {
        self.campaigns.iter_mut().find(|campaign| campaign.name == name)
    }

    pub fn add(&mut self, campaign: Campaign) -> anyhow::Result<()> {
        if self.find(&campaign.name).is_some() {
            anyhow::bail!("campaign '{}' already exists", campaign.name);
        }
        campaign.validate()?;
        self.campaigns.push(campaign);
        Ok(())
    }

    /// Acquire the campaign store's cross-process advisory lock and load its
    /// latest contents. Every production read-modify-write operation must use
    /// this guard so CLI control commands cannot race daemon advancement.
    pub fn lock_exclusive(path: &Path) -> Result<CampaignStoreGuard, StoreError> {
        CampaignStoreGuard::load(path)
    }
}

/// Exclusive read-modify-write guard for the campaign store.
///
/// The adjacent `.lock` file has a stable inode even though campaign saves use
/// atomic rename, so the lock remains valid across store replacements.
pub struct CampaignStoreGuard {
    path: PathBuf,
    /// Held for its drop, which releases the store to the next holder.
    _lock: crate::files::ExclusiveLock,
    pub store: CampaignStore,
}

impl CampaignStoreGuard {
    fn load(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            crate::files::create_dir_all(parent).map_err(|source| StoreError::Io {
                path: parent.to_owned(),
                source,
            })?;
        }
        let lock_path = path.with_extension("lock");
        let lock = crate::files::lock_exclusive(&lock_path).map_err(|source| StoreError::Io {
            path: lock_path,
            source,
        })?;
        let store = CampaignStore::load(path)?;
        Ok(Self {
            path: path.to_owned(),
            _lock: lock,
            store,
        })
    }

    pub fn save(&self) -> Result<(), StoreError> {
        self.store.save(&self.path)
    }

    /// Persist a brief and its record together under the campaign store lock.
    /// If the record cannot be saved, restore the previous brief and in-memory state.
    pub fn set_initiative_brief(
        &mut self,
        name: &str,
        home: &Path,
        content: &str,
    ) -> Result<crate::initiative::InitiativeBrief, crate::initiative::InitiativeError> {
        use crate::initiative::InitiativeError;
        if self.store.find_initiative(name).is_none() {
            return Err(InitiativeError::NotFound(format!("initiative '{name}' not found")));
        }
        let before = self.store.clone();
        let brief_path = home.join("initiatives").join(name).join("BRIEF.md");
        let previous = match crate::files::read(&brief_path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(InitiativeError::Persistence(format!("read previous brief: {error}")));
            }
        };
        let brief = self.store.set_brief(name, home, content)?;
        if let Err(error) = self.save() {
            self.store = before;
            let rollback = match previous {
                Some(bytes) => {
                    let tmp = brief_path.with_extension("rollback.tmp");
                    crate::files::write(&tmp, bytes)
                        .and_then(|()| crate::files::rename(tmp, &brief_path))
                }
                None => crate::files::remove_file(&brief_path),
            };
            return Err(InitiativeError::Persistence(match rollback {
                Ok(()) => format!("save brief record: {error}"),
                Err(rollback_error) => {
                    format!("save brief record: {error}; restore previous brief: {rollback_error}")
                }
            }));
        }
        Ok(brief)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Campaign {
    #[serde(default)]
    pub recovery: Option<crate::recovery::RecoveryState>,
    pub name: String,
    pub project: String,
    pub mission: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiative: Option<String>,
    #[serde(default)]
    pub providers: crate::gateway::StageProviders,
    #[serde(default)]
    pub intent_refs: Vec<String>,
    #[serde(default)]
    pub context_paths: Vec<String>,
    /// Repository names licensed for writes. Empty means this project alone.
    #[serde(default)]
    pub writable_repositories: Vec<String>,
    #[serde(default)]
    pub done_evidence: Vec<DoneEvidence>,
    #[serde(default)]
    pub budget: CampaignBudget,
    #[serde(default)]
    pub escalation: Vec<String>,
    #[serde(default)]
    pub status: CampaignStatus,
    #[serde(default)]
    pub cycles_completed: u64,
    #[serde(default)]
    pub cycles_landed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorized_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_event_id: Option<String>,
    /// Owner decisions recorded after escalations. These are append-only and
    /// fed back into future formation prompts as binding policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_decisions: Vec<OwnerDecision>,
    /// Typed result recorded while a campaign is paused. The next manual
    /// advance replays it so formation sees the reviewer gaps and the executor
    /// continues from its preservation ref. Consumed when a decision is made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_run_result: Option<TaskRunCompletedPayload>,
    /// Objectives this campaign has already cut, oldest first, retaining only
    /// the most recent few cycles. Fed back into formation so the decision
    /// agent can recognise that it is restating an earlier request instead of
    /// cutting new work.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub objective_history: Vec<CampaignCycle>,
    /// Why the campaign waits on its owner. Present only while the status is
    /// `escalated`: Formation sets it with the status, and every transition
    /// out of `escalated` clears it. See [`escalation`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_escalation: Option<CampaignEscalation>,
}

/// Semantic role of a campaign context path.
/// Both roles are listed in the formation manifest and read selectively.
/// Binding artifacts must retain their normative wording in acceptance criteria.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextRole {
    /// The wording itself is binding when read.
    Binding,
    /// Listed as a path for the agent to read on demand.
    Orienting,
}

/// Extensions treated as orienting rather than binding.
///
/// Source is read to understand current state. Charters and intent projections
/// stay binding; agent guidance and reference guides are recognized by path.
const ORIENTING_EXTENSIONS: &[&str] = &[
    "rs", "ex", "exs", "ts", "tsx", "js", "jsx", "py", "go", "rb", "java", "kt", "swift", "c", "h",
    "cpp", "hpp", "cs", "sh", "sql", "proto",
];

/// Legacy upper bound for inline declarations. Stage budgets impose a smaller
/// formation packet limit. Context file bodies are not included in that packet.
pub const MAX_INLINE_CONTEXT_BYTES: u64 = 262_144;

/// Reject oversized binding declarations before spending on formation.
/// Context files remain on disk and are read selectively; their file sizes no
/// longer count as prompt bytes. The full rendered packet is checked at runtime.
pub fn check_inline_context_budget(campaign: &Campaign, repo: &Path) -> Result<(), String> {
    for path in &campaign.context_paths {
        crate::files::metadata(repo.join(path))
            .map_err(|e| format!("campaign context {path} cannot be read: {e}"))?;
    }
    let bytes = campaign.mission.len()
        + campaign.owner_decisions.iter().map(|d| d.decision.len()).sum::<usize>()
        + campaign.context_paths.iter().map(String::len).sum::<usize>();
    let limit = campaign
        .budget
        .stages
        .formation_prompt_bytes
        .min(usize::try_from(MAX_INLINE_CONTEXT_BYTES).unwrap_or(usize::MAX));
    if bytes > limit {
        return Err(format!(
            "campaign '{}' binding declarations contain {bytes} bytes, over the {limit}-byte formation budget; shorten the mission/decisions or raise budget.stages.formation_prompt_bytes",
            campaign.name
        ));
    }
    Ok(())
}

/// Whether a context path contains binding requirements or orienting material.
#[must_use]
pub fn context_role(path: &str) -> ContextRole {
    let normalized = path.replace('\\', "/");
    let name = normalized.rsplit('/').next().unwrap_or_default();
    // Guidance is read from the checkout. Reference guides describe current
    // behavior; neither needs to be copied into every formation prompt.
    if name == "AGENTS.md"
        || normalized.starts_with("book/")
        || normalized.starts_with("docs/configuration/")
    {
        return ContextRole::Orienting;
    }
    let extension = std::path::Path::new(path)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ORIENTING_EXTENSIONS.contains(&extension.as_str()) {
        ContextRole::Orienting
    } else {
        ContextRole::Binding
    }
}

/// Commands that assert state on a host rather than in the repository, and so
/// can never be satisfied by work done inside a disposable task worktree.
const OFF_WORKTREE_COMMANDS: &[&str] = &[
    "ssh",
    "scp",
    "sftp",
    "rsync",
    "systemctl",
    "launchctl",
    "journalctl",
    "service",
];

/// Find an off-worktree command used in command position anywhere in a gate.
///
/// Segments the string on shell operators and inspects the leading word of each
/// segment, skipping `VAR=value` prefixes and `sudo`. This is deliberately not a
/// shell parser: over-segmentation only widens the search, which is the safe
/// direction for a check whose purpose is to catch host assertions.
fn off_worktree_command(command: &str) -> Option<&'static str> {
    command.split(['|', '&', ';', '\n']).find_map(|segment| {
        segment
            .split_whitespace()
            .find(|word| !word.contains('=') && *word != "sudo")
            .and_then(|word| {
                let leaf = word.trim_start_matches(['(', '"', '\'']);
                let leaf = leaf.rsplit('/').next().unwrap_or(leaf);
                OFF_WORKTREE_COMMANDS.iter().copied().find(|name| *name == leaf)
            })
    })
}

impl Campaign {
    /// Record an objective as dispatched for the cycle just counted.
    ///
    /// Older entries are dropped rather than kept, so the store a campaign
    /// rewrites on every advance stays bounded no matter how long the mission
    /// runs.
    pub fn record_dispatched_objective(&mut self, objective: String) {
        self.objective_history.push(CampaignCycle {
            cycle: self.cycles_completed,
            objective,
            outcome: None,
        });
        let overflow = self.objective_history.len().saturating_sub(OBJECTIVE_HISTORY_LIMIT);
        self.objective_history.drain(..overflow);
    }

    /// Stamp a typed run result onto the objective that produced it.
    ///
    /// A result always arrives on the advance after its dispatch, so the open
    /// entry is the last one. A result with no open entry to close — a campaign
    /// that predates this history, or a run replayed after its outcome was
    /// already recorded — is dropped rather than invented as a cycle nobody
    /// cut.
    pub fn record_cycle_outcome(&mut self, result: &TaskRunCompletedPayload) {
        if let Some(cycle) = self.objective_history.last_mut()
            && cycle.outcome.is_none()
        {
            cycle.outcome = Some(CycleOutcome {
                verdict: result.verdict.clone(),
                landed: result.landed,
                land_blocked: result.land_blocked,
            });
        }
    }

    /// Whether the last dispatched objective may still be running.
    ///
    /// The outcome is stamped on the advance after a cycle settles. A campaign
    /// that stopped first (cancelled with `--now`, or with a queued cycle the
    /// cancellation withdrew) never takes that advance, so its last objective
    /// keeps no outcome forever. A completed or cancelled campaign therefore has
    /// no cycle in flight, whatever its history says. The work ledger, not this
    /// history, is the record of work that still runs.
    #[must_use]
    pub fn has_cycle_in_flight(&self) -> bool {
        !self.status.is_terminal()
            && self.objective_history.last().is_some_and(|cycle| cycle.outcome.is_none())
    }

    /// Check a rendered formation prompt of `bytes` bytes against this
    /// campaign's limit.
    ///
    /// ```
    /// # let campaign: foundry_sdk::campaign::Campaign = serde_json::from_value(
    /// #     serde_json::json!({"name": "atlas", "project": "p", "mission": "ship"}),
    /// # ).unwrap();
    /// assert!(campaign.check_formation_prompt(65_536).is_ok());
    /// let over = campaign.check_formation_prompt(65_537).unwrap_err();
    /// assert_eq!((over.bytes, over.limit), (65_537, 65_536));
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`FormationPromptOverLimit`] when the prompt is larger than
    /// `budget.stages.formation_prompt_bytes`.
    pub fn check_formation_prompt(&self, bytes: usize) -> Result<(), FormationPromptOverLimit> {
        let limit = self.budget.stages.formation_prompt_bytes;
        if bytes > limit {
            return Err(FormationPromptOverLimit {
                campaign: self.name.clone(),
                bytes,
                limit,
            });
        }
        Ok(())
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.name.trim().is_empty()
            || self.project.trim().is_empty()
            || self.mission.trim().is_empty()
        {
            anyhow::bail!("campaign name, project, and mission must be non-empty");
        }
        if self.done_evidence.is_empty() {
            anyhow::bail!("campaign '{}' requires at least one done_evidence item", self.name);
        }
        if self.budget.max_cycles == 0 {
            anyhow::bail!("campaign '{}' max_cycles must be greater than zero", self.name);
        }
        if !self.writable_repositories.is_empty()
            && self.writable_repositories != [self.project.clone()]
        {
            anyhow::bail!(
                "campaign writes must name only project {}; multi-repository isolation and landing are not supported",
                self.project
            );
        }
        self.budget.stages.validate()?;
        self.validate_required_gates_are_runnable()
    }

    /// A required gate is re-run every formation against the project checkout
    /// and gates the `done` decision outright, so one that asserts state on
    /// another host can never pass until the whole mission is already deployed —
    /// making the campaign structurally incapable of completing and burning its
    /// entire budget. Such evidence is real, but it is owner-verified
    /// deployment evidence, which is what a `review` statement is for.
    fn validate_required_gates_are_runnable(&self) -> anyhow::Result<()> {
        for item in &self.done_evidence {
            let DoneEvidence::Gate {
                command, required, ..
            } = item
            else {
                continue;
            };
            if !*required {
                continue;
            }
            if let Some(offender) = off_worktree_command(command) {
                anyhow::bail!(
                    "campaign '{}' has a required gate that cannot run in a task worktree: `{}` asserts state on another host via `{offender}`. \
                     A required gate is re-run every formation and blocks `done`, so this one can never pass and will exhaust the cycle budget. \
                     Express it as a `review` statement the owner verifies, or mark the gate `\"required\": false`.",
                    self.name,
                    command.trim()
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignBudget {
    #[serde(default = "default_max_cycles")]
    pub max_cycles: u64,
    /// Agent time and formation context ceilings.
    #[serde(default)]
    pub stages: StageBudget,
}

impl Default for CampaignBudget {
    fn default() -> Self {
        Self {
            max_cycles: default_max_cycles(),
            stages: StageBudget::default(),
        }
    }
}

/// The formation prompt limit, in bytes, of a campaign that names none.
///
/// A campaign's record keeps the limit it was saved with, so a change here
/// reaches only definitions that do not set `budget.stages.formation_prompt_bytes`.
pub const DEFAULT_FORMATION_PROMPT_BYTES: usize = 65_536;

/// Content limits for campaign stages. Legacy clock limits are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StageBudget {
    pub formation_prompt_bytes: usize,
}

impl Default for StageBudget {
    fn default() -> Self {
        Self {
            formation_prompt_bytes: DEFAULT_FORMATION_PROMPT_BYTES,
        }
    }
}

impl StageBudget {
    /// Reject limits that would disable a stage or its context.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.formation_prompt_bytes == 0 {
            anyhow::bail!("campaign stage limits must all be greater than zero");
        }
        Ok(())
    }
}

/// A rendered formation prompt is over its campaign's limit, so no agent was
/// asked.
///
/// Nothing changes this by waiting: someone has to raise the limit or shorten
/// what the prompt carries. The message states the size, the limit and the
/// commands that raise the limit and plan again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormationPromptOverLimit {
    pub campaign: String,
    pub bytes: usize,
    pub limit: usize,
}

impl FormationPromptOverLimit {
    /// A limit that fits this prompt and leaves a quarter of its size for
    /// growth, never less than the default.
    fn suggested_limit(&self) -> usize {
        self.bytes
            .saturating_add(self.bytes / 4)
            .checked_next_power_of_two()
            .unwrap_or(usize::MAX)
            .max(DEFAULT_FORMATION_PROMPT_BYTES)
    }
}

impl std::fmt::Display for FormationPromptOverLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            campaign,
            bytes,
            limit,
        } = self;
        write!(
            f,
            "Planning did not start: the planning prompt of campaign '{campaign}' is {bytes} bytes \
             and its limit is {limit} bytes. Raise the limit with `foundry campaign edit {campaign} \
             --formation-prompt-bytes {} --reason \"<why>\"`, then plan again with `foundry campaign \
             recover {campaign} --recovery <id> --evidence \"<what changed>\"`. `foundry campaign \
             show {campaign}` prints the recovery id.",
            self.suggested_limit()
        )
    }
}

impl std::error::Error for FormationPromptOverLimit {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CampaignStatus {
    #[default]
    Staged,
    Active,
    Paused,
    Escalated,
    Completed,
    /// Stopped by an operator before its done-evidence was met. Terminal and
    /// not resumable — `resume` accepts only `Paused` and `Escalated`, so a
    /// campaign that should come back later must be paused, not cancelled.
    ///
    /// Distinct from `Completed` because in this codebase completion is an
    /// evidence claim; recording an abandoned campaign as completed would put
    /// a false assertion into the ops digest and the audit trail.
    Cancelled,
}

impl CampaignStatus {
    /// A terminal status the campaign can never leave.
    ///
    /// Exhaustive with no wildcard arm: a new `CampaignStatus` variant fails
    /// to compile here until this function says which side of terminal it
    /// falls on, the same discipline `EventType::is_span_opener` uses for a
    /// new `EventType`.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        match self {
            Self::Completed | Self::Cancelled => true,
            Self::Staged | Self::Active | Self::Paused | Self::Escalated => false,
        }
    }

    /// Whether formation must stop advancing a campaign in this status.
    ///
    /// `Paused` is not terminal — `resume` can bring it back — but formation
    /// must still not run while it holds, same as a cancelled campaign.
    #[must_use]
    pub fn halts_formation(self) -> bool {
        match self {
            Self::Paused | Self::Cancelled => true,
            Self::Staged | Self::Active | Self::Escalated | Self::Completed => false,
        }
    }
}

impl CampaignStatus {
    /// Every status, in lifecycle order.
    pub const ALL: [Self; 6] = [
        Self::Staged,
        Self::Active,
        Self::Paused,
        Self::Escalated,
        Self::Completed,
        Self::Cancelled,
    ];

    /// The status a serialized tag names, as [`Display`](std::fmt::Display)
    /// writes it; `None` for a tag this build does not know.
    #[must_use]
    pub fn from_tag(tag: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|status| status.to_string() == tag)
    }
}

impl std::fmt::Display for CampaignStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = match self {
            Self::Staged => "staged",
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Escalated => "escalated",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        };
        f.write_str(value)
    }
}

/// One objective this campaign cut, and how its execution ended.
///
/// Appended when the objective is dispatched; the outcome is stamped on when
/// that task's typed result arrives, which is on the following advance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignCycle {
    pub cycle: u64,
    pub objective: String,
    /// Absent while the dispatched task is still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<CycleOutcome>,
}

/// A dispatched cycle's typed verdict together with whether its work reached
/// trunk.
///
/// Both halves are needed to read a repeat correctly: a `remainder` that landed
/// is converging work with gaps left, while a `remainder` that landed nothing
/// is a cycle that produced no integrated progress at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CycleOutcome {
    #[serde(flatten)]
    pub verdict: TaskVerdict,
    pub landed: bool,
    /// Why landing-eligible work did not reach trunk, when it did not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land_blocked: Option<LandBlocked>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerDecision {
    pub decision: String,
    pub authorized_by: String,
    pub decided_at: crate::time::UtcDateTime,
    /// Present only on the record `foundry campaign edit` appends: the done
    /// evidence this decision replaced and what replaced it. The decision text
    /// carries the owner's reason, which formation reads as binding context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_evidence_amendment: Option<DoneEvidenceAmendment>,
}

/// The audit half of an owner's done-evidence amendment: the evidence before
/// and after, kept on the append-only owner decision that made the change.
///
/// `previous` is a copy, not a reference, so the record still shows what the
/// owner corrected after later amendments replace the evidence again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoneEvidenceAmendment {
    pub previous: Vec<DoneEvidence>,
    pub replacement: Vec<DoneEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DoneEvidence {
    Gate {
        command: String,
        #[serde(default = "default_required")]
        required: bool,
        /// Repository-relative files or directories that must exist before the
        /// command is eligible to pass.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        artifacts: Vec<String>,
    },
    Review {
        statement: String,
    },
}

fn default_required() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use crate::files::FileProbe as _;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn absent_store_loads_empty_and_round_trips_atomically() {
        let dir = crate::test_support::MemoryDir::new();
        let path = dir.path().join("campaigns.json");
        let mut store = CampaignStore::load(&path).unwrap();
        assert!(store.campaigns.is_empty());
        store
            .add(Campaign {
                recovery: None,
                name: "one".to_string(),
                project: "p".to_string(),
                mission: "ship one thing".to_string(),
                initiative: None,
                providers: crate::gateway::StageProviders::default(),
                intent_refs: vec![],
                context_paths: vec![],
                done_evidence: vec![DoneEvidence::Review {
                    statement: "it is shipped".to_string(),
                }],
                budget: CampaignBudget::default(),
                escalation: vec![],
                status: CampaignStatus::Staged,
                cycles_completed: 0,
                cycles_landed: 0,
                authorized_by: Some("tester".to_string()),
                agent_provider: None,
                last_run_event_id: None,
                owner_decisions: vec![],
                pending_run_result: None,
                objective_history: vec![],
                open_escalation: None,
                writable_repositories: vec![],
            })
            .unwrap();
        store.save(&path).unwrap();
        assert_eq!(CampaignStore::load(&path).unwrap().campaigns.len(), 1);
        assert!(!path.with_extension("json.tmp").present());
    }

    #[test]
    fn is_terminal_holds_only_for_completed_and_cancelled() {
        assert!(CampaignStatus::Completed.is_terminal());
        assert!(CampaignStatus::Cancelled.is_terminal());
        assert!(!CampaignStatus::Staged.is_terminal());
        assert!(!CampaignStatus::Active.is_terminal());
        assert!(!CampaignStatus::Paused.is_terminal());
        assert!(!CampaignStatus::Escalated.is_terminal());
    }

    #[test]
    fn halts_formation_holds_only_for_paused_and_cancelled() {
        assert!(CampaignStatus::Paused.halts_formation());
        assert!(CampaignStatus::Cancelled.halts_formation());
        assert!(!CampaignStatus::Staged.halts_formation());
        assert!(!CampaignStatus::Active.halts_formation());
        assert!(!CampaignStatus::Escalated.halts_formation());
        assert!(!CampaignStatus::Completed.halts_formation());
    }

    #[test]
    fn cancelled_status_displays_and_round_trips_as_snake_case() {
        assert_eq!(CampaignStatus::Cancelled.to_string(), "cancelled");
        let json = serde_json::to_string(&CampaignStatus::Cancelled).unwrap();
        assert_eq!(json, "\"cancelled\"");
        assert_eq!(
            serde_json::from_str::<CampaignStatus>(&json).unwrap(),
            CampaignStatus::Cancelled
        );
    }

    #[test]
    fn store_written_before_the_cancelled_variant_existed_still_loads() {
        // A campaigns.json from a prior release names only the five original
        // statuses. Adding a variant must not make old stores unreadable.
        let dir = crate::test_support::MemoryDir::new();
        let path = dir.path().join("campaigns.json");
        crate::files::write(
            &path,
            r#"{"version":1,"campaigns":[{"name":"legacy","project":"p","mission":"m",
               "done_evidence":[{"kind":"review","statement":"done"}],"status":"active"}]}"#,
        )
        .unwrap();
        let store = CampaignStore::load(&path).unwrap();
        assert_eq!(store.campaigns.len(), 1);
        assert_eq!(store.campaigns[0].status, CampaignStatus::Active);
    }

    fn campaign_with_gate(command: &str, required: bool) -> Campaign {
        Campaign {
            recovery: None,
            name: "c".to_string(),
            project: "p".to_string(),
            mission: "ship".to_string(),
            initiative: None,
            providers: crate::gateway::StageProviders::default(),
            intent_refs: vec![],
            context_paths: vec![],
            done_evidence: vec![DoneEvidence::Gate {
                command: command.to_string(),
                required,
                artifacts: vec![],
            }],
            budget: CampaignBudget::default(),
            escalation: vec![],
            status: CampaignStatus::Staged,
            cycles_completed: 0,
            cycles_landed: 0,
            authorized_by: Some("tester".to_string()),
            agent_provider: None,
            last_run_event_id: None,
            owner_decisions: vec![],
            pending_run_result: None,
            objective_history: vec![],
            open_escalation: None,
            writable_repositories: vec![],
        }
    }

    /// An unreadable binding context path must fail admission outright rather
    /// than being silently counted as zero bytes, which would let an
    /// over-budget campaign through. `advance_campaign.rs` reads binding
    /// context files with `?` at formation time, so "unreadable" is always a
    /// hard failure regardless of size.
    #[test]
    fn rejects_campaign_with_unreadable_binding_context() {
        let mut campaign = campaign_with_gate("true", true);
        campaign.context_paths = vec!["does-not-exist.md".to_string()];
        let repo = crate::test_support::MemoryDir::new();

        let err = check_inline_context_budget(&campaign, repo.path()).unwrap_err();

        assert!(err.contains("does-not-exist.md"), "error must name the unreadable path: {err}");
        assert!(err.contains("cannot be read"), "error must explain the failure mode: {err}");
    }

    /// The exact gate that made parite-remote-nvenc-conversion-v1 structurally
    /// incapable of completing: it can never pass until the whole mission is
    /// already deployed, so it consumed all 12 cycles.
    #[test]
    fn required_gate_asserting_remote_host_state_is_rejected() {
        let campaign = campaign_with_gate(
            "ssh -o BatchMode=yes odin.local 'systemctl is-active --quiet parite-converterd' && ssh -o BatchMode=yes parite.local 'systemctl is-active --quiet parited'",
            true,
        );
        let error = campaign.validate().unwrap_err().to_string();
        assert!(error.contains("cannot run in a task worktree"), "unexpected error: {error}");
        assert!(error.contains("ssh"), "error should name the offending command: {error}");
        assert!(
            error.contains("review"),
            "error should point at the correct home for deployment evidence: {error}"
        );
    }

    #[test]
    fn off_worktree_command_is_found_in_any_command_position() {
        for command in [
            "ssh host 'true'",
            "cargo test && ssh host 'systemctl is-active x'",
            "sudo systemctl is-active parited",
            "/usr/bin/ssh host true",
            "DEPLOY=1 rsync -a ./ host:/srv",
            "cargo build; launchctl list",
        ] {
            assert!(
                off_worktree_command(command).is_some(),
                "should have flagged an off-worktree command: {command}"
            );
        }
    }

    #[test]
    fn ordinary_repository_gates_remain_acceptable() {
        for command in [
            "cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test",
            "cargo test -- --skip ssh_transport_tests",
            "npm run typecheck && npm test -- --runInBand",
            "mix test && mix credo --strict",
            "cargo deny check && mdbook build book && git diff --check",
        ] {
            assert!(
                off_worktree_command(command).is_none(),
                "false positive on a legitimate repository gate: {command}"
            );
            assert!(campaign_with_gate(command, true).validate().is_ok());
        }
    }

    /// Only required gates block `done`; an advisory host probe is allowed.
    #[test]
    fn optional_gate_may_assert_host_state() {
        assert!(
            campaign_with_gate("ssh host 'systemctl is-active parited'", false)
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn empty_file_loads_as_empty_store() {
        let dir = crate::test_support::MemoryDir::new();
        let path = dir.path().join("campaigns.json");
        crate::files::write(&path, "").unwrap();

        let store = CampaignStore::load(&path).unwrap();
        assert!(store.campaigns.is_empty());
    }

    #[test]
    fn legacy_campaign_defaults_pending_result_and_gate_artifacts() {
        let campaign: Campaign = serde_json::from_value(serde_json::json!({
            "name": "legacy",
            "project": "p",
            "mission": "ship",
            "done_evidence": [{
                "kind": "gate",
                "command": "cargo test",
                "required": true
            }]
        }))
        .unwrap();

        assert!(
            campaign.owner_decisions.is_empty(),
            "expected `campaign.owner_decisions` to be empty: {:?}",
            campaign.owner_decisions
        );
        assert!(campaign.pending_run_result.is_none());
        assert!(
            campaign.objective_history.is_empty(),
            "expected `campaign.objective_history` to be empty: {:?}",
            campaign.objective_history
        );
        let DoneEvidence::Gate { artifacts, .. } = &campaign.done_evidence[0] else {
            panic!("expected gate evidence");
        };
        assert!(artifacts.is_empty(), "expected `artifacts` to be empty: {artifacts:?}");
    }

    /// The live store holds campaigns written before objective history existed;
    /// a store that stops loading takes every one of them with it.
    #[test]
    fn store_written_before_objective_history_still_loads_and_round_trips() {
        let dir = crate::test_support::MemoryDir::new();
        let path = dir.path().join("campaigns.json");
        crate::files::write(
            &path,
            r#"{
              "version": 1,
              "campaigns": [{
                "name": "legacy",
                "project": "p",
                "mission": "ship",
                "done_evidence": [{"kind": "review", "statement": "shipped"}],
                "status": "active",
                "cycles_completed": 4,
                "authorized_by": "owner"
              }]
            }"#,
        )
        .unwrap();

        let store = CampaignStore::load(&path).unwrap();
        let campaign = store.find("legacy").unwrap();
        assert!(
            campaign.objective_history.is_empty(),
            "expected `campaign.objective_history` to be empty: {:?}",
            campaign.objective_history
        );
        assert!(campaign.open_escalation.is_none());
        assert_eq!(campaign.cycles_completed, 4);

        // An untouched legacy campaign must not gain the key on rewrite either,
        // so a rollback still reads what the current build wrote.
        store.save(&path).unwrap();
        let rewritten = crate::files::read_to_string(&path).unwrap();
        assert!(
            !rewritten.contains("objective_history"),
            "an empty history must not be serialized: {rewritten}"
        );
        assert!(
            !rewritten.contains("open_escalation"),
            "no escalation, no key, so an older build still reads the store: {rewritten}"
        );
        assert!(CampaignStore::load(&path).unwrap().find("legacy").is_some());
    }

    fn remainder_result(gap: &str, landed: bool) -> TaskRunCompletedPayload {
        TaskRunCompletedPayload {
            project: "p".to_string(),
            success: false,
            landed,
            summary: "converging".to_string(),
            preservation_ref: None,
            land_blocked: None,
            proof_evidence: None,
            trunk_arrivals: Vec::new(),
            verdict: TaskVerdict::Remainder {
                gaps: vec![gap.to_string()],
            },
            context: crate::payload::LoopContext::default(),
            failure: crate::gateway::AgentFailureMetadata::default(),
        }
    }

    #[test]
    fn only_a_live_campaign_with_an_unrecorded_last_outcome_has_a_cycle_in_flight() {
        let mut campaign = campaign_with_gate("cargo test", true);
        assert!(!campaign.has_cycle_in_flight(), "no objective was ever dispatched");
        campaign.cycles_completed = 1;
        campaign.record_dispatched_objective("Cut the next slice.".to_string());
        assert!(campaign.has_cycle_in_flight());

        for status in [CampaignStatus::Cancelled, CampaignStatus::Completed] {
            campaign.status = status;
            assert!(!campaign.has_cycle_in_flight(), "{status:?} keeps no cycle in flight");
        }

        campaign.status = CampaignStatus::Active;
        campaign.record_cycle_outcome(&remainder_result("one gap remains", true));
        assert!(!campaign.has_cycle_in_flight());
    }

    #[test]
    fn a_cycle_outcome_is_stamped_onto_the_objective_that_produced_it() {
        let mut campaign = campaign_with_gate("cargo test", true);
        campaign.cycles_completed = 1;
        campaign
            .record_dispatched_objective("Move registry list/show onto the daemon.".to_string());

        campaign.record_cycle_outcome(&remainder_result("the CLI still reads local files", true));

        let recorded = &campaign.objective_history[0];
        assert_eq!(recorded.cycle, 1);
        assert_eq!(
            recorded.outcome,
            Some(CycleOutcome {
                verdict: TaskVerdict::Remainder {
                    gaps: vec!["the CLI still reads local files".to_string()],
                },
                landed: true,
                land_blocked: None,
            })
        );
    }

    /// A replayed pending result must not overwrite an outcome already
    /// recorded, and a result arriving with no open dispatch must not invent a
    /// cycle nobody cut.
    #[test]
    fn a_second_result_does_not_rewrite_a_closed_or_absent_cycle() {
        let mut campaign = campaign_with_gate("cargo test", true);
        campaign.record_cycle_outcome(&remainder_result("nothing dispatched this", false));
        assert!(
            campaign.objective_history.is_empty(),
            "expected `campaign.objective_history` to be empty: {:?}",
            campaign.objective_history
        );

        campaign.cycles_completed = 1;
        campaign.record_dispatched_objective("First slice.".to_string());
        campaign.record_cycle_outcome(&remainder_result("first gap", false));
        campaign.record_cycle_outcome(&remainder_result("second gap", true));

        let CycleOutcome {
            verdict: TaskVerdict::Remainder { gaps },
            landed,
            ..
        } = campaign.objective_history[0].outcome.clone().unwrap()
        else {
            panic!("expected a remainder outcome");
        };
        assert_eq!(gaps, vec!["first gap".to_string()]);
        assert!(!landed);
    }

    #[test]
    fn objective_history_retains_only_the_most_recent_cycles() {
        let mut campaign = campaign_with_gate("cargo test", true);
        for cycle in 1..=(OBJECTIVE_HISTORY_LIMIT as u64 + 3) {
            campaign.cycles_completed = cycle;
            campaign.record_dispatched_objective(format!("objective {cycle}"));
        }

        assert_eq!(campaign.objective_history.len(), OBJECTIVE_HISTORY_LIMIT);
        assert_eq!(campaign.objective_history[0].cycle, 4);
        assert_eq!(campaign.objective_history[0].objective, "objective 4");
        assert_eq!(campaign.objective_history.last().unwrap().cycle, 11);
    }

    #[test]
    fn owner_decisions_round_trip_as_rfc3339_strings() {
        let campaign = Campaign {
            recovery: None,
            name: "one".to_string(),
            project: "p".to_string(),
            mission: "ship one thing".to_string(),
            initiative: None,
            providers: crate::gateway::StageProviders::default(),
            intent_refs: vec![],
            context_paths: vec![],
            done_evidence: vec![DoneEvidence::Review {
                statement: "it is shipped".to_string(),
            }],
            budget: CampaignBudget::default(),
            escalation: vec![],
            status: CampaignStatus::Active,
            cycles_completed: 0,
            cycles_landed: 0,
            authorized_by: Some("tester".to_string()),
            agent_provider: None,
            last_run_event_id: None,
            owner_decisions: vec![OwnerDecision {
                done_evidence_amendment: None,
                decision: "Proceed with the gRPC path.".to_string(),
                authorized_by: "tester".to_string(),
                decided_at: crate::time::UtcDateTime::parse_from_rfc3339("2026-07-18T12:00:00Z")
                    .unwrap(),
            }],
            pending_run_result: None,
            objective_history: vec![],
            open_escalation: None,
            writable_repositories: vec![],
        };

        let json = serde_json::to_value(&campaign).unwrap();
        assert_eq!(
            json["owner_decisions"][0]["decided_at"],
            serde_json::json!("2026-07-18T12:00:00Z")
        );

        let round_trip: Campaign = serde_json::from_value(json).unwrap();
        assert_eq!(round_trip.owner_decisions, campaign.owner_decisions);
    }

    /// A decision without an amendment writes no key, so a store this build
    /// rewrites still reads in an older one; an amendment round-trips intact.
    #[test]
    fn done_evidence_amendment_is_absent_unless_recorded_and_round_trips() {
        let at = crate::time::UtcDateTime::parse_from_rfc3339("2026-10-20T12:00:00Z").unwrap();
        let plain = OwnerDecision {
            decision: "keep going".to_string(),
            authorized_by: "owner".to_string(),
            decided_at: at,
            done_evidence_amendment: None,
        };
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json.get("done_evidence_amendment").is_none(), "{json}");
        let legacy: OwnerDecision = serde_json::from_value(serde_json::json!({
            "decision": "keep going", "authorized_by": "owner", "decided_at": "2026-10-20T12:00:00Z"
        }))
        .unwrap();
        assert_eq!(legacy, plain);

        let amended = OwnerDecision {
            done_evidence_amendment: Some(DoneEvidenceAmendment {
                previous: vec![DoneEvidence::Gate {
                    command: "! rg -n timeout src".to_string(),
                    required: true,
                    artifacts: vec![],
                }],
                replacement: vec![DoneEvidence::Review {
                    statement: "no real timeouts in tests".to_string(),
                }],
            }),
            ..plain
        };
        let json = serde_json::to_value(&amended).unwrap();
        assert_eq!(json["done_evidence_amendment"]["previous"][0]["kind"], "gate");
        assert_eq!(json["done_evidence_amendment"]["replacement"][0]["kind"], "review");
        assert_eq!(serde_json::from_value::<OwnerDecision>(json).unwrap(), amended);
    }

    #[test]
    fn exclusive_guard_serializes_cross_thread_mutations() {
        let dir = crate::test_support::MemoryDir::new();
        let path = dir.path().join("campaigns.json");
        let first = CampaignStore::lock_exclusive(&path).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let second_path = path.clone();
        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _guard = CampaignStore::lock_exclusive(&second_path).unwrap();
            acquired_tx.send(()).unwrap();
        });

        started_rx.recv().unwrap();
        assert!(acquired_rx.recv_timeout(Duration::from_millis(100)).is_err());
        drop(first);
        // No deadline: a loaded host may take any time to schedule the waiter.
        acquired_rx.recv().unwrap();
        handle.join().unwrap();
    }
}

#[cfg(test)]
mod context_role_tests {
    use super::{ContextRole, MAX_INLINE_CONTEXT_BYTES, context_role};

    /// Source is read to understand current state; the agent has Read/Glob/Grep
    /// and only needs the path. Reference guides and agent guidance are also
    /// listed; mission requirements still reach the prompt verbatim.
    #[test]
    fn source_orients_while_prose_and_data_bind() {
        for path in [
            "parite-core/src/retrieval/coordinator.rs",
            "lib/ops_visualizer_web/live/foundry_live.ex",
            "src/apis/assessments.ts",
            "scripts/deploy.sh",
            "proto/foundry.proto",
            "AGENTS.md",
            "book/src/guide/campaigns.md",
            "docs/configuration/worker.md",
        ] {
            assert_eq!(context_role(path), ContextRole::Orienting, "should orient: {path}");
        }
        for path in [
            "CHARTER.md",
            ".alloy/projections/AGENTS.generated.md",
            "campaigns/thing-v1.json",
            "docs/design.txt",
        ] {
            assert_eq!(context_role(path), ContextRole::Binding, "should bind: {path}");
        }
    }

    /// Extensionless files default to binding material. Formation must inspect
    /// their wording before deriving acceptance criteria.
    #[test]
    fn unknown_and_extensionless_paths_bind() {
        assert_eq!(context_role("LICENSE"), ContextRole::Binding);
        assert_eq!(context_role("Makefile"), ContextRole::Binding);
        assert_eq!(context_role("docs/notes.unknownext"), ContextRole::Binding);
    }

    #[test]
    fn extension_matching_is_case_insensitive() {
        assert_eq!(context_role("src/Main.RS"), ContextRole::Orienting);
    }

    /// The legacy declaration ceiling stays conservative for providers that
    /// still use argv. Codex receives its bounded prompt through stdin.
    #[test]
    fn inline_budget_leaves_room_for_the_rest_of_the_command_line() {
        const { assert!(MAX_INLINE_CONTEXT_BYTES < 1_048_576 / 2) };
    }
    #[test]
    fn scope_and_stage_limits_are_admission_requirements() {
        let mut campaign: super::Campaign = serde_json::from_value(serde_json::json!({
            "name": "c", "project": "p", "mission": "ship",
            "done_evidence": [{"kind": "gate", "command": "true", "required": true}]
        }))
        .unwrap();
        campaign.writable_repositories = vec!["p".into(), "sibling".into()];
        assert!(campaign.validate().unwrap_err().to_string().contains("multi-repository"));
        campaign.writable_repositories = vec!["p".into()];
        assert!(campaign.validate().is_ok());
        campaign.budget.stages.formation_prompt_bytes = 0;
        assert!(campaign.validate().is_err());
    }
    /// The default reaches only a record that names no limit. A stored limit
    /// is kept exactly, including one equal to the former default of 32768.
    #[test]
    fn loading_keeps_a_stored_prompt_limit_and_defaults_only_an_absent_one() {
        let load = |budget: serde_json::Value| {
            let text = serde_json::json!({"version": 1, "campaigns": [{
                "name": "c", "project": "p", "mission": "ship", "budget": budget
            }]})
            .to_string();
            let store = super::CampaignStore::from_json(&text).unwrap();
            let saved = super::CampaignStore::from_json(&store.to_json().unwrap()).unwrap();
            saved.campaigns[0].budget.stages.formation_prompt_bytes
        };
        for stored in [32_768, 49_152, 65_536] {
            assert_eq!(
                load(serde_json::json!({"stages": {"formation_prompt_bytes": stored}})),
                stored
            );
        }
        assert_eq!(load(serde_json::json!({"max_cycles": 4})), 65_536);
        assert_eq!(super::DEFAULT_FORMATION_PROMPT_BYTES, 65_536);
    }

    #[test]
    fn an_over_limit_prompt_names_its_size_the_limit_and_the_commands_that_fix_it() {
        let over = |bytes, limit| super::FormationPromptOverLimit {
            campaign: "ort".into(),
            bytes,
            limit,
        };
        assert_eq!(
            over(33_244, 32_768).to_string(),
            "Planning did not start: the planning prompt of campaign 'ort' is 33244 bytes and its \
             limit is 32768 bytes. Raise the limit with `foundry campaign edit ort \
             --formation-prompt-bytes 65536 --reason \"<why>\"`, then plan again with `foundry \
             campaign recover ort --recovery <id> --evidence \"<what changed>\"`. `foundry campaign \
             show ort` prints the recovery id."
        );
        // The suggestion always fits the prompt, with room to grow.
        assert_eq!(over(65_537, 65_536).suggested_limit(), 131_072);
        assert_eq!(over(60_000, 32_768).suggested_limit(), 131_072);
        assert_eq!(over(usize::MAX, 1).suggested_limit(), usize::MAX);
    }

    #[test]
    fn legacy_clock_limits_are_ignored() {
        let limits: super::StageBudget = serde_json::from_value(serde_json::json!({
            "formation_seconds": 120, "execution_seconds": 1800,
            "review_seconds": 300, "formation_prompt_bytes": 32768
        }))
        .unwrap();
        limits.validate().unwrap();
        assert_eq!(
            serde_json::to_value(limits).unwrap(),
            serde_json::json!({"formation_prompt_bytes": 32768})
        );
    }
}
