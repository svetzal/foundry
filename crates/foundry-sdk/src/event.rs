use crate::time::UtcDateTime;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::PayloadError;
use crate::throttle::Throttle;
use crate::work_source::WorkSource;

/// A Foundry event — an immutable fact that something happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Deterministic ID derived from content (excluding `recorded_at`).
    pub id: String,
    /// The event type name (e.g., `vulnerability_detected`).
    pub event_type: EventType,
    /// The project this event relates to.
    pub project: String,
    /// When the event occurred.
    pub occurred_at: UtcDateTime,
    /// When the event was recorded in the log.
    pub recorded_at: UtcDateTime,
    /// The throttle level propagated through this event chain.
    pub throttle: Throttle,
    /// 32-char lowercase hex. Identifies the whole tree (cycle root through
    /// leaf blocks). Inherited from parent span; minted only at root spans.
    /// Legacy events use a `trc_*` UUID format — distinguishable via
    /// [`is_legacy_trace_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,

    /// 16-char lowercase hex. Identifies the span this event belongs to.
    /// Every event participating in a span shares the same `span_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,

    /// 16-char lowercase hex. The span that caused this one to open.
    /// `None` for root spans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,

    /// The `id` of the event that triggered the block which emitted this
    /// event — the direct causal parent in the event graph.
    ///
    /// This is distinct from the tracing fields: `trace_id`/`span_id`
    /// describe *observability* structure, while `causation_id` records the
    /// *domain* causality edge (which event caused which). `None` for root
    /// events — those emitted directly into the engine rather than by a block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub causation_id: Option<String>,

    /// Identifies the fan-out group this event belongs to, when it is part of
    /// a scatter/gather (map/reduce) coordination. `None` for events outside
    /// any fan-out.
    ///
    /// Unlike `causation_id` (which is rewritten at every hop), `gather_id`
    /// propagates verbatim to every descendant of a scattered child — across
    /// span-opener boundaries — exactly like `trace_id`. This ensures the
    /// terminal `*Completed` event of a child workflow still carries the
    /// `gather_id`, so the engine can count it toward the gather even though
    /// it is many causal hops from the scatter that opened the group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gather_id: Option<String>,

    /// What dispatched the unit of work this event belongs to, when the
    /// submitter named it: a campaign cycle, a sentinel, a person at a client,
    /// or a parent work item (see [`WorkSource`]).
    ///
    /// Stamped on the root event by whatever emitted it and propagated
    /// verbatim to every descendant, across span-opener boundaries and the
    /// maintenance fan-out, exactly like `trace_id` and `gather_id`. That is
    /// what lets the work-item ledger record the source off the event that
    /// opens an item's chain, however many hops below the root that is. `None`
    /// for an event recorded before the field existed, or whose root named no
    /// source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<WorkSource>,

    /// Event-type-specific payload.
    pub payload: serde_json::Value,
}

impl Event {
    /// Create a new event with a deterministic ID.
    pub fn new(
        event_type: EventType,
        project: String,
        throttle: Throttle,
        payload: serde_json::Value,
    ) -> Self {
        let occurred_at = UtcDateTime::now();
        let recorded_at = occurred_at;
        let id = Self::compute_id(&event_type, &project, &occurred_at, &payload);

        Self {
            id,
            event_type,
            project,
            occurred_at,
            recorded_at,
            throttle,
            trace_id: None,
            span_id: None,
            parent_span_id: None,
            causation_id: None,
            gather_id: None,
            source: None,
            payload,
        }
    }

    /// Attach a trace ID to this event (builder pattern).
    #[must_use]
    pub fn with_trace_id(mut self, trace_id: Option<String>) -> Self {
        self.trace_id = trace_id;
        self
    }

    /// Attach span IDs to this event (builder pattern). `parent_span_id = None`
    /// indicates a root span.
    #[must_use]
    pub fn with_span_ids(
        mut self,
        span_id: Option<String>,
        parent_span_id: Option<String>,
    ) -> Self {
        self.span_id = span_id;
        self.parent_span_id = parent_span_id;
        self
    }

    /// Attach the causal parent event ID to this event (builder pattern).
    ///
    /// `causation_id = None` indicates a root event with no causal parent.
    #[must_use]
    pub fn with_causation_id(mut self, causation_id: Option<String>) -> Self {
        self.causation_id = causation_id;
        self
    }

    /// Attach the fan-out group ID to this event (builder pattern).
    ///
    /// `gather_id = None` indicates an event outside any scatter/gather group.
    #[must_use]
    pub fn with_gather_id(mut self, gather_id: Option<String>) -> Self {
        self.gather_id = gather_id;
        self
    }

    /// Attach the typed work source to this event (builder pattern).
    ///
    /// `source = None` indicates a root whose submitter named no source.
    #[must_use]
    pub fn with_source(mut self, source: Option<WorkSource>) -> Self {
        self.source = source;
        self
    }

    pub fn payload_str(&self, key: &str) -> Option<&str> {
        self.payload.get(key).and_then(serde_json::Value::as_str)
    }

    pub fn payload_str_or<'a>(&'a self, key: &str, default: &'a str) -> &'a str {
        self.payload_str(key).unwrap_or(default)
    }

    pub fn payload_bool(&self, key: &str) -> Option<bool> {
        self.payload.get(key).and_then(serde_json::Value::as_bool)
    }

    pub fn payload_bool_or(&self, key: &str, default: bool) -> bool {
        self.payload_bool(key).unwrap_or(default)
    }

    pub fn payload_u64(&self, key: &str) -> Option<u64> {
        self.payload.get(key).and_then(serde_json::Value::as_u64)
    }

    pub fn payload_u64_or(&self, key: &str, default: u64) -> u64 {
        self.payload_u64(key).unwrap_or(default)
    }

    pub fn payload_i64(&self, key: &str) -> Option<i64> {
        self.payload.get(key).and_then(serde_json::Value::as_i64)
    }

    pub fn payload_i64_or(&self, key: &str, default: i64) -> i64 {
        self.payload_i64(key).unwrap_or(default)
    }

    /// Deserialize the event payload into a typed struct.
    ///
    /// Returns an error if the payload cannot be deserialized into `T`.
    /// Use this in task blocks to get a strongly-typed view of the trigger payload.
    ///
    /// # Errors
    ///
    /// Returns [`PayloadError::Deserialize`] if deserialization fails, carrying
    /// the event type and the underlying `serde_json` error so the caller can
    /// match on the failure mode. Coerces into `anyhow::Error` via `?` in
    /// contexts that return `anyhow::Result`.
    pub fn parse_payload<T: DeserializeOwned>(&self) -> Result<T, PayloadError> {
        serde_json::from_value(self.payload.clone()).map_err(|source| PayloadError::Deserialize {
            event_type: self.event_type.clone(),
            source,
        })
    }

    /// Serialize a typed payload struct into a `serde_json::Value`.
    ///
    /// Convenience for constructing `Event::new(…, event_type.with_payload(payload)?)`.
    ///
    /// # Errors
    ///
    /// Returns [`PayloadError::Serialize`] if serialization fails (extremely rare
    /// in practice). Coerces into `anyhow::Error` via `?`.
    pub fn serialize_payload<T: Serialize>(payload: &T) -> Result<serde_json::Value, PayloadError> {
        serde_json::to_value(payload).map_err(|source| PayloadError::Serialize { source })
    }

    /// Construct a new event derived from this event's `project` and `throttle`,
    /// with a different event type and a typed payload.
    ///
    /// Convenience over calling
    /// `Event::new(ty, self.project.clone(), self.throttle, Event::serialize_payload(&payload)?)`.
    ///
    /// # Errors
    ///
    /// Returns [`PayloadError::Serialize`] if serialization fails (extremely rare
    /// in practice). Coerces into `anyhow::Error` via `?`.
    pub fn with_payload<T: Serialize>(
        &self,
        event_type: EventType,
        payload: &T,
    ) -> Result<Event, PayloadError> {
        let payload = Self::serialize_payload(payload)?;
        Ok(Event::new(event_type, self.project.clone(), self.throttle, payload))
    }

    fn compute_id(
        event_type: &EventType,
        project: &str,
        occurred_at: &UtcDateTime,
        payload: &serde_json::Value,
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(event_type.as_str().as_bytes());
        hasher.update(project.as_bytes());
        hasher.update(occurred_at.to_rfc3339().as_bytes());
        hasher.update(payload.to_string().as_bytes());
        let hash = hasher.finalize();
        format!("evt_{}", hex::encode(&hash[..12]))
    }
}

/// Generate a fresh 128-bit trace ID as 32 lowercase hex characters.
///
/// The format is OpenTelemetry-compatible: no prefix, lowercase hex,
/// fixed length. Used as a workflow / cycle root identifier.
pub fn mint_trace_id() -> String {
    use rand::Rng as _;
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Generate a fresh 64-bit span ID as 16 lowercase hex characters.
///
/// The format is OpenTelemetry-compatible.
pub fn mint_span_id() -> String {
    use rand::Rng as _;
    let mut bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Generate a fresh fan-out group ID as `gth_` followed by 32 lowercase
/// hex characters.
///
/// The `gth_` prefix makes the ID self-describing and visually distinct
/// from `evt_` event IDs and the bare-hex trace/span IDs.
pub fn mint_gather_id() -> String {
    use rand::Rng as _;
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    format!("gth_{}", hex::encode(bytes))
}

/// True if `id` is a pre-OTel-tracing trace ID (legacy `trc_<uuid>` format).
///
/// Used by analysis and migration code to distinguish events written before
/// the OTel-shaped tracing cutover from new-format ones.
pub fn is_legacy_trace_id(id: &str) -> bool {
    id.starts_with("trc_")
}

/// Extension methods for extracting typed values from a `serde_json::Value` payload object.
///
/// Provides `str_or`, `bool_or`, `u64_or`, and `i64_or` to replace the repetitive
/// `.get(key).and_then(Value::as_T).unwrap_or(default)` pattern used across task blocks.
pub trait PayloadExt {
    fn str_or<'a>(&'a self, key: &str, default: &'a str) -> &'a str;
    fn bool_or(&self, key: &str, default: bool) -> bool;
    fn u64_or(&self, key: &str, default: u64) -> u64;
    fn i64_or(&self, key: &str, default: i64) -> i64;
}

impl PayloadExt for serde_json::Value {
    fn str_or<'a>(&'a self, key: &str, default: &'a str) -> &'a str {
        self.get(key).and_then(serde_json::Value::as_str).unwrap_or(default)
    }

    fn bool_or(&self, key: &str, default: bool) -> bool {
        self.get(key).and_then(serde_json::Value::as_bool).unwrap_or(default)
    }

    fn u64_or(&self, key: &str, default: u64) -> u64 {
        self.get(key).and_then(serde_json::Value::as_u64).unwrap_or(default)
    }

    fn i64_or(&self, key: &str, default: i64) -> i64 {
        self.get(key).and_then(serde_json::Value::as_i64).unwrap_or(default)
    }
}

/// Event types in the system.
///
/// The named variants are the **built-in** events shipped by the core
/// platform. The open-ended [`EventType::Custom`] variant lets third-party
/// blocks and workflows introduce their own event names without modifying this
/// enum — the SDK contract is *open* for extension.
///
/// The wire format is a single `snake_case` string (e.g. `"scan_requested"`).
/// Built-in variants serialize to their `snake_case` name; `Custom(s)` serializes
/// to `s` verbatim. Deserialization maps a known `snake_case` string to its
/// built-in variant and any other string to `Custom`. This keeps the JSON
/// representation byte-for-byte identical to the previous closed enum.
#[derive(Debug, Clone, PartialEq, Eq, Hash, strum::Display, strum::EnumString)]
#[strum(serialize_all = "snake_case")]
pub enum EventType {
    // Vulnerability remediation workflow
    ScanRequested,
    VulnerabilityDetected,
    MainBranchAudited,
    RemediationStarted,
    RemediationCompleted,
    ReleaseRequested,
    ReleaseCompleted,
    ReleasePipelineCompleted,
    LocalInstallCompleted,
    LocalSkillInstallCompleted,

    // Project lifecycle (used across workflows)
    /// Per-project validation lifecycle-end emitted inside maintenance runs.
    /// Distinct from `ValidationCompleted` (standalone validation workflow).
    ProjectValidationCompleted,
    ProjectIterationCompleted,
    ProjectMaintenanceCompleted,
    ProjectChangesCommitted,
    ProjectChangesPushed,

    // Maintenance sub-workflow triggers
    ProjectIterationRequested,
    ProjectMaintenanceRequested,
    ExecutionRequested,

    // Hardened one-shot task lifecycle
    TaskRunStarted,
    TaskReviewed,
    TaskRunCompleted,

    // Durable campaign formation
    CampaignAdvanceRequested,
    CampaignAdvanceCompleted,
    CampaignEscalated,
    /// A campaign stopped itself without human involvement — currently only an
    /// open provider circuit breaker. An operator-issued pause needs no event
    /// because the operator already knows; an automatic one has no observer, so
    /// without this the campaign would go quiet with nothing in the stream to
    /// explain why.
    CampaignPaused,
    CampaignRecoveryRecorded,
    CampaignRecoveryRechecked,
    InitiativeRecoveryRechecked,
    InitiativeRecoveryRecorded,
    CampaignCompleted,
    /// An operator stopped a campaign before its done-evidence was met. Unlike
    /// a pause — which the operator can see the effect of on the next advance —
    /// this is terminal, and it may have killed a running agent and disposed of
    /// that cycle's work. The event is what carries the reason and the
    /// disposition into the stream and the ops digest.
    CampaignCancelled,

    /// An owner added an initiative and its member references.
    InitiativeAdded,
    /// An owner decision was recorded and fanned out to member campaigns.
    InitiativeDecided,
    /// A nonbinding status observation was recorded without scheduling work.
    InitiativeStatusRecorded,
    /// An owner affirmed initiative completion.
    InitiativeCompleted,
    /// An owner cancelled an initiative.
    InitiativeCancelled,
    /// Request one read-only steering step for an initiative.
    InitiativeAdvanceRequested,
    /// Retains the steering prompt and its applied, stale or failed decision.
    InitiativeSteered,
    /// An owner changed a hold, recorded milestone evidence, or pinned a member.
    InitiativeOwnerActionRecorded,
    /// Apply an already committed, durable steering action.
    InitiativeActionRequested,
    /// A typed finding was recorded for initiative members.
    FindingRecorded,
    /// A member cycle landed after its formation saw a finding.
    FindingConsumed,

    // Work-item ledger — the durable record of one dispatched unit of work.
    //
    // `WorkItemStarted` has no `*Completed` partner: an item does not
    // "complete", it *settles*, into a state that may still hold an
    // obligation (preserved, needs a decision, failed). Naming the end
    // `WorkItemSettled` says that; `WorkItemCompleted` would not. This is the
    // owner-specified exception to the `*Started`/`*Completed` pairing rule.
    /// A unit of work entered the ledger.
    WorkItemSubmitted,
    /// An agent started on a ledger item.
    WorkItemStarted,
    /// A ledger item reached a settled state, with its disposition.
    WorkItemSettled,
    /// An operator stopped a ledger item.
    WorkItemCancelled,
    /// An operator took a queued item out of the scheduler's hands.
    WorkItemHeld,
    /// An operator returned a held item, or one waiting on a decision about
    /// a dependency, to the queue.
    WorkItemReleased,
    /// Foundry removed what a settled ledger item no longer needs: its
    /// worktree, its local task branch and its origin task branch. The
    /// disposition records what was removed and what was left. Emitted after
    /// a cancellation; a landing records the same evidence on its
    /// `WorkItemSettled`.
    WorkItemDisposed,
    /// An operator paused one or more pacing lanes: nothing in them starts
    /// until a `PacingResumed`. Running items are untouched.
    PacingPaused,
    /// An operator resumed one or more pacing lanes.
    PacingResumed,
    /// Domain fact: the trunk CI watch on a landed work item concluded
    /// (passed, failed, no run, or unavailable). See `crate::trunk_ci`.
    TrunkCiChecked,
    /// Scheduled or operator-invoked inventory and supersession check.
    WorkReconcileStarted,
    /// Reconciliation report, including explicit inspection failures.
    WorkReconcileCompleted,

    // Validation workflow
    ValidationRequested,
    /// Emitted by the standalone validation workflow (`ValidationRequested` →
    /// `ValidationCompleted`). Not to be confused with
    /// `ProjectValidationCompleted`, which is the per-project validation
    /// lifecycle-end inside maintenance runs.
    ValidationCompleted,

    // Run lifecycle — cycle (system-level) and project (per-project) pair
    MaintenanceCycleStarted,
    MaintenanceCycleCompleted,
    ProjectRunStarted,
    ProjectRunCompleted,
    /// Command: per-project traces are persisted, render the run summary.
    MaintenanceSummaryRequested,
    /// Fact: `GenerateSummary` wrote the run's summary. Carries
    /// `MaintenanceSummaryWrittenPayload`, including a fleet-wide failure
    /// when most projects failed with one cause.
    MaintenanceSummaryWritten,

    // Release audit
    ReleaseTagAudited,

    // Native gate orchestration workflow
    /// Single-step domain fact; no `*Started` partner required — the block is a
    /// transform/route, not a multi-step span-opening operation.
    GateResolutionCompleted,
    /// Single-step domain fact; no `*Started` partner required — the block is a
    /// transform/route, not a multi-step span-opening operation.
    PreflightCompleted,
    /// Single-step domain fact; no `*Started` partner required — the block is a
    /// transform/route, not a multi-step span-opening operation.
    ExecutionCompleted,
    /// Single-step domain fact; no `*Started` partner required — the block is a
    /// transform/route, not a multi-step span-opening operation.
    GateVerificationCompleted,
    RetryRequested,
    /// Single-step domain fact; no `*Started` partner required — the block is a
    /// transform/route, not a multi-step span-opening operation.
    SummarizeCompleted,

    // Native iterate workflow (Phase 3)
    /// Single-step domain fact; no `*Started` partner required — the block is a
    /// transform/route, not a multi-step span-opening operation.
    CharterCheckCompleted,
    /// Single-step domain fact; no `*Started` partner required — the block is a
    /// transform/route, not a multi-step span-opening operation.
    AssessmentCompleted,
    /// Single-step domain fact; no `*Started` partner required — the block is a
    /// transform/route, not a multi-step span-opening operation.
    TriageCompleted,
    /// Single-step domain fact; no `*Started` partner required — the block is a
    /// transform/route, not a multi-step span-opening operation.
    PlanCompleted,

    // Strategic loop workflow (nested iteration)
    StrategicAssessmentCompleted,
    StrategicCycleStarted,
    StrategicCycleCompleted,
    InnerIterationStarted,
    InnerIterationCompleted,

    // Drift scout workflow
    DriftAssessmentRequested,
    DriftAssessmentCompleted,

    // Pipeline health workflow
    PipelineCheckRequested,
    PipelineChecked,

    // Commit-digest workflow (daily proactive summary of registered projects)
    CommitDigestStarted,
    /// Domain sensing fact: the commit digest workflow has observed/collected
    /// the commits to summarize. Retained as a specific past participle per the
    /// taxonomy (like `VulnerabilityDetected`, `MainBranchAudited`) because
    /// "Observed" adds domain meaning over "Completed".
    CommitsObserved,
    CommitSummaryCompleted,
    CommitDigestCompleted,

    // Ops-digest workflow (periodic summary of MBOS operational events)
    OpsDigestStarted,
    /// Domain sensing fact: the ops digest workflow has observed/collected the
    /// ops events to summarize. Retained as a specific past participle per the
    /// taxonomy (like `VulnerabilityDetected`, `MainBranchAudited`) because
    /// "Observed" adds domain meaning over "Completed".
    OpsObserved,
    OpsSummaryCompleted,
    OpsDigestCompleted,
    /// Durable executive investigation state changed.
    ExecutiveInvestigationUpdated,

    // Post-maintenance failure triage formation (propose-only)
    /// Lifecycle end: post-maintenance failure triage completed.
    /// Carries `MaintenanceTriageCompletedPayload` with classified verdicts and infra incidents.
    /// Emitted once by `TriageMaintenance`; the digest writer consumes it.
    MaintenanceTriageCompleted,
    /// Terminal fact: the triage digest has been written to disk. Emitted by
    /// `WriteTriageDigest` and consumed by nothing — a distinct type from
    /// `MaintenanceTriageCompleted` so the writer does not re-trigger itself
    /// (the self-emit loop that previously ran the event log away).
    MaintenanceTriageDigestWritten,

    // Supply-chain scan formation (nightly working-tree dependency advisory scan)
    /// Cycle-root emitted by the `nightly-supply-chain` sentinel.
    SupplyChainScanStarted,
    /// Domain sensing fact: every managed project's working tree has been scanned
    /// for dependency advisories and each finding classified against that repo's
    /// committed `.supply-chain-allow.json`. Retained as a specific past participle
    /// (like `VulnerabilityDetected`) because "Scanned" adds domain meaning.
    SupplyChainScanned,
    /// Domain sensing fact: each live finding has been triaged against its fix
    /// availability (fixable vs policy-call) and any mechanically-safe fixes
    /// applied. Sits between the scan and the digest. Carries the scan through.
    SupplyChainRemediated,
    /// Lifecycle end: the supply-chain advisory digest has been written (or skipped).
    SupplyChainScanCompleted,

    // Dependency update policy (classification, maintain brief, majors lane)
    /// Command: classify one project's dependency updates on demand and plan
    /// its majors, without applying anything.
    DependencyReviewRequested,
    /// Domain fact: a project's direct dependencies have been classified
    /// (patch / minor / major) and the maintain brief decided. Emitted before
    /// the maintain agent runs, after maintenance completes, and on review.
    DependencyUpdatesClassified,
    /// Domain fact: the majors lane decided, per major upgrade, whether it is
    /// dispatched as its own task, deduped, over a cap, deferred or proposed.
    MajorUpgradesPlanned,

    // Hello-world workflow (validates engine mechanics)
    GreetingRequested,
    GreetingComposed,
    GreetingDelivered,

    // Agent session lifecycle (visibility for Foundry-launched agents)
    AgentSessionStarted,
    AgentSessionEnded,

    /// An open-ended, contributor-defined event type. Carries its `snake_case`
    /// wire name. Lets blocks outside the core platform introduce new events
    /// (and thus new workflows) without editing this enum.
    ///
    /// `#[strum(default)]` makes `FromStr` route any unrecognized string here,
    /// so parsing is total: every string maps to some `EventType`.
    #[strum(default)]
    Custom(String),
}

impl EventType {
    /// The `snake_case` wire name of this event type.
    ///
    /// Returns an owned `String` because [`EventType::Custom`] borrows a
    /// heap-allocated name; built-in variants render via strum `Display`. The
    /// `Display` impl is the single source of truth for the mapping.
    pub fn as_str(&self) -> String {
        self.to_string()
    }

    /// True if this event type is a registered **span opener** — meaning the
    /// engine's stamping pass should mint a fresh `span_id` for this event
    /// and parent it to the emitting block's `span_id`.
    ///
    /// See the `OTel` nested tracing design spec for the full model.
    ///
    /// # Compiler-enforced exhaustiveness
    ///
    /// This method is an intentionally exhaustive `match` with **no wildcard
    /// arm**. Every `EventType` variant must be classified here as opener
    /// (`true`) or non-opener (`false`). Adding a new `EventType` variant
    /// without classifying it in this `match` is a **compile error** — the
    /// compiler, not discipline, keeps the list complete. The single
    /// authoritative site for the span-opener decision is this function.
    ///
    /// [`EventType::Custom`] is always `false`; custom third-party workflow
    /// root events can register as span openers at runtime via
    /// `Engine::with_span_openers`.
    #[expect(
        clippy::too_many_lines,
        reason = "Keep every event explicitly classified in one exhaustive match"
    )]
    pub fn is_span_opener(&self) -> bool {
        match self {
            // Cycle roots and lifecycle starts open a distinct unit of work.
            EventType::MaintenanceCycleStarted
            | EventType::ProjectRunStarted
            | EventType::ProjectIterationRequested
            | EventType::ProjectMaintenanceRequested
            | EventType::ExecutionRequested
            | EventType::TaskRunStarted
            | EventType::CampaignAdvanceRequested
            | EventType::InitiativeAdvanceRequested
            | EventType::InitiativeActionRequested
            | EventType::ValidationRequested
            | EventType::DriftAssessmentRequested
            | EventType::ReleaseRequested
            | EventType::PipelineCheckRequested
            | EventType::GreetingRequested
            | EventType::RemediationStarted
            | EventType::StrategicCycleStarted
            | EventType::InnerIterationStarted
            | EventType::MaintenanceSummaryRequested
            | EventType::CommitDigestStarted
            | EventType::WorkReconcileStarted
            | EventType::OpsDigestStarted
            | EventType::SupplyChainScanStarted
            | EventType::DependencyReviewRequested => true,
            // Facts and intermediate steps belong to an existing span.
            EventType::ScanRequested
            | EventType::VulnerabilityDetected
            | EventType::MainBranchAudited
            | EventType::RemediationCompleted
            | EventType::ReleaseCompleted
            | EventType::ReleasePipelineCompleted
            | EventType::LocalInstallCompleted
            | EventType::LocalSkillInstallCompleted
            | EventType::ProjectValidationCompleted
            | EventType::ProjectIterationCompleted
            | EventType::ProjectMaintenanceCompleted
            | EventType::ProjectChangesCommitted
            | EventType::ProjectChangesPushed
            | EventType::TaskReviewed
            | EventType::TaskRunCompleted
            | EventType::CampaignAdvanceCompleted
            | EventType::CampaignEscalated
            | EventType::CampaignRecoveryRechecked
            | EventType::InitiativeRecoveryRechecked
            | EventType::CampaignRecoveryRecorded
            | EventType::InitiativeRecoveryRecorded
            | EventType::CampaignPaused
            | EventType::CampaignCompleted
            | EventType::CampaignCancelled
            | EventType::InitiativeAdded
            | EventType::InitiativeStatusRecorded
            | EventType::InitiativeDecided
            | EventType::InitiativeCompleted
            | EventType::InitiativeCancelled
            | EventType::InitiativeSteered
            | EventType::InitiativeOwnerActionRecorded
            | EventType::FindingRecorded
            | EventType::FindingConsumed
            | EventType::WorkItemSubmitted
            | EventType::WorkItemStarted
            | EventType::WorkItemSettled
            | EventType::WorkReconcileCompleted
            | EventType::WorkItemCancelled
            | EventType::WorkItemHeld
            | EventType::WorkItemReleased
            | EventType::WorkItemDisposed
            | EventType::PacingPaused
            | EventType::PacingResumed
            | EventType::TrunkCiChecked
            | EventType::ValidationCompleted
            | EventType::MaintenanceCycleCompleted
            | EventType::MaintenanceSummaryWritten
            | EventType::ProjectRunCompleted
            | EventType::ReleaseTagAudited
            | EventType::GateResolutionCompleted
            | EventType::PreflightCompleted
            | EventType::ExecutionCompleted
            | EventType::GateVerificationCompleted
            | EventType::RetryRequested
            | EventType::SummarizeCompleted
            | EventType::CharterCheckCompleted
            | EventType::AssessmentCompleted
            | EventType::TriageCompleted
            | EventType::PlanCompleted
            | EventType::StrategicAssessmentCompleted
            | EventType::StrategicCycleCompleted
            | EventType::InnerIterationCompleted
            | EventType::DriftAssessmentCompleted
            | EventType::PipelineChecked
            | EventType::CommitsObserved
            | EventType::CommitSummaryCompleted
            | EventType::CommitDigestCompleted
            | EventType::OpsObserved
            | EventType::OpsSummaryCompleted
            | EventType::ExecutiveInvestigationUpdated
            | EventType::OpsDigestCompleted
            | EventType::MaintenanceTriageCompleted
            | EventType::MaintenanceTriageDigestWritten
            | EventType::SupplyChainScanned
            | EventType::SupplyChainRemediated
            | EventType::SupplyChainScanCompleted
            | EventType::DependencyUpdatesClassified
            | EventType::MajorUpgradesPlanned
            | EventType::GreetingComposed
            | EventType::GreetingDelivered
            | EventType::AgentSessionStarted
            | EventType::AgentSessionEnded
            | EventType::Custom(_) => false,
        }
    }
}

// Hand-rolled serde so the wire format stays a single snake_case string for
// every variant — including `Custom(s)`, which serializes to `s` verbatim
// rather than serde's default externally-tagged `{"custom": "s"}`. This keeps
// the JSON byte-for-byte identical to the previous closed enum.
impl Serialize for EventType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for EventType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        // `FromStr` is total thanks to the `#[strum(default)]` Custom variant.
        Ok(s.parse().expect("EventType::from_str is infallible (Custom default)"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_serializes_to_evt_cli_compatible_schema() {
        let event = Event::new(
            EventType::VulnerabilityDetected,
            "project".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        );
        let json = serde_json::to_value(&event).unwrap();

        // evt-cli required fields must be present
        assert!(json.get("id").is_some(), "id field must be present");
        assert!(
            json.get("event_type").is_some(),
            "event_type field must be present (not 'type')"
        );
        assert!(json.get("project").is_some(), "project field must be present");
        assert!(json.get("occurred_at").is_some(), "occurred_at field must be present");
        assert!(json.get("recorded_at").is_some(), "recorded_at field must be present");
        assert!(json.get("payload").is_some(), "payload field must be present");

        // event_type must serialize as snake_case string
        assert_eq!(json["event_type"], "vulnerability_detected");

        // timestamps must be RFC3339 parseable strings
        let occurred_at = json["occurred_at"].as_str().expect("occurred_at must be a string");
        crate::time::UtcDateTime::parse_from_rfc3339(occurred_at)
            .expect("occurred_at must be RFC3339 formatted");

        let recorded_at = json["recorded_at"].as_str().expect("recorded_at must be a string");
        crate::time::UtcDateTime::parse_from_rfc3339(recorded_at)
            .expect("recorded_at must be RFC3339 formatted");
    }

    #[test]
    fn all_event_type_variants_serialize_as_snake_case() {
        let cases = [
            (EventType::ScanRequested, "scan_requested"),
            (EventType::VulnerabilityDetected, "vulnerability_detected"),
            (EventType::MainBranchAudited, "main_branch_audited"),
            (EventType::RemediationStarted, "remediation_started"),
            (EventType::RemediationCompleted, "remediation_completed"),
            (EventType::ReleaseRequested, "release_requested"),
            (EventType::ReleaseCompleted, "release_completed"),
            (EventType::ReleasePipelineCompleted, "release_pipeline_completed"),
            (EventType::LocalInstallCompleted, "local_install_completed"),
            (EventType::LocalSkillInstallCompleted, "local_skill_install_completed"),
            (EventType::ProjectValidationCompleted, "project_validation_completed"),
            (EventType::ProjectIterationCompleted, "project_iteration_completed"),
            (EventType::ProjectMaintenanceCompleted, "project_maintenance_completed"),
            (EventType::ProjectChangesCommitted, "project_changes_committed"),
            (EventType::ProjectChangesPushed, "project_changes_pushed"),
            (EventType::ProjectIterationRequested, "project_iteration_requested"),
            (EventType::ProjectMaintenanceRequested, "project_maintenance_requested"),
            (EventType::ExecutionRequested, "execution_requested"),
            (EventType::TaskRunStarted, "task_run_started"),
            (EventType::TaskReviewed, "task_reviewed"),
            (EventType::TaskRunCompleted, "task_run_completed"),
            (EventType::CampaignAdvanceRequested, "campaign_advance_requested"),
            (EventType::CampaignAdvanceCompleted, "campaign_advance_completed"),
            (EventType::CampaignEscalated, "campaign_escalated"),
            (EventType::CampaignPaused, "campaign_paused"),
            (EventType::CampaignCompleted, "campaign_completed"),
            (EventType::CampaignCancelled, "campaign_cancelled"),
            (EventType::WorkItemSubmitted, "work_item_submitted"),
            (EventType::WorkItemStarted, "work_item_started"),
            (EventType::WorkItemSettled, "work_item_settled"),
            (EventType::WorkItemCancelled, "work_item_cancelled"),
            (EventType::WorkItemHeld, "work_item_held"),
            (EventType::WorkItemReleased, "work_item_released"),
            (EventType::WorkItemDisposed, "work_item_disposed"),
            (EventType::PacingPaused, "pacing_paused"),
            (EventType::PacingResumed, "pacing_resumed"),
            (EventType::TrunkCiChecked, "trunk_ci_checked"),
            (EventType::WorkReconcileStarted, "work_reconcile_started"),
            (EventType::WorkReconcileCompleted, "work_reconcile_completed"),
            (EventType::ValidationRequested, "validation_requested"),
            (EventType::ValidationCompleted, "validation_completed"),
            (EventType::MaintenanceCycleStarted, "maintenance_cycle_started"),
            (EventType::MaintenanceCycleCompleted, "maintenance_cycle_completed"),
            (EventType::ProjectRunStarted, "project_run_started"),
            (EventType::ProjectRunCompleted, "project_run_completed"),
            (EventType::MaintenanceSummaryRequested, "maintenance_summary_requested"),
            (EventType::ReleaseTagAudited, "release_tag_audited"),
            (EventType::GateResolutionCompleted, "gate_resolution_completed"),
            (EventType::PreflightCompleted, "preflight_completed"),
            (EventType::ExecutionCompleted, "execution_completed"),
            (EventType::GateVerificationCompleted, "gate_verification_completed"),
            (EventType::RetryRequested, "retry_requested"),
            (EventType::SummarizeCompleted, "summarize_completed"),
            (EventType::CharterCheckCompleted, "charter_check_completed"),
            (EventType::AssessmentCompleted, "assessment_completed"),
            (EventType::TriageCompleted, "triage_completed"),
            (EventType::PlanCompleted, "plan_completed"),
            (EventType::StrategicAssessmentCompleted, "strategic_assessment_completed"),
            (EventType::StrategicCycleStarted, "strategic_cycle_started"),
            (EventType::StrategicCycleCompleted, "strategic_cycle_completed"),
            (EventType::InnerIterationStarted, "inner_iteration_started"),
            (EventType::InnerIterationCompleted, "inner_iteration_completed"),
            (EventType::DriftAssessmentRequested, "drift_assessment_requested"),
            (EventType::DriftAssessmentCompleted, "drift_assessment_completed"),
            (EventType::PipelineCheckRequested, "pipeline_check_requested"),
            (EventType::PipelineChecked, "pipeline_checked"),
            (EventType::CommitDigestStarted, "commit_digest_started"),
            (EventType::CommitsObserved, "commits_observed"),
            (EventType::CommitSummaryCompleted, "commit_summary_completed"),
            (EventType::CommitDigestCompleted, "commit_digest_completed"),
            (EventType::OpsDigestStarted, "ops_digest_started"),
            (EventType::OpsObserved, "ops_observed"),
            (EventType::OpsSummaryCompleted, "ops_summary_completed"),
            (EventType::OpsDigestCompleted, "ops_digest_completed"),
            (EventType::MaintenanceSummaryWritten, "maintenance_summary_written"),
            (EventType::MaintenanceTriageCompleted, "maintenance_triage_completed"),
            (EventType::MaintenanceTriageDigestWritten, "maintenance_triage_digest_written"),
            (EventType::SupplyChainScanStarted, "supply_chain_scan_started"),
            (EventType::SupplyChainScanned, "supply_chain_scanned"),
            (EventType::SupplyChainRemediated, "supply_chain_remediated"),
            (EventType::SupplyChainScanCompleted, "supply_chain_scan_completed"),
            (EventType::DependencyReviewRequested, "dependency_review_requested"),
            (EventType::DependencyUpdatesClassified, "dependency_updates_classified"),
            (EventType::MajorUpgradesPlanned, "major_upgrades_planned"),
            (EventType::GreetingRequested, "greeting_requested"),
            (EventType::GreetingComposed, "greeting_composed"),
            (EventType::GreetingDelivered, "greeting_delivered"),
        ];

        for (variant, expected) in &cases {
            let serialized = serde_json::to_value(variant).unwrap();
            assert_eq!(
                serialized,
                serde_json::Value::String((*expected).to_string()),
                "EventType::{variant:?} should serialize as {expected:?}",
            );
        }
    }

    #[test]
    fn all_variants_round_trip_through_from_str() {
        let cases = [
            (EventType::ScanRequested, "scan_requested"),
            (EventType::VulnerabilityDetected, "vulnerability_detected"),
            (EventType::MainBranchAudited, "main_branch_audited"),
            (EventType::RemediationStarted, "remediation_started"),
            (EventType::RemediationCompleted, "remediation_completed"),
            (EventType::ReleaseRequested, "release_requested"),
            (EventType::ReleaseCompleted, "release_completed"),
            (EventType::ReleasePipelineCompleted, "release_pipeline_completed"),
            (EventType::LocalInstallCompleted, "local_install_completed"),
            (EventType::LocalSkillInstallCompleted, "local_skill_install_completed"),
            (EventType::ProjectValidationCompleted, "project_validation_completed"),
            (EventType::ProjectIterationCompleted, "project_iteration_completed"),
            (EventType::ProjectMaintenanceCompleted, "project_maintenance_completed"),
            (EventType::ProjectChangesCommitted, "project_changes_committed"),
            (EventType::ProjectChangesPushed, "project_changes_pushed"),
            (EventType::ProjectIterationRequested, "project_iteration_requested"),
            (EventType::ProjectMaintenanceRequested, "project_maintenance_requested"),
            (EventType::ExecutionRequested, "execution_requested"),
            (EventType::TaskRunStarted, "task_run_started"),
            (EventType::TaskReviewed, "task_reviewed"),
            (EventType::TaskRunCompleted, "task_run_completed"),
            (EventType::CampaignAdvanceRequested, "campaign_advance_requested"),
            (EventType::CampaignAdvanceCompleted, "campaign_advance_completed"),
            (EventType::CampaignEscalated, "campaign_escalated"),
            (EventType::CampaignPaused, "campaign_paused"),
            (EventType::CampaignCompleted, "campaign_completed"),
            (EventType::CampaignCancelled, "campaign_cancelled"),
            (EventType::WorkItemSubmitted, "work_item_submitted"),
            (EventType::WorkItemStarted, "work_item_started"),
            (EventType::WorkItemSettled, "work_item_settled"),
            (EventType::WorkItemCancelled, "work_item_cancelled"),
            (EventType::WorkItemHeld, "work_item_held"),
            (EventType::WorkItemReleased, "work_item_released"),
            (EventType::WorkItemDisposed, "work_item_disposed"),
            (EventType::PacingPaused, "pacing_paused"),
            (EventType::PacingResumed, "pacing_resumed"),
            (EventType::TrunkCiChecked, "trunk_ci_checked"),
            (EventType::WorkReconcileStarted, "work_reconcile_started"),
            (EventType::WorkReconcileCompleted, "work_reconcile_completed"),
            (EventType::ValidationRequested, "validation_requested"),
            (EventType::ValidationCompleted, "validation_completed"),
            (EventType::MaintenanceCycleStarted, "maintenance_cycle_started"),
            (EventType::MaintenanceCycleCompleted, "maintenance_cycle_completed"),
            (EventType::ProjectRunStarted, "project_run_started"),
            (EventType::ProjectRunCompleted, "project_run_completed"),
            (EventType::MaintenanceSummaryRequested, "maintenance_summary_requested"),
            (EventType::ReleaseTagAudited, "release_tag_audited"),
            (EventType::GateResolutionCompleted, "gate_resolution_completed"),
            (EventType::PreflightCompleted, "preflight_completed"),
            (EventType::ExecutionCompleted, "execution_completed"),
            (EventType::GateVerificationCompleted, "gate_verification_completed"),
            (EventType::RetryRequested, "retry_requested"),
            (EventType::SummarizeCompleted, "summarize_completed"),
            (EventType::CharterCheckCompleted, "charter_check_completed"),
            (EventType::AssessmentCompleted, "assessment_completed"),
            (EventType::TriageCompleted, "triage_completed"),
            (EventType::PlanCompleted, "plan_completed"),
            (EventType::StrategicAssessmentCompleted, "strategic_assessment_completed"),
            (EventType::StrategicCycleStarted, "strategic_cycle_started"),
            (EventType::StrategicCycleCompleted, "strategic_cycle_completed"),
            (EventType::InnerIterationStarted, "inner_iteration_started"),
            (EventType::InnerIterationCompleted, "inner_iteration_completed"),
            (EventType::DriftAssessmentRequested, "drift_assessment_requested"),
            (EventType::DriftAssessmentCompleted, "drift_assessment_completed"),
            (EventType::PipelineCheckRequested, "pipeline_check_requested"),
            (EventType::PipelineChecked, "pipeline_checked"),
            (EventType::CommitDigestStarted, "commit_digest_started"),
            (EventType::CommitsObserved, "commits_observed"),
            (EventType::CommitSummaryCompleted, "commit_summary_completed"),
            (EventType::CommitDigestCompleted, "commit_digest_completed"),
            (EventType::OpsDigestStarted, "ops_digest_started"),
            (EventType::OpsObserved, "ops_observed"),
            (EventType::OpsSummaryCompleted, "ops_summary_completed"),
            (EventType::OpsDigestCompleted, "ops_digest_completed"),
            (EventType::MaintenanceSummaryWritten, "maintenance_summary_written"),
            (EventType::MaintenanceTriageCompleted, "maintenance_triage_completed"),
            (EventType::MaintenanceTriageDigestWritten, "maintenance_triage_digest_written"),
            (EventType::SupplyChainScanStarted, "supply_chain_scan_started"),
            (EventType::SupplyChainScanned, "supply_chain_scanned"),
            (EventType::SupplyChainRemediated, "supply_chain_remediated"),
            (EventType::SupplyChainScanCompleted, "supply_chain_scan_completed"),
            (EventType::DependencyReviewRequested, "dependency_review_requested"),
            (EventType::DependencyUpdatesClassified, "dependency_updates_classified"),
            (EventType::MajorUpgradesPlanned, "major_upgrades_planned"),
            (EventType::GreetingRequested, "greeting_requested"),
            (EventType::GreetingComposed, "greeting_composed"),
            (EventType::GreetingDelivered, "greeting_delivered"),
        ];

        for (variant, expected_str) in &cases {
            assert_eq!(variant.as_str(), *expected_str, "as_str for {variant:?}");
            assert_eq!(&format!("{variant}"), *expected_str, "Display for {variant:?}");
            let parsed: EventType =
                expected_str.parse().unwrap_or_else(|_| panic!("should parse {expected_str}"));
            assert_eq!(&parsed, variant, "FromStr for {expected_str}");
        }
    }

    #[test]
    fn event_id_is_deterministic() {
        let payload = serde_json::json!({"severity": "high"});
        let event_type = EventType::VulnerabilityDetected;
        let project = "hone-cli".to_string();
        let now = UtcDateTime::now();

        let id1 = Event::compute_id(&event_type, &project, &now, &payload);
        let id2 = Event::compute_id(&event_type, &project, &now, &payload);

        assert_eq!(id1, id2);
        assert!(id1.starts_with("evt_"));
    }

    #[test]
    fn trace_id_omitted_from_json_when_none() {
        let event = Event::new(
            EventType::GreetingRequested,
            "test".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        );
        let json = serde_json::to_value(&event).unwrap();
        assert!(json.get("trace_id").is_none(), "trace_id should be absent when None");
    }

    #[test]
    fn trace_id_present_in_json_when_set() {
        let trace_id = super::mint_trace_id();
        let event = Event::new(
            EventType::GreetingRequested,
            "test".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        )
        .with_trace_id(Some(trace_id.clone()));
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["trace_id"], trace_id);
    }

    #[test]
    fn trace_id_deserialized_as_none_when_absent() {
        let json = r#"{
            "id": "evt_test",
            "event_type": "greeting_requested",
            "project": "test",
            "occurred_at": "2026-01-01T00:00:00Z",
            "recorded_at": "2026-01-01T00:00:00Z",
            "throttle": "full",
            "payload": {}
        }"#;
        let event: Event = serde_json::from_str(json).unwrap();
        assert!(event.trace_id.is_none());
    }

    #[test]
    fn trace_id_round_trip() {
        let trace_id = super::mint_trace_id();
        let event = Event::new(
            EventType::GreetingRequested,
            "test".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        )
        .with_trace_id(Some(trace_id.clone()));
        let json = serde_json::to_string(&event).unwrap();
        let restored: Event = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.trace_id, Some(trace_id));
    }

    #[test]
    fn mint_trace_id_produces_32_hex_chars() {
        let id = super::mint_trace_id();
        assert_eq!(id.len(), 32, "trace_id must be exactly 32 hex chars");
        assert!(
            id.chars()
                .all(|c| c.is_ascii_hexdigit() && (c.is_ascii_digit() || c.is_ascii_lowercase())),
            "trace_id must be lowercase hex only: {id}"
        );
    }

    #[test]
    fn mint_trace_id_unique() {
        let id1 = super::mint_trace_id();
        let id2 = super::mint_trace_id();
        assert_ne!(id1, id2);
    }

    #[test]
    fn is_legacy_trace_id_recognizes_old_format() {
        assert!(super::is_legacy_trace_id("trc_abc123"));
        assert!(!super::is_legacy_trace_id(&super::mint_trace_id()));
        assert!(!super::is_legacy_trace_id(""));
    }

    #[test]
    fn mint_span_id_produces_16_hex_chars() {
        let id = super::mint_span_id();
        assert_eq!(id.len(), 16, "span_id must be exactly 16 hex chars");
        assert!(
            id.chars()
                .all(|c| c.is_ascii_hexdigit() && (c.is_ascii_digit() || c.is_ascii_lowercase())),
            "span_id must be lowercase hex only: {id}"
        );
        assert_ne!(id, super::mint_span_id(), "two mints must differ");
    }

    #[test]
    fn maintenance_triage_completed_serializes_snake_case() {
        let value = serde_json::to_value(EventType::MaintenanceTriageCompleted).unwrap();
        assert_eq!(value, serde_json::json!("maintenance_triage_completed"));
    }

    #[test]
    fn maintenance_triage_completed_round_trips_via_serde() {
        let json = serde_json::to_string(&EventType::MaintenanceTriageCompleted).unwrap();
        assert_eq!(json, "\"maintenance_triage_completed\"");
        let back: EventType = serde_json::from_str(&json).unwrap();
        assert_eq!(back, EventType::MaintenanceTriageCompleted);
    }

    #[test]
    fn maintenance_triage_completed_is_not_a_span_opener() {
        assert!(!EventType::MaintenanceTriageCompleted.is_span_opener());
    }

    #[test]
    fn agent_session_started_serializes_snake_case() {
        let value = serde_json::to_value(EventType::AgentSessionStarted).unwrap();
        assert_eq!(value, serde_json::json!("agent_session_started"));
    }

    #[test]
    fn agent_session_ended_serializes_snake_case() {
        let value = serde_json::to_value(EventType::AgentSessionEnded).unwrap();
        assert_eq!(value, serde_json::json!("agent_session_ended"));
    }

    #[test]
    fn agent_session_event_type_round_trips_via_strum() {
        use std::str::FromStr;
        assert_eq!(
            EventType::from_str("agent_session_started").unwrap(),
            EventType::AgentSessionStarted
        );
        assert_eq!(
            EventType::from_str("agent_session_ended").unwrap(),
            EventType::AgentSessionEnded
        );
    }

    #[test]
    fn span_fields_round_trip_when_present() {
        let event = Event::new(
            EventType::VulnerabilityDetected,
            "p".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        )
        .with_trace_id(Some("0123456789abcdef0123456789abcdef".to_string()))
        .with_span_ids(Some("0123456789abcdef".to_string()), Some("fedcba9876543210".to_string()));

        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["span_id"], "0123456789abcdef");
        assert_eq!(json["parent_span_id"], "fedcba9876543210");

        let restored: Event = serde_json::from_value(json).unwrap();
        assert_eq!(restored.span_id.as_deref(), Some("0123456789abcdef"));
        assert_eq!(restored.parent_span_id.as_deref(), Some("fedcba9876543210"));
    }

    #[test]
    fn span_fields_omitted_from_json_when_none() {
        let event = Event::new(
            EventType::VulnerabilityDetected,
            "p".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        );
        let json = serde_json::to_value(&event).unwrap();
        assert!(json.get("span_id").is_none(), "span_id must be absent when None");
        assert!(json.get("parent_span_id").is_none(), "parent_span_id must be absent when None");
    }

    #[test]
    fn event_id_does_not_depend_on_span_fields() {
        let base = Event::new(
            EventType::VulnerabilityDetected,
            "p".to_string(),
            Throttle::Full,
            serde_json::json!({"x": 1}),
        );
        let with_spans = base
            .clone()
            .with_trace_id(Some(super::mint_trace_id()))
            .with_span_ids(Some(super::mint_span_id()), Some(super::mint_span_id()));
        assert_eq!(base.id, with_spans.id, "span metadata must not change Event::id");
    }

    #[test]
    fn causation_id_defaults_to_none() {
        let event = Event::new(
            EventType::GreetingRequested,
            "test".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        );
        assert!(event.causation_id.is_none(), "new events have no causal parent");
    }

    #[test]
    fn causation_id_omitted_from_json_when_none() {
        let event = Event::new(
            EventType::GreetingRequested,
            "test".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        );
        let json = serde_json::to_value(&event).unwrap();
        assert!(
            json.get("causation_id").is_none(),
            "causation_id must be absent from JSON when None"
        );
    }

    #[test]
    fn causation_id_round_trips_when_present() {
        let event = Event::new(
            EventType::GreetingComposed,
            "test".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        )
        .with_causation_id(Some("evt_abc123".to_string()));
        let json = serde_json::to_string(&event).unwrap();
        let restored: Event = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.causation_id.as_deref(), Some("evt_abc123"));
    }

    #[test]
    fn causation_id_deserialized_as_none_when_absent() {
        // Legacy events written before causation tracking must still parse.
        let json = r#"{
            "id": "evt_test",
            "event_type": "greeting_requested",
            "project": "test",
            "occurred_at": "2026-01-01T00:00:00Z",
            "recorded_at": "2026-01-01T00:00:00Z",
            "throttle": "full",
            "payload": {}
        }"#;
        let event: Event = serde_json::from_str(json).unwrap();
        assert!(event.causation_id.is_none());
    }

    #[test]
    fn event_id_does_not_depend_on_causation_id() {
        let base = Event::new(
            EventType::VulnerabilityDetected,
            "p".to_string(),
            Throttle::Full,
            serde_json::json!({"x": 1}),
        );
        let with_causation = base.clone().with_causation_id(Some("evt_parent".to_string()));
        assert_eq!(base.id, with_causation.id, "causation_id must not change Event::id");
    }

    #[test]
    fn gather_id_defaults_to_none() {
        let event = Event::new(
            EventType::GreetingRequested,
            "test".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        );
        assert!(event.gather_id.is_none(), "new events belong to no fan-out group");
    }

    #[test]
    fn gather_id_omitted_from_json_when_none() {
        let event = Event::new(
            EventType::GreetingRequested,
            "test".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        );
        let json = serde_json::to_value(&event).unwrap();
        assert!(json.get("gather_id").is_none(), "gather_id must be absent from JSON when None");
    }

    #[test]
    fn gather_id_round_trips_when_present() {
        let event = Event::new(
            EventType::GreetingComposed,
            "test".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        )
        .with_gather_id(Some("gth_abc123".to_string()));
        let json = serde_json::to_string(&event).unwrap();
        let restored: Event = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.gather_id.as_deref(), Some("gth_abc123"));
    }

    #[test]
    fn gather_id_deserialized_as_none_when_absent() {
        // Legacy events written before fan-out coordination must still parse.
        let json = r#"{
            "id": "evt_test",
            "event_type": "greeting_requested",
            "project": "test",
            "occurred_at": "2026-01-01T00:00:00Z",
            "recorded_at": "2026-01-01T00:00:00Z",
            "throttle": "full",
            "payload": {}
        }"#;
        let event: Event = serde_json::from_str(json).unwrap();
        assert!(event.gather_id.is_none());
    }

    #[test]
    fn source_defaults_to_none_and_is_omitted_from_json() {
        let event = Event::new(
            EventType::GreetingRequested,
            "test".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        );
        assert!(event.source.is_none(), "a bare event names no source");
        let json = serde_json::to_value(&event).unwrap();
        assert!(json.get("source").is_none(), "source must be absent from JSON when None");
    }

    #[test]
    fn source_round_trips_when_present_and_does_not_change_the_id() {
        let base = Event::new(
            EventType::GreetingComposed,
            "test".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        );
        let event = base.clone().with_source(Some(WorkSource::campaign("tidy-cli", 3)));
        assert_eq!(base.id, event.id, "source must not change Event::id");
        let json = serde_json::to_string(&event).unwrap();
        let restored: Event = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.source, Some(WorkSource::campaign("tidy-cli", 3)));
    }

    #[test]
    fn source_deserializes_as_none_when_absent() {
        // Events written before the source existed must still parse.
        let json = r#"{
            "id": "evt_test",
            "event_type": "greeting_requested",
            "project": "test",
            "occurred_at": "2026-01-01T00:00:00Z",
            "recorded_at": "2026-01-01T00:00:00Z",
            "throttle": "full",
            "payload": {}
        }"#;
        let event: Event = serde_json::from_str(json).unwrap();
        assert!(event.source.is_none());
    }

    #[test]
    fn mint_gather_id_is_prefixed_lowercase_hex() {
        let id = super::mint_gather_id();
        let hex = id.strip_prefix("gth_").expect("gather_id must carry the gth_ prefix");
        assert_eq!(hex.len(), 32, "gather_id body must be 32 hex chars");
        assert!(
            hex.chars().all(|c| c.is_ascii_digit() || c.is_ascii_lowercase()),
            "gather_id body must be lowercase hex: {id}",
        );
        assert_ne!(id, super::mint_gather_id(), "two mints must differ");
    }

    #[test]
    fn event_id_does_not_depend_on_gather_id() {
        let base = Event::new(
            EventType::VulnerabilityDetected,
            "p".to_string(),
            Throttle::Full,
            serde_json::json!({"x": 1}),
        );
        let with_gather = base.clone().with_gather_id(Some("gth_group".to_string()));
        assert_eq!(base.id, with_gather.id, "gather_id must not change Event::id");
    }

    #[test]
    fn is_span_opener_identifies_workflow_requests() {
        assert!(EventType::MaintenanceCycleStarted.is_span_opener());
        assert!(EventType::ProjectRunStarted.is_span_opener());
        assert!(EventType::ProjectIterationRequested.is_span_opener());
        assert!(EventType::ProjectMaintenanceRequested.is_span_opener());
        assert!(EventType::ExecutionRequested.is_span_opener());
        assert!(EventType::ValidationRequested.is_span_opener());
        assert!(EventType::DriftAssessmentRequested.is_span_opener());
        assert!(EventType::ReleaseRequested.is_span_opener());
        assert!(EventType::PipelineCheckRequested.is_span_opener());
        assert!(EventType::GreetingRequested.is_span_opener());
        assert!(EventType::RemediationStarted.is_span_opener());
        assert!(EventType::StrategicCycleStarted.is_span_opener());
        assert!(EventType::InnerIterationStarted.is_span_opener());
        assert!(EventType::MaintenanceSummaryRequested.is_span_opener());
        assert!(EventType::CommitDigestStarted.is_span_opener());
        assert!(EventType::OpsDigestStarted.is_span_opener());

        // Negative cases — completion events are NOT openers.
        assert!(!EventType::ProjectIterationCompleted.is_span_opener());
        assert!(!EventType::VulnerabilityDetected.is_span_opener());
        assert!(!EventType::GreetingDelivered.is_span_opener());
        assert!(!EventType::CommitsObserved.is_span_opener());
        assert!(!EventType::CommitSummaryCompleted.is_span_opener());
        assert!(!EventType::CommitDigestCompleted.is_span_opener());
        assert!(!EventType::OpsObserved.is_span_opener());
        assert!(!EventType::OpsSummaryCompleted.is_span_opener());
        assert!(!EventType::OpsDigestCompleted.is_span_opener());

        // Campaign terminals are lifecycle ends, not openers — including a
        // manual cancellation, which is minted as its own workflow root but
        // still opens no span of its own.
        assert!(!EventType::CampaignCompleted.is_span_opener());
        assert!(!EventType::CampaignCancelled.is_span_opener());
        assert!(!EventType::WorkItemSubmitted.is_span_opener());
        assert!(!EventType::WorkItemStarted.is_span_opener());
        assert!(!EventType::WorkItemSettled.is_span_opener());
        assert!(!EventType::WorkItemCancelled.is_span_opener());
        assert!(!EventType::WorkItemHeld.is_span_opener());
        assert!(!EventType::WorkItemReleased.is_span_opener());
        assert!(!EventType::WorkItemDisposed.is_span_opener());
        assert!(!EventType::PacingPaused.is_span_opener());
        assert!(!EventType::PacingResumed.is_span_opener());
        assert!(!EventType::TrunkCiChecked.is_span_opener());
        assert!(EventType::WorkReconcileStarted.is_span_opener());
        assert!(!EventType::WorkReconcileCompleted.is_span_opener());

        // Supply-chain workflow openers and non-openers
        assert!(EventType::SupplyChainScanStarted.is_span_opener());
        assert!(!EventType::SupplyChainScanned.is_span_opener());
        assert!(!EventType::SupplyChainRemediated.is_span_opener());
        assert!(!EventType::SupplyChainScanCompleted.is_span_opener());
    }

    #[test]
    fn is_span_opener_is_exhaustive_no_wildcard() {
        // The real guard for exhaustiveness is the compiler: `is_span_opener`
        // is an explicit `match` with no `_` wildcard, so adding a new
        // `EventType` variant without classifying it here is a compile error.
        //
        // This test anchors that intent for future readers who might be
        // tempted to "simplify" the implementation back to `matches!`, and
        // also documents that `Custom` is unconditionally a non-opener
        // (third-party workflows register at runtime via
        // `Engine::with_span_openers` instead).
        assert!(!EventType::Custom("x_requested".to_string()).is_span_opener());
        assert!(!EventType::Custom("maintenance_cycle_started".to_string()).is_span_opener());
    }

    #[test]
    fn builtin_event_type_wire_format_is_snake_case_string() {
        // Wire format must stay byte-for-byte identical to the previous closed
        // enum: a bare snake_case JSON string, not an externally-tagged object.
        let json =
            serde_json::to_string(&EventType::VulnerabilityDetected).expect("EventType serializes");
        assert_eq!(json, "\"vulnerability_detected\"");

        let back: EventType =
            serde_json::from_str("\"vulnerability_detected\"").expect("EventType deserializes");
        assert_eq!(back, EventType::VulnerabilityDetected);
    }

    #[test]
    fn custom_event_type_round_trips_as_bare_string() {
        let custom = EventType::Custom("widget_polished".to_string());
        assert_eq!(custom.as_str(), "widget_polished");

        let json = serde_json::to_string(&custom).expect("custom serializes");
        assert_eq!(json, "\"widget_polished\"", "Custom must serialize as its bare name");

        let back: EventType = serde_json::from_str(&json).expect("custom deserializes");
        assert_eq!(back, custom);
    }

    #[test]
    fn unknown_wire_string_deserializes_to_custom() {
        // Any string the core platform doesn't recognize becomes a Custom event,
        // so contributor-defined events survive a serialize/deserialize hop.
        let back: EventType =
            serde_json::from_str("\"some_third_party_event\"").expect("unknown deserializes");
        assert_eq!(back, EventType::Custom("some_third_party_event".to_string()));
    }

    #[test]
    fn custom_event_type_is_not_a_span_opener() {
        assert!(!EventType::Custom("anything_requested".to_string()).is_span_opener());
    }

    #[test]
    fn different_payloads_produce_different_ids() {
        let event_type = EventType::VulnerabilityDetected;
        let project = "hone-cli".to_string();
        let now = UtcDateTime::now();

        let id1 = Event::compute_id(
            &event_type,
            &project,
            &now,
            &serde_json::json!({"severity": "high"}),
        );
        let id2 =
            Event::compute_id(&event_type, &project, &now, &serde_json::json!({"severity": "low"}));

        assert_ne!(id1, id2);
    }
}
