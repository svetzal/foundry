//! Why an escalated campaign waits on its owner.
//!
//! A campaign that escalates stops and waits for a person. The person needs
//! the reason to act on it, so the reason is kept in two places:
//!
//! - **On the campaign record**, as [`Campaign::open_escalation`]. Formation
//!   writes it when it moves the campaign to `escalated`, in the same store
//!   save as the status. It is present only while the campaign is
//!   `escalated`: every transition that leaves `escalated` clears it, because
//!   a reason for a question already answered is stale. The durable history of
//!   every escalation stays in the event log.
//! - **In the event log**, as the `campaign_escalated` event Formation emits
//!   beside the status change.
//!
//! A campaign that escalated before the record existed has a status of
//! `escalated` and no record. [`resolve_open_escalations`] fills those from the
//! newest `campaign_escalated` event for the campaign, and marks the result
//! [`CampaignEscalation::from_event_log`]. It changes only the in-memory copy
//! the reader holds. It never writes the store, so a read stays a read.
//!
//! A reader that holds only an event's id, such as the executive's
//! investigation of one escalation, reads what the event asked with
//! [`find_escalation_events`] and whether anyone still waits for the answer
//! with [`EscalationEvent::settled_by`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::time::UtcDateTime;
use serde::{Deserialize, Serialize};

use super::{Campaign, CampaignStatus};
use crate::event::{Event, EventType};
use crate::payload::CampaignTerminalPayload;
use crate::work_item_events::{EventLogReadError, log_files};

/// The reason Formation gives when a run result reaches a campaign that is
/// already `escalated`.
///
/// It restates the status, not why the campaign stopped, so it never replaces
/// the open escalation's reason and the event-log fallback skips it.
pub const REESCALATION_REASON: &str = "campaign is escalated and requires owner resumption";

/// Why a campaign is waiting on its owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignEscalation {
    /// The reason Formation recorded, as the `campaign_escalated` event
    /// carries it.
    pub reason: String,
    /// When the campaign escalated.
    pub escalated_at: UtcDateTime,
    /// Dispatched cycles at the escalation.
    pub cycles_completed: u64,
    /// Cycles whose work had landed at the escalation.
    pub cycles_landed: u64,
    /// The task agent's question, when a task stopped with
    /// `blocked_on_decision`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// The choices the task agent offered with its question.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    /// Set on a read copy whose record was recovered from the event log
    /// because the campaign escalated before Foundry kept the record. Foundry
    /// never persists a recovered record.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_event_log: bool,
}

/// Fill [`Campaign::open_escalation`] for every `escalated` campaign that has
/// none, from the newest `campaign_escalated` event naming it.
///
/// Reads the event log only when such a campaign exists. A campaign the log
/// has no event for keeps `None`: the reason is unknown, and saying so is
/// better than inventing one.
///
/// # Errors
///
/// Returns [`EventLogReadError`] when the events directory exists but cannot
/// be listed, or one of its files cannot be read. A missing directory is an
/// empty log.
pub fn resolve_open_escalations(
    campaigns: &mut [Campaign],
    events_dir: &Path,
) -> Result<(), EventLogReadError> {
    let missing: BTreeSet<String> = campaigns
        .iter()
        .filter(|c| c.status == CampaignStatus::Escalated && c.open_escalation.is_none())
        .map(|c| c.name.clone())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut found = read_escalations_from_log(events_dir, &missing)?;
    for campaign in campaigns.iter_mut().filter(|c| missing.contains(&c.name)) {
        campaign.open_escalation = found.remove(&campaign.name);
    }
    Ok(())
}

/// One `campaign_escalated` event, read back by its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscalationEvent {
    /// The campaign that escalated.
    pub campaign: String,
    pub occurred_at: UtcDateTime,
    /// The log also holds a newer escalation of the same campaign that asks
    /// its own question. One that only restates the status
    /// ([`REESCALATION_REASON`]) replaces nothing.
    pub replaced: bool,
}

impl EscalationEvent {
    /// Why nobody waits for this escalation's answer any more, or `None` while
    /// it is `campaign`'s current one.
    ///
    /// Formation records [`Campaign::open_escalation`] just before it emits
    /// the event, so a record newer than this event belongs to a later
    /// escalation.
    #[must_use]
    pub fn settled_by(&self, campaign: &Campaign) -> Option<String> {
        if campaign.status != CampaignStatus::Escalated {
            return Some(format!(
                "campaign {} is {} and no longer waits for this answer",
                campaign.name, campaign.status
            ));
        }
        let newer_record = campaign
            .open_escalation
            .as_ref()
            .is_some_and(|open| open.escalated_at > self.occurred_at);
        (self.replaced || newer_record)
            .then(|| format!("a newer escalation of campaign {} replaced this one", campaign.name))
    }
}

/// The `campaign_escalated` events in `events_dir` whose ids are in `ids`, by
/// id. An id that names no such event is absent.
///
/// # Errors
///
/// Returns [`EventLogReadError`] on an I/O fault, as
/// [`resolve_open_escalations`] describes.
pub fn find_escalation_events(
    events_dir: &Path,
    ids: &BTreeSet<String>,
) -> Result<BTreeMap<String, EscalationEvent>, EventLogReadError> {
    let escalations: Vec<(Event, CampaignTerminalPayload)> = read_escalated_events(events_dir)?
        .into_iter()
        .filter_map(|event| {
            let payload = event.parse_payload().ok()?;
            Some((event, payload))
        })
        .collect();
    Ok(escalations
        .iter()
        .filter(|(event, _)| ids.contains(&event.id))
        .map(|(event, payload)| {
            let replaced = escalations.iter().any(|(other, newer)| {
                newer.campaign == payload.campaign
                    && newer.reason != REESCALATION_REASON
                    && other.occurred_at > event.occurred_at
            });
            let found = EscalationEvent {
                campaign: payload.campaign.clone(),
                occurred_at: event.occurred_at,
                replaced,
            };
            (event.id.clone(), found)
        })
        .collect())
}

/// The newest escalation per named campaign in every `*.jsonl` file of
/// `events_dir`.
///
/// # Errors
///
/// Returns [`EventLogReadError`] on an I/O fault, as
/// [`resolve_open_escalations`] describes.
pub fn read_escalations_from_log(
    events_dir: &Path,
    names: &BTreeSet<String>,
) -> Result<BTreeMap<String, CampaignEscalation>, EventLogReadError> {
    Ok(newest_escalations(read_escalated_events(events_dir)?, names))
}

/// Every `campaign_escalated` event in every `*.jsonl` file of `events_dir`.
fn read_escalated_events(events_dir: &Path) -> Result<Vec<Event>, EventLogReadError> {
    let tag = EventType::CampaignEscalated.as_str();
    let mut events = Vec::new();
    for path in log_files(events_dir)? {
        let bytes = crate::files::read(&path).map_err(|source| EventLogReadError {
            path: path.clone(),
            source,
        })?;
        for (index, raw) in bytes.split(|byte| *byte == b'\n').enumerate() {
            let line = String::from_utf8_lossy(raw);
            if !line.contains(tag.as_str()) {
                continue;
            }
            match parse_escalated(line.trim(), &tag) {
                Ok(Some(event)) => events.push(event),
                Ok(None) => {}
                Err(error) => {
                    // Best-effort: one damaged line must not hide the reason
                    // a well-formed line elsewhere in the log still carries.
                    tracing::warn!(
                        path = %path.display(),
                        line = index + 1,
                        %error,
                        "skipping malformed event log line while reading campaign escalations"
                    );
                }
            }
        }
    }
    Ok(events)
}

/// Parse one line, returning it only when it is a `campaign_escalated` event.
/// Other event types that mention the name in their payload are not errors.
fn parse_escalated(line: &str, tag: &str) -> Result<Option<Event>, serde_json::Error> {
    let value: serde_json::Value = serde_json::from_str(line)?;
    if value["event_type"] != tag {
        return Ok(None);
    }
    serde_json::from_value(value).map(Some)
}

/// The newest escalation per named campaign among `events`.
///
/// Selection is by exact payload `campaign`. The newest `occurred_at` wins;
/// on a tie the later event in iteration order wins. An event whose reason is
/// [`REESCALATION_REASON`] is skipped, because it does not say why the
/// campaign stopped.
#[must_use]
pub fn newest_escalations(
    events: impl IntoIterator<Item = Event>,
    names: &BTreeSet<String>,
) -> BTreeMap<String, CampaignEscalation> {
    let mut newest: BTreeMap<String, CampaignEscalation> = BTreeMap::new();
    for event in events {
        if event.event_type != EventType::CampaignEscalated {
            continue;
        }
        let Ok(payload) = event.parse_payload::<CampaignTerminalPayload>() else {
            continue;
        };
        if !names.contains(&payload.campaign) || payload.reason == REESCALATION_REASON {
            continue;
        }
        let candidate = CampaignEscalation {
            reason: payload.reason,
            escalated_at: event.occurred_at,
            cycles_completed: payload.cycles_completed,
            cycles_landed: payload.cycles_landed,
            question: None,
            choices: Vec::new(),
            from_event_log: true,
        };
        match newest.get(&payload.campaign) {
            Some(held) if held.escalated_at > candidate.escalated_at => {}
            _ => {
                newest.insert(payload.campaign, candidate);
            }
        }
    }
    newest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::throttle::Throttle;

    fn escalated_event(campaign: &str, reason: &str, second: i64) -> Event {
        let mut event = Event::new(
            EventType::CampaignEscalated,
            "proj".to_string(),
            Throttle::Full,
            Event::serialize_payload(&CampaignTerminalPayload {
                campaign: campaign.to_string(),
                project: "proj".to_string(),
                reason: reason.to_string(),
                cycles_completed: 3,
                cycles_landed: 2,
            })
            .unwrap(),
        );
        event.occurred_at = UtcDateTime::from_timestamp(second, 0).unwrap();
        event
    }

    fn campaign(name: &str, status: CampaignStatus) -> Campaign {
        let mut campaign: Campaign = serde_json::from_value(serde_json::json!({
            "name": name, "project": "proj", "mission": "ship",
            "done_evidence": [{"kind": "review", "statement": "shipped"}]
        }))
        .unwrap();
        campaign.status = status;
        campaign
    }

    fn write_log(dir: &Path, file: &str, events: &[Event]) {
        let mut text = String::new();
        for event in events {
            text.push_str(&serde_json::to_string(event).unwrap());
            text.push('\n');
        }
        crate::files::create_dir_all(dir).unwrap();
        crate::files::write(dir.join(file), text).unwrap();
    }

    fn names(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn newest_escalation_wins_and_a_reescalation_never_replaces_the_reason() {
        let found = newest_escalations(
            vec![
                escalated_event("c", "budget exhausted (6)", 200),
                escalated_event("c", "first stop", 100),
                escalated_event("c", REESCALATION_REASON, 300),
                escalated_event("other", "not asked for", 400),
            ],
            &names(&["c"]),
        );
        assert_eq!(found.len(), 1);
        let held = &found["c"];
        assert_eq!(held.reason, "budget exhausted (6)");
        assert_eq!((held.cycles_completed, held.cycles_landed), (3, 2));
        assert!(held.from_event_log);
    }

    #[test]
    fn resolve_fills_only_escalated_campaigns_without_a_record_across_monthly_files() {
        let dir = crate::test_support::MemoryDir::new();
        let events = dir.path().join("events");
        write_log(&events, "2026-09.jsonl", &[escalated_event("legacy", "older stop", 100)]);
        write_log(
            &events,
            "2026-10.jsonl",
            &[
                escalated_event("legacy", "budget exhausted (6)", 200),
                escalated_event("active", "an old escalation", 150),
            ],
        );
        let mut damaged = crate::files::read_to_string(events.join("2026-10.jsonl")).unwrap();
        damaged.push_str("{\"event_type\":\"campaign_escalated\", broken\n");
        crate::files::write(events.join("2026-10.jsonl"), damaged).unwrap();

        let recorded = CampaignEscalation {
            reason: "kept as recorded".to_string(),
            escalated_at: UtcDateTime::from_timestamp(50, 0).unwrap(),
            cycles_completed: 1,
            cycles_landed: 0,
            question: None,
            choices: vec![],
            from_event_log: false,
        };
        let mut with_record = campaign("recorded", CampaignStatus::Escalated);
        with_record.open_escalation = Some(recorded.clone());
        let mut campaigns = vec![
            campaign("legacy", CampaignStatus::Escalated),
            campaign("active", CampaignStatus::Active),
            campaign("unknown", CampaignStatus::Escalated),
            with_record,
        ];

        resolve_open_escalations(&mut campaigns, &events).unwrap();

        let legacy = campaigns[0].open_escalation.as_ref().unwrap();
        assert_eq!(legacy.reason, "budget exhausted (6)");
        assert!(legacy.from_event_log);
        assert!(campaigns[1].open_escalation.is_none(), "only escalated campaigns resolve");
        assert!(campaigns[2].open_escalation.is_none(), "no event, no invented reason");
        assert_eq!(campaigns[3].open_escalation.as_ref(), Some(&recorded));
    }

    #[test]
    fn resolve_reads_nothing_when_no_campaign_needs_it_and_tolerates_a_missing_log() {
        let mut campaigns = vec![campaign("active", CampaignStatus::Active)];
        // An unreadable path would fail if it were read.
        resolve_open_escalations(&mut campaigns, Path::new("/dev/null/not-a-dir")).unwrap();

        let dir = crate::test_support::MemoryDir::new();
        let mut escalated = vec![campaign("c", CampaignStatus::Escalated)];
        resolve_open_escalations(&mut escalated, &dir.path().join("absent")).unwrap();
        assert!(escalated[0].open_escalation.is_none());
    }

    #[test]
    fn an_escalation_is_settled_once_its_campaign_moves_on_or_asks_again() {
        let dir = crate::test_support::MemoryDir::new();
        let events = dir.path().join("events");
        let first = escalated_event("c", "which port?", 100);
        let second = escalated_event("c", "budget exhausted (6)", 200);
        let restated = escalated_event("c", REESCALATION_REASON, 300);
        write_log(&events, "2026-09.jsonl", std::slice::from_ref(&first));
        write_log(
            &events,
            "2026-10.jsonl",
            &[
                second.clone(),
                restated.clone(),
                escalated_event("other", "unrelated", 400),
            ],
        );
        let ids = names(&[&first.id, &second.id, &restated.id, "not-an-escalation"]);

        let found = find_escalation_events(&events, &ids).unwrap();

        assert_eq!(found.len(), 3, "an id with no escalation event is absent");
        let mut held = campaign("c", CampaignStatus::Escalated);
        assert_eq!(
            found[&first.id].settled_by(&held).as_deref(),
            Some("a newer escalation of campaign c replaced this one")
        );
        assert_eq!(found[&second.id].settled_by(&held), None, "a restatement replaces nothing");
        assert_eq!(found[&restated.id].settled_by(&held), None);

        let mut open = CampaignEscalation {
            reason: "budget exhausted (6)".to_string(),
            escalated_at: second.occurred_at,
            cycles_completed: 3,
            cycles_landed: 2,
            question: None,
            choices: vec![],
            from_event_log: false,
        };
        held.open_escalation = Some(open.clone());
        assert_eq!(found[&second.id].settled_by(&held), None, "its own record");
        open.escalated_at = UtcDateTime::from_timestamp(500, 0).unwrap();
        held.open_escalation = Some(open);
        assert!(found[&second.id].settled_by(&held).is_some(), "a later record");

        held.status = CampaignStatus::Active;
        held.open_escalation = None;
        assert_eq!(
            found[&second.id].settled_by(&held).as_deref(),
            Some("campaign c is active and no longer waits for this answer")
        );
    }

    #[test]
    fn a_record_round_trips_and_omits_unset_fields() {
        let record = CampaignEscalation {
            reason: "r".to_string(),
            escalated_at: UtcDateTime::from_timestamp(1, 0).unwrap(),
            cycles_completed: 1,
            cycles_landed: 0,
            question: None,
            choices: vec![],
            from_event_log: false,
        };
        let json = serde_json::to_value(&record).unwrap();
        assert!(json.get("question").is_none());
        assert!(json.get("choices").is_none());
        assert!(json.get("from_event_log").is_none());
        assert_eq!(serde_json::from_value::<CampaignEscalation>(json).unwrap(), record);
    }
}
