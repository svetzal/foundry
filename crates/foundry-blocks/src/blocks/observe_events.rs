//! `ObserveEvents` — first block of the ops-digest formation.
//!
//! Sinks on `OpsDigestStarted`. Reads MBOS JSONL event files from the ops
//! events intake directory, filters to events newer than the current watermark,
//! and applies a pressure gate: the chain only proceeds if enough new events
//! have arrived or an anomaly is present. On gate failure emits
//! `OpsDigestCompleted{skipped: true}` immediately. On gate success emits
//! `OpsObserved` with lean per-event summaries for the downstream summariser.

use std::path::{Path, PathBuf};

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::{
    OpsDigestCompletedPayload, OpsDigestStartedPayload, OpsEventDigest, OpsObservedPayload,
};
use foundry_sdk::task_block::{BlockKind, TaskBlock, TaskBlockResult};
use foundry_sdk::time::UtcDateTime;
use serde::Deserialize;

use super::{TriggerContext, emit_result};

/// Minimum new-event count required to proceed to summarisation. Below this
/// threshold, only an anomaly can force the chain to run.
const OPS_DIGEST_EVENT_THRESHOLD: u64 = 25;

/// When no watermark exists (first ever run), look back this many hours so
/// the first digest isn't empty on a freshly-installed daemon.
const FIRST_RUN_LOOKBACK_HOURS: i64 = 24;

/// Reads and pressure-gates new MBOS operational events, emitting
/// `OpsObserved` when the chain should proceed or `OpsDigestCompleted{skipped}`
/// when there is not yet enough signal.
pub struct ObserveEvents {
    intake_dir: PathBuf,
    watermark_path: PathBuf,
    /// Filesystems whose free space is checked; a low one is an anomaly.
    disk_paths: Vec<PathBuf>,
    disk: foundry_sdk::disk::DiskThreshold,
    initiative_paths: Option<(PathBuf, PathBuf)>,
}

impl ObserveEvents {
    pub fn new<P: Into<PathBuf>, W: Into<PathBuf>>(intake_dir: P, watermark_path: W) -> Self {
        Self {
            intake_dir: intake_dir.into(),
            watermark_path: watermark_path.into(),
            disk_paths: vec![foundry_sdk::paths::foundry_home()],
            disk: foundry_sdk::disk::DiskThreshold::from_env(),
            initiative_paths: None,
        }
    }

    /// Include current owner attention facts from these stores in every digest tick.
    #[must_use]
    pub fn with_initiative_attention(mut self, campaigns: PathBuf, work_items: PathBuf) -> Self {
        self.initiative_paths = Some((campaigns, work_items));
        self
    }

    /// Check these filesystems against this threshold instead.
    #[must_use]
    pub fn with_disk(
        mut self,
        paths: Vec<PathBuf>,
        threshold: foundry_sdk::disk::DiskThreshold,
    ) -> Self {
        self.disk_paths = paths;
        self.disk = threshold;
        self
    }
}

/// The ops event for a nightly run in which most projects failed with one
/// cause: P0, so it forces the digest and leads its anomalies.
fn fleet_failure_event(
    trigger: &Event,
    fleet: &foundry_sdk::payload::FleetFailure,
    summary_path: &str,
) -> OpsEventDigest {
    OpsEventDigest {
        id: trigger.id.clone(),
        event_type: "maintenance_fleet_failure".into(),
        occurred_at: trigger.occurred_at.to_rfc3339(),
        domain: "infrastructure".into(),
        urgency: Some("P0".into()),
        summary: Some(format!(
            "Nightly maintenance: {}. One fault on the host; fix it before the next run. \
             Summary: {summary_path}",
            fleet.headline()
        )),
        client: None,
    }
}

/// A synthetic ops event for filesystems low on space, so the digest runs and
/// says so even when no MBOS event mentions it.
fn low_disk_event(
    paths: &[PathBuf],
    threshold: foundry_sdk::disk::DiskThreshold,
) -> Option<OpsEventDigest> {
    let low = foundry_sdk::disk::low_filesystems(paths, threshold);
    if low.is_empty() {
        return None;
    }
    let now = foundry_sdk::time::UtcDateTime::now();
    let places: Vec<String> = low.iter().map(foundry_sdk::disk::DiskSpace::describe).collect();
    Some(OpsEventDigest {
        id: format!("host-disk-low-{}", now.format("%Y%m%dT%H")),
        event_type: "host_disk_low".to_string(),
        occurred_at: now.to_rfc3339(),
        domain: "infrastructure".to_string(),
        urgency: Some("P0".to_string()),
        summary: Some(format!(
            "Low disk: {}. Foundry tasks and maintenance refuse to start until space is freed.",
            places.join("; ")
        )),
        client: None,
    })
}

impl TaskBlock for ObserveEvents {
    task_block_meta! {
        name: "Observe Events",
        kind: Observer,
        sinks_on: [OpsDigestStarted, WorkReconcileCompleted, MaintenanceSummaryWritten],
    }

    fn accepts(&self, trigger: &Event) -> bool {
        match trigger.event_type {
            EventType::OpsDigestStarted => true,
            EventType::MaintenanceSummaryWritten => trigger
                .parse_payload::<foundry_sdk::payload::MaintenanceSummaryWrittenPayload>()
                .is_ok_and(|summary| summary.fleet_failure.is_some()),
            _ => trigger
                .parse_payload::<foundry_sdk::payload::WorkReconcileCompletedPayload>()
                .is_ok_and(|report| report.has_anomaly()),
        }
    }

    fn execute(&self, trigger: &Event) -> foundry_sdk::task_block::BlockFuture<'_> {
        if trigger.event_type == EventType::MaintenanceSummaryWritten {
            let summary =
                parse_payload!(trigger, foundry_sdk::payload::MaintenanceSummaryWrittenPayload);
            let Some(fleet) = summary.fleet_failure else {
                // Defensive: accepts() admits only summaries with a fleet failure.
                return Box::pin(async {
                    Ok(TaskBlockResult::success("No fleet failure", vec![]))
                });
            };
            let result = trigger.with_payload(
                EventType::OpsDigestStarted,
                &OpsDigestStartedPayload {
                    event_count: 1,
                    forced_event: Some(fleet_failure_event(trigger, &fleet, &summary.summary_path)),
                },
            );
            return Box::pin(async move {
                Ok(TaskBlockResult::success("Fleet-wide maintenance failure", vec![result?]))
            });
        }
        if trigger.event_type == EventType::WorkReconcileCompleted {
            let report =
                parse_payload!(trigger, foundry_sdk::payload::WorkReconcileCompletedPayload);
            let result = trigger.with_payload(
                EventType::OpsDigestStarted,
                &OpsDigestStartedPayload {
                    event_count: 1,
                    forced_event: Some(OpsEventDigest {
                        id: trigger.id.clone(),
                        event_type: "work_reconcile_anomaly".into(),
                        occurred_at: trigger.occurred_at.to_rfc3339(),
                        domain: "infrastructure".into(),
                        urgency: Some("P1".into()),
                        summary: Some(report.markdown),
                        client: None,
                    }),
                },
            );
            return Box::pin(async move {
                Ok(TaskBlockResult::success("Reconciliation anomaly", vec![result?]))
            });
        }
        let TriggerContext {
            project, throttle, ..
        } = TriggerContext::from_trigger(trigger);
        let intake_dir = self.intake_dir.clone();
        let watermark_path = self.watermark_path.clone();
        let disk_paths = self.disk_paths.clone();
        let disk = self.disk;
        let initiative_paths = self.initiative_paths.clone();
        // Propagate: a malformed OpsDigestStarted payload must fail loudly
        // rather than silently proceeding as if `forced_event` were unset —
        // that would re-evaluate the pressure gate as unforced and could
        // incorrectly skip the digest.
        let parsed_payload = trigger.parse_payload::<OpsDigestStartedPayload>();

        Box::pin(async move {
            let forced_event = match parsed_payload {
                Ok(payload) => payload.forced_event,
                Err(err) => {
                    return Ok(TaskBlockResult::failure(format!(
                        "ObserveEvents: failed to parse OpsDigestStarted payload: {err}"
                    )));
                }
            };
            let disk_event = low_disk_event(&disk_paths, disk);
            let attention = if let Some((campaigns, work_items)) = initiative_paths {
                tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                    let guard = foundry_sdk::campaign::CampaignStore::lock_exclusive(&campaigns)?;
                    let _gate = foundry_sdk::work_item::ledger_write_gate()
                        .lock()
                        .map_err(|_| anyhow::anyhow!("ledger gate poisoned"))?;
                    let ledger = foundry_sdk::work_item::WorkItemStore::load(&work_items)?;
                    Ok(guard.store.initiative_attention_events(
                        &ledger,
                        foundry_sdk::time::UtcDateTime::now(),
                    )?)
                })
                .await??
            } else {
                vec![]
            };
            observe(
                &project,
                throttle,
                &intake_dir,
                &watermark_path,
                forced_event,
                disk_event,
                attention,
            )
        })
    }
}

fn observe(
    project: &str,
    throttle: foundry_sdk::throttle::Throttle,
    intake_dir: &Path,
    watermark_path: &Path,
    forced_event: Option<OpsEventDigest>,
    disk_event: Option<OpsEventDigest>,
    attention: Vec<OpsEventDigest>,
) -> anyhow::Result<TaskBlockResult> {
    let cutoff = read_cutoff(watermark_path);
    let events = read_events_since(intake_dir, cutoff);

    let new_event_count = events.len() as u64
        + u64::from(forced_event.is_some())
        + u64::from(disk_event.is_some())
        + u64::try_from(attention.len()).unwrap_or(u64::MAX);
    let anomaly_present = forced_event.is_some()
        || disk_event.is_some()
        || !attention.is_empty()
        || events.iter().any(is_anomaly);

    if !should_proceed(new_event_count, anomaly_present) {
        tracing::info!(
            new_event_count,
            anomaly_present,
            threshold = OPS_DIGEST_EVENT_THRESHOLD,
            "ops-digest pressure gate not satisfied — skipping",
        );
        let payload = OpsDigestCompletedPayload {
            success: true,
            skipped: true,
            digest_path: None,
            event_count: new_event_count,
        };
        return emit_result(
            format!(
                "ops-digest skipped: {new_event_count} new event(s), no anomaly (threshold {OPS_DIGEST_EVENT_THRESHOLD})"
            ),
            EventType::OpsDigestCompleted,
            project,
            throttle,
            &payload,
        );
    }

    let new_watermark = events.iter().map(|e| e.occurred_at.clone()).max();

    let anomaly_ids = events
        .iter()
        .filter(|e| is_anomaly(e))
        .map(|e| e.id.clone())
        .chain(
            forced_event
                .iter()
                .chain(disk_event.iter())
                .chain(attention.iter())
                .map(|e| e.id.clone()),
        )
        .collect();
    let mut digests: Vec<OpsEventDigest> = events
        .into_iter()
        .map(|e| {
            let client = e.client.as_ref().and_then(|c| c.name.clone());
            let domain = domain_of(&e.event_type, client.is_some()).to_string();
            OpsEventDigest {
                id: e.id,
                event_type: e.event_type,
                occurred_at: e.occurred_at,
                domain,
                urgency: e.urgency,
                summary: e.summary,
                client,
            }
        })
        .collect();
    digests.extend(forced_event);
    digests.extend(disk_event);
    digests.extend(attention);

    tracing::info!(
        new_event_count,
        anomaly_present,
        "ops-digest pressure gate satisfied — proceeding",
    );

    let payload = OpsObservedPayload {
        proceed: true,
        new_event_count,
        anomaly_present,
        new_watermark,
        anomaly_ids,
        events: digests,
    };

    emit_result(
        format!("Observed {new_event_count} new ops event(s) (anomaly: {anomaly_present})"),
        EventType::OpsObserved,
        project,
        throttle,
        &payload,
    )
}

/// Read the watermark from disk. Returns `None` on missing/unreadable file.
fn read_watermark(path: &Path) -> Option<UtcDateTime> {
    let content = match foundry_sdk::files::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            // Best-effort: a missing watermark is normal (first run), but an
            // *unreadable* one silently widens the digest lookback window, so
            // it is worth surfacing even though the disposition is the same.
            tracing::debug!(path = %path.display(), error = %e, "failed to read ops-digest watermark file");
            return None;
        }
    };
    let ts = content.trim();
    match UtcDateTime::parse_from_rfc3339(ts) {
        Ok(parsed) => Some(parsed),
        Err(err) => {
            // Best-effort: a malformed watermark value is treated the same as
            // a missing watermark (fall back to the first-run lookback), but
            // is worth surfacing since it likely indicates on-disk corruption.
            tracing::warn!(path = %path.display(), value = %ts, error = %err, "failed to parse ops-digest watermark value");
            None
        }
    }
}

/// Determine the earliest `occurredAt` to include in this run.
///
/// If no watermark exists, falls back to 24 hours ago so the first run
/// is not empty on a freshly-installed daemon.
fn read_cutoff(watermark_path: &Path) -> UtcDateTime {
    if let Some(wm) = read_watermark(watermark_path) {
        return wm;
    }
    UtcDateTime::now() - foundry_sdk::time::SignedDuration::from_hours(FIRST_RUN_LOOKBACK_HOURS)
}

/// Decide whether the chain should proceed to summarisation.
fn should_proceed(count: u64, anomaly_present: bool) -> bool {
    anomaly_present || count >= OPS_DIGEST_EVENT_THRESHOLD
}

// ---------------------------------------------------------------------------
// MBOS event deserialization
// ---------------------------------------------------------------------------

/// Minimal MBOS event shape — only the fields `ObserveEvents` needs.
#[derive(Debug, Deserialize)]
struct MbosEvent {
    id: String,
    #[serde(rename = "type")]
    event_type: String,
    #[serde(rename = "occurredAt")]
    occurred_at: String,
    urgency: Option<String>,
    summary: Option<String>,
    client: Option<ClientRef>,
    // Fields used only for anomaly classification
    maintenance: Option<serde_json::Value>,
    vulnerability: Option<serde_json::Value>,
    intervention: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct ClientRef {
    name: Option<String>,
}

/// Classify a single MBOS event as an anomaly.
///
/// Anomaly conditions:
/// - Urgency `P0` on any event
/// - `ci_pipeline_failure` (always)
/// - `maintenance_intervention_recorded` where `intervention.outcome == "unresolved"`
/// - `dependency_vulnerability_detected` where `vulnerability.severity` is `"high"` or `"critical"`
/// - `maintenance_run_completed` where `maintenance.repos_failed > 0`
fn is_anomaly(event: &MbosEvent) -> bool {
    if event.urgency.as_deref() == Some("P0") {
        return true;
    }
    match event.event_type.as_str() {
        "ci_pipeline_failure" => true,
        "maintenance_intervention_recorded" => event
            .intervention
            .as_ref()
            .and_then(|i| i.get("outcome"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|o| o == "unresolved"),
        "dependency_vulnerability_detected" => event
            .vulnerability
            .as_ref()
            .and_then(|v| v.get("severity"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| matches!(s, "high" | "critical")),
        "maintenance_run_completed" => event
            .maintenance
            .as_ref()
            .and_then(|m| m.get("reposFailed"))
            .and_then(serde_json::Value::as_u64)
            .is_some_and(|n| n > 0),
        _ => false,
    }
}

/// Classify an event type into a domain bucket for the digest.
fn domain_of(event_type: &str, has_client: bool) -> &'static str {
    if has_client {
        return "clients";
    }
    match event_type {
        t if t.starts_with("email_inbound") || t.starts_with("whatsapp_inbound") => "clients",
        t if t.starts_with("ai_") || t.starts_with("hone_") => "ai",
        t if t.starts_with("ci_")
            || t.starts_with("deployment_")
            || t.starts_with("maintenance_")
            || t.starts_with("dependency_") =>
        {
            "infrastructure"
        }
        t if t.starts_with("issue_") || t.starts_with("code_review_") => "engineering",
        t if t.starts_with("monthly_") || t.starts_with("billable_") => "billing",
        t if t.starts_with("meeting_") || t.starts_with("weekly_") => "operations",
        _ => "other",
    }
}

/// Read all MBOS JSONL files in the intake directory, parse each line into a
/// `MbosEvent`, and return only events with `occurredAt` strictly after
/// `cutoff`. Malformed lines and unparseable timestamps are skipped and
/// logged at `debug!` (expected, high-cardinality on malformed upstream
/// data) — never silently discarded.
fn read_events_since(intake_dir: &Path, cutoff: UtcDateTime) -> Vec<MbosEvent> {
    let mut events = Vec::new();

    let entries = match foundry_sdk::files::read_dir(intake_dir) {
        Ok(e) => e,
        Err(err) => {
            tracing::warn!(
                dir = %intake_dir.display(),
                error = %err,
                "ops-digest: cannot read intake directory"
            );
            return events;
        }
    };

    let mut paths: Vec<PathBuf> = entries
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect();
    paths.sort();

    for path in &paths {
        read_jsonl_file(path, cutoff, &mut events);
    }

    events
}

fn read_jsonl_file(path: &Path, cutoff: UtcDateTime, out: &mut Vec<MbosEvent>) {
    let content = match foundry_sdk::files::read_to_string(path) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "ops-digest: cannot read JSONL file");
            return;
        }
    };

    for (line_no, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<MbosEvent>(trimmed) {
            Ok(event) => {
                // Only include events strictly after the cutoff.
                match UtcDateTime::parse_from_rfc3339(&event.occurred_at) {
                    Ok(ts) if ts > cutoff => out.push(event),
                    Ok(_) => {}
                    Err(err) => {
                        // High-cardinality, expected on malformed upstream
                        // data — logged at debug!, same level as the
                        // malformed-JSON-line case below, not silent.
                        tracing::debug!(
                            path = %path.display(),
                            line = line_no + 1,
                            error = %err,
                            "ops-digest: skipping event with unparseable timestamp"
                        );
                    }
                }
            }
            Err(err) => {
                tracing::debug!(
                    path = %path.display(),
                    line = line_no + 1,
                    error = %err,
                    "ops-digest: skipping malformed JSONL line"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use foundry_sdk::event::EventType;
    use foundry_sdk::payload::{OpsDigestCompletedPayload, OpsObservedPayload};
    use foundry_sdk::throttle::Throttle;

    use super::*;

    // -------------------------------------------------------------------------
    // Pure-function tests
    // -------------------------------------------------------------------------

    #[test]
    fn below_threshold_no_anomaly_should_not_proceed() {
        assert!(!should_proceed(0, false));
        assert!(!should_proceed(24, false));
    }

    #[test]
    fn at_threshold_should_proceed() {
        assert!(should_proceed(25, false));
    }

    #[test]
    fn above_threshold_should_proceed() {
        assert!(should_proceed(100, false));
    }

    #[test]
    fn anomaly_overrides_threshold() {
        assert!(should_proceed(0, true));
        assert!(should_proceed(1, true));
    }

    fn make_event(event_type: &str) -> MbosEvent {
        MbosEvent {
            id: "evt_test".to_string(),
            event_type: event_type.to_string(),
            occurred_at: "2026-05-29T12:00:00Z".to_string(),
            urgency: None,
            summary: None,
            client: None,
            maintenance: None,
            vulnerability: None,
            intervention: None,
        }
    }

    #[test]
    fn is_anomaly_p0() {
        let mut e = make_event("some_event");
        e.urgency = Some("P0".to_string());
        assert!(is_anomaly(&e));
    }

    #[test]
    fn is_anomaly_p1_is_not_an_anomaly() {
        let mut e = make_event("some_event");
        e.urgency = Some("P1".to_string());
        assert!(!is_anomaly(&e));
    }

    #[test]
    fn is_anomaly_ci_pipeline_failure() {
        let e = make_event("ci_pipeline_failure");
        assert!(is_anomaly(&e));
    }

    #[test]
    fn is_anomaly_unresolved_intervention() {
        let mut e = make_event("maintenance_intervention_recorded");
        e.intervention = Some(serde_json::json!({ "outcome": "unresolved" }));
        assert!(is_anomaly(&e));
    }

    #[test]
    fn is_anomaly_resolved_intervention() {
        let mut e = make_event("maintenance_intervention_recorded");
        e.intervention = Some(serde_json::json!({ "outcome": "resolved" }));
        assert!(!is_anomaly(&e));
    }

    #[test]
    fn is_anomaly_high_vulnerability() {
        let mut e = make_event("dependency_vulnerability_detected");
        e.vulnerability = Some(serde_json::json!({ "severity": "high" }));
        assert!(is_anomaly(&e));
    }

    #[test]
    fn is_anomaly_critical_vulnerability() {
        let mut e = make_event("dependency_vulnerability_detected");
        e.vulnerability = Some(serde_json::json!({ "severity": "critical" }));
        assert!(is_anomaly(&e));
    }

    #[test]
    fn is_anomaly_low_vulnerability() {
        let mut e = make_event("dependency_vulnerability_detected");
        e.vulnerability = Some(serde_json::json!({ "severity": "low" }));
        assert!(!is_anomaly(&e));
    }

    #[test]
    fn is_anomaly_maintenance_with_failures() {
        let mut e = make_event("maintenance_run_completed");
        e.maintenance = Some(serde_json::json!({ "reposFailed": 2 }));
        assert!(is_anomaly(&e));
    }

    #[test]
    fn is_anomaly_maintenance_no_failures() {
        let mut e = make_event("maintenance_run_completed");
        e.maintenance = Some(serde_json::json!({ "reposFailed": 0 }));
        assert!(!is_anomaly(&e));
    }

    // -------------------------------------------------------------------------
    // cutoff / filtering helpers
    // -------------------------------------------------------------------------

    fn ts(s: &str) -> UtcDateTime {
        UtcDateTime::parse_from_rfc3339(s).expect("valid RFC3339 timestamp in test")
    }

    #[test]
    fn cutoff_filtering() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let path = dir.path().join("2026-05.jsonl");
        let mut f = Vec::new();
        // One before cutoff, two after.
        writeln!(f, r#"{{"id":"e1","type":"ai_session_end","occurredAt":"2026-05-01T00:00:00Z","recordedAt":"2026-05-01T00:00:00Z","category":"System-detected","urgency":"P2","status":"done","summary":"before","source":{{}}}}"#).unwrap();
        writeln!(f, r#"{{"id":"e2","type":"ai_session_end","occurredAt":"2026-05-29T10:00:00Z","recordedAt":"2026-05-29T10:00:00Z","category":"System-detected","urgency":"P2","status":"done","summary":"after1","source":{{}}}}"#).unwrap();
        writeln!(f, r#"{{"id":"e3","type":"ci_pipeline_failure","occurredAt":"2026-05-29T11:00:00Z","recordedAt":"2026-05-29T11:00:00Z","category":"System-detected","urgency":"P1","status":"new","summary":"after2","source":{{}}}}"#).unwrap();
        foundry_sdk::files::write(&path, f).unwrap();

        let cutoff = ts("2026-05-29T00:00:00Z");
        let events = read_events_since(dir.path(), cutoff);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].id, "e2");
        assert_eq!(events[1].id, "e3");
    }

    #[test]
    fn first_run_lookback() {
        // No watermark file → cutoff should be approximately 24h ago.
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let wm_path = dir.path().join("ops-digest.watermark");
        // File does not exist.
        let cutoff = read_cutoff(&wm_path);
        let now = foundry_sdk::time::UtcDateTime::now();
        let diff_hours = (now - cutoff).as_hours();
        // Should be close to 24h ago (allow +/- 1h for test timing).
        assert!((23..=25).contains(&diff_hours), "expected ~24h lookback, got {diff_hours}h");
    }

    #[test]
    fn malformed_line_skipped() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let path = dir.path().join("2026-05.jsonl");
        let mut f = Vec::new();
        writeln!(f, "this is not json at all").unwrap();
        writeln!(f, r#"{{"id":"e1","type":"ai_session_end","occurredAt":"2026-05-29T10:00:00Z","recordedAt":"2026-05-29T10:00:00Z","category":"System-detected","urgency":"P2","status":"done","summary":"ok","source":{{}}}}"#).unwrap();
        foundry_sdk::files::write(&path, f).unwrap();

        let cutoff = ts("2026-05-01T00:00:00Z");
        let events = read_events_since(dir.path(), cutoff);
        assert_eq!(events.len(), 1, "malformed line must not abort parsing");
        assert_eq!(events[0].id, "e1");
    }

    // -------------------------------------------------------------------------
    // Block execute() integration tests
    // -------------------------------------------------------------------------

    fn trigger() -> Event {
        Event::new(
            EventType::OpsDigestStarted,
            "system".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        )
    }

    fn write_jsonl(dir: &foundry_sdk::test_support::MemoryDir, name: &str, lines: &[&str]) {
        let path = dir.path().join(name);
        let mut f = Vec::new();
        for line in lines {
            writeln!(f, "{line}").unwrap();
        }
        foundry_sdk::files::write(path, f).unwrap();
    }

    fn fresh_event_line(id: &str, event_type: &str, ts: &str) -> String {
        format!(
            r#"{{"id":"{id}","type":"{event_type}","occurredAt":"{ts}","recordedAt":"{ts}","category":"System-detected","urgency":"P2","status":"done","summary":"summary for {id}","source":{{}}}}"#
        )
    }

    #[tokio::test]
    async fn unanswered_question_forces_each_digest_tick_even_after_watermark() {
        let home = foundry_sdk::test_support::MemoryDir::new();
        let campaigns = home.path().join("campaigns.json");
        let work_items = home.path().join("work-items.json");
        let watermark = home.path().join("watermark");
        foundry_sdk::files::write(&watermark, foundry_sdk::time::UtcDateTime::now().to_rfc3339())
            .unwrap();
        let mut store = foundry_sdk::campaign::CampaignStore::default();
        store.add(serde_json::from_value(serde_json::json!({"name":"member","project":"sample","mission":"Ship it","authorized_by":"Owner","done_evidence":[{"kind":"review","statement":"It works"}]})).unwrap()).unwrap();
        store.add_initiative(serde_json::from_value(serde_json::json!({"name":"attention","outcome":"Owner succeeds","projects":["sample"],"authorized_by":"Owner","members":[{"kind":"campaign","name":"member"}],"done_evidence":[{"kind":"review","statement":"Outcome works"}]})).unwrap(), &["sample".into()]).unwrap();
        store.record_question("attention", "Which version?", &[]).unwrap();
        store.find_initiative_mut("attention").unwrap().open_questions[0].opened_at =
            foundry_sdk::time::UtcDateTime::now() - foundry_sdk::time::days(2);
        store.save(&campaigns).unwrap();
        let block = ObserveEvents::new(home.path().join("intake"), &watermark)
            .with_disk(vec![], foundry_sdk::disk::DiskThreshold::from_env())
            .with_initiative_attention(campaigns.clone(), work_items);
        for _ in 0..2 {
            let result = block.execute(&trigger()).await.unwrap();
            let observed: OpsObservedPayload = result.events[0].parse_payload().unwrap();
            assert!(observed.proceed && observed.anomaly_present);
            assert_eq!(observed.events[0].event_type, "initiative_question_overdue");
            assert!(
                observed.new_watermark.is_none(),
                "current-state attention must not advance intake watermark"
            );
        }
        let mut guard = foundry_sdk::campaign::CampaignStore::lock_exclusive(&campaigns).unwrap();
        let question_id =
            guard.store.initiative_view("attention").unwrap().open_questions[0].id.clone();
        guard
            .store
            .decide_initiative_answering(
                "attention",
                "Use v1",
                &[],
                &[question_id],
                foundry_sdk::time::UtcDateTime::now(),
            )
            .unwrap();
        guard.save().unwrap();
        drop(guard);
        let result = block.execute(&trigger()).await.unwrap();
        let completed: OpsDigestCompletedPayload = result.events[0].parse_payload().unwrap();
        assert!(completed.skipped);
    }

    #[test]
    fn skip_branch_emits_completed_when_gate_not_satisfied() {
        let intake = foundry_sdk::test_support::MemoryDir::new();
        let wm_dir = foundry_sdk::test_support::MemoryDir::new();
        let wm_path = wm_dir.path().join("ops-digest.watermark");

        // Write a watermark so we don't use the 24h fallback.
        foundry_sdk::files::write(&wm_path, "2026-05-01T00:00:00Z").unwrap();

        // Only 2 events — below threshold, no anomalies.
        write_jsonl(
            &intake,
            "2026-05.jsonl",
            &[
                &fresh_event_line("e1", "ai_session_end", "2026-05-29T10:00:00Z"),
                &fresh_event_line("e2", "ai_session_end", "2026-05-29T11:00:00Z"),
            ],
        );

        let block = ObserveEvents::new(intake.path(), &wm_path);
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(block.execute(&trigger()))
            .unwrap();

        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::OpsDigestCompleted);
        let payload: OpsDigestCompletedPayload = result.events[0].parse_payload().unwrap();
        assert!(payload.success);
        assert!(payload.skipped);
        assert_eq!(payload.event_count, 2);
    }

    #[test]
    fn proceed_branch_emits_ops_observed_when_threshold_met() {
        let intake = foundry_sdk::test_support::MemoryDir::new();
        let wm_dir = foundry_sdk::test_support::MemoryDir::new();
        let wm_path = wm_dir.path().join("ops-digest.watermark");
        foundry_sdk::files::write(&wm_path, "2026-05-01T00:00:00Z").unwrap();

        // 25 events — at threshold.
        let lines: Vec<String> = (0..25)
            .map(|i| {
                fresh_event_line(
                    &format!("e{i}"),
                    "ai_session_end",
                    &format!("2026-05-29T{:02}:00:00Z", i % 24),
                )
            })
            .collect();
        let lines_ref: Vec<&str> = lines.iter().map(String::as_str).collect();
        write_jsonl(&intake, "2026-05.jsonl", &lines_ref);

        let block = ObserveEvents::new(intake.path(), &wm_path);
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(block.execute(&trigger()))
            .unwrap();

        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::OpsObserved);
        let payload: OpsObservedPayload = result.events[0].parse_payload().unwrap();
        assert!(payload.proceed);
        assert_eq!(payload.new_event_count, 25);
        assert!(!payload.anomaly_present);
        assert_eq!(payload.events.len(), 25);
    }

    #[test]
    fn a_low_disk_forces_the_digest_with_a_p0_anomaly() {
        let intake = foundry_sdk::test_support::MemoryDir::new();
        let wm_dir = foundry_sdk::test_support::MemoryDir::new();
        let wm_path = wm_dir.path().join("ops-digest.watermark");
        foundry_sdk::files::write(&wm_path, "2026-05-01T00:00:00Z").unwrap();
        let impossible = foundry_sdk::disk::DiskThreshold {
            min_free_bytes: u64::MAX,
            min_free_percent: 101,
        };
        let block = ObserveEvents::new(intake.path(), &wm_path)
            .with_disk(vec![wm_dir.path().to_path_buf()], impossible);

        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(block.execute(&trigger()))
            .unwrap();

        let payload: OpsObservedPayload = result.events[0].parse_payload().unwrap();
        assert!(payload.proceed && payload.anomaly_present);
        let disk = payload.events.iter().find(|e| e.event_type == "host_disk_low").unwrap();
        assert_eq!(disk.urgency.as_deref(), Some("P0"));
        assert!(disk.summary.as_deref().unwrap().starts_with("Low disk: "));
    }

    #[test]
    fn enough_disk_adds_no_event() {
        let off = foundry_sdk::disk::DiskThreshold {
            min_free_bytes: 0,
            min_free_percent: 0,
        };
        let dir = foundry_sdk::test_support::MemoryDir::new();
        assert!(super::low_disk_event(&[dir.path().to_path_buf()], off).is_none());
    }

    #[test]
    fn anomaly_overrides_threshold_in_block() {
        let intake = foundry_sdk::test_support::MemoryDir::new();
        let wm_dir = foundry_sdk::test_support::MemoryDir::new();
        let wm_path = wm_dir.path().join("ops-digest.watermark");
        foundry_sdk::files::write(&wm_path, "2026-05-01T00:00:00Z").unwrap();

        // Only 1 event, but it's a CI failure → anomaly.
        write_jsonl(
            &intake,
            "2026-05.jsonl",
            &[&fresh_event_line(
                "e1",
                "ci_pipeline_failure",
                "2026-05-29T10:00:00Z",
            )],
        );

        let block = ObserveEvents::new(intake.path(), &wm_path);
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(block.execute(&trigger()))
            .unwrap();

        assert_eq!(result.events[0].event_type, EventType::OpsObserved);
        let payload: OpsObservedPayload = result.events[0].parse_payload().unwrap();
        assert!(payload.proceed);
        assert!(payload.anomaly_present);
    }

    fn summary_written(fleet: Option<foundry_sdk::payload::FleetFailure>) -> Event {
        Event::new(
            EventType::MaintenanceSummaryWritten,
            "system".to_string(),
            Throttle::Full,
            serde_json::to_value(foundry_sdk::payload::MaintenanceSummaryWrittenPayload {
                summary_path: "/audits/runs/2026-11-20/summary.md".into(),
                fleet_failure: fleet,
            })
            .unwrap(),
        )
    }

    /// A nightly run in which most projects failed with one cause forces the
    /// digest even below the event threshold: the digest it starts carries a
    /// P0 anomaly naming the cause, and the pressure gate opens on it.
    #[tokio::test]
    async fn a_fleet_wide_maintenance_failure_forces_the_digest_with_a_p0_anomaly() {
        let intake = foundry_sdk::test_support::MemoryDir::new();
        let watermark = intake.path().join("watermark");
        let block = ObserveEvents::new(intake.path(), &watermark)
            .with_disk(vec![], foundry_sdk::disk::DiskThreshold::from_env());
        let cause = "agent authentication failed: Failed to authenticate: OAuth session expired";
        let fleet = foundry_sdk::payload::FleetFailure {
            attempted: 31,
            projects: (0..31).map(|n| format!("p{n}")).collect(),
            cause: cause.into(),
        };
        assert!(!block.accepts(&summary_written(None)), "a run without one forces nothing");
        let summary = summary_written(Some(fleet));
        assert!(block.accepts(&summary));

        let started = block.execute(&summary).await.unwrap();
        assert_eq!(started.events[0].event_type, EventType::OpsDigestStarted);
        let observed = block.execute(&started.events[0]).await.unwrap();

        let payload: OpsObservedPayload = observed.events[0].parse_payload().unwrap();
        assert!(payload.proceed && payload.anomaly_present);
        let anomaly = &payload.events[0];
        assert_eq!(anomaly.event_type, "maintenance_fleet_failure");
        assert_eq!(anomaly.urgency.as_deref(), Some("P0"));
        let text = anomaly.summary.as_deref().unwrap();
        assert!(
            text.contains(&format!("31 of 31 projects failed with the same cause: {cause}")),
            "{text}"
        );
    }

    #[test]
    fn malformed_trigger_payload_yields_failed_result() {
        let intake = foundry_sdk::test_support::MemoryDir::new();
        let wm_dir = foundry_sdk::test_support::MemoryDir::new();
        let wm_path = wm_dir.path().join("ops-digest.watermark");
        foundry_sdk::files::write(&wm_path, "2026-05-01T00:00:00Z").unwrap();

        // `forced_event` is expected to be an `OpsEventDigest` object, not a string.
        let bad_trigger = Event::new(
            EventType::OpsDigestStarted,
            "system".to_string(),
            Throttle::Full,
            serde_json::json!({ "forced_event": "not-an-object" }),
        );

        let block = ObserveEvents::new(intake.path(), &wm_path);
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(block.execute(&bad_trigger))
            .unwrap();

        assert!(!result.success, "malformed OpsDigestStarted payload must fail the block");
        assert!(result.events.is_empty(), "no events should be emitted on parse failure");
    }
}
