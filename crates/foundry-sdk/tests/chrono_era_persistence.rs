//! State written by the chrono build loads unchanged and saves back
//! byte-for-byte.
//!
//! `tests/fixtures/chrono-era/` holds one file per persisted store, in the
//! shape the production daemon has on disk: the event JSONL, the work-item
//! ledger, campaigns (with initiatives and findings), the registry, sentinels,
//! pacing limits and pause state, and two trace files. The structure was
//! copied from production records and every value replaced with synthetic
//! data. The chrono build (Foundry 0.59.0) then loaded and saved each file
//! with the store's own `load`/`save`, so the bytes are what chrono wrote.
//! Timestamps cover every form that build produced: nanosecond, microsecond
//! and millisecond fractions, whole seconds, `Z` from serde and `+00:00` or
//! `-05:00` strings inside payloads.
//!
//! Each test decodes a fixture with the jiff build, encodes it the way the
//! daemon's `save` does, and requires the exact text back. The fixtures are
//! compiled in, so the check reads no files and stays in the gate. Other readers (ops-visualizer and
//! scripts) parse these files, so no field may change format.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use foundry_sdk::campaign::CampaignStore;
use foundry_sdk::event::Event;
use foundry_sdk::pacing::{Limits, PauseState};
use foundry_sdk::registry::Registry;
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::time::UtcDateTime;
use foundry_sdk::trace::ProcessResult;
use foundry_sdk::work_item::WorkItemStore;

/// A fixture's text, compiled into the test.
macro_rules! chrono_text {
    ($name:literal) => {
        include_str!(concat!("fixtures/chrono-era/", $name))
    };
}

fn instant(text: &str) -> UtcDateTime {
    UtcDateTime::parse_from_rfc3339(text).expect("valid timestamp")
}

#[test]
fn work_item_ledger_round_trips_byte_for_byte() {
    let store =
        WorkItemStore::from_json(chrono_text!("work-items.json")).expect("chrono ledger loads");
    let written = store.to_json().expect("encodes");
    assert_eq!(written, chrono_text!("work-items.json"));

    // Whole-second and millisecond values keep their exact instants.
    let first = &store.items[0];
    assert_eq!(first.submitted_at, instant("2026-01-03T04:05:06Z"));
    assert_eq!(first.started_at, Some(instant("2026-01-03T04:05:07.120Z")));
    assert_eq!(
        first.settled_at.map(|at| at.to_rfc3339()),
        Some("2026-01-05T03:05:47.123456789+00:00".to_string()),
        "nanosecond fraction survives"
    );
}

#[test]
fn campaign_store_round_trips_byte_for_byte() {
    let store =
        CampaignStore::from_json(chrono_text!("campaigns.json")).expect("chrono campaigns load");
    assert!(!store.campaigns.is_empty() && !store.initiatives.is_empty());
    assert_ne!(store.findings, Vec::new());
    let written = store.to_json().expect("encodes");
    assert_eq!(written, chrono_text!("campaigns.json"));
}

#[test]
fn registry_round_trips_byte_for_byte() {
    let registry =
        Registry::from_json(chrono_text!("registry.json")).expect("chrono registry loads");
    let written = registry.to_json().expect("encodes");
    assert_eq!(written, chrono_text!("registry.json"));
}

#[test]
fn sentinel_store_round_trips_byte_for_byte() {
    let store =
        SentinelStore::from_json(chrono_text!("sentinels.json")).expect("chrono sentinels load");
    let written = store.to_json().expect("encodes");
    assert_eq!(written, chrono_text!("sentinels.json"));
}

#[test]
fn pacing_files_round_trip_byte_for_byte() {
    let state =
        PauseState::from_json(chrono_text!("pacing-state.json")).expect("pause state loads");
    let written = state.to_json().expect("encodes");
    assert_eq!(written, chrono_text!("pacing-state.json"));

    let limits = Limits::from_json(chrono_text!("pacing.json")).expect("limits load");
    assert_eq!(serde_json::to_string_pretty(&limits).unwrap(), chrono_text!("pacing.json"));
}

#[test]
fn event_jsonl_round_trips_byte_for_byte() {
    // EventWriter writes `serde_json::to_string(event)` plus a newline.
    let chrono_text = chrono_text!("events.jsonl");
    let mut written = String::new();
    for line in chrono_text.lines() {
        let event: Event = serde_json::from_str(line).expect("chrono event parses");
        written.push_str(&serde_json::to_string(&event).unwrap());
        written.push('\n');
    }
    assert_eq!(written, chrono_text);

    let shapes: Vec<&str> = chrono_text
        .lines()
        .filter_map(|line| line.split("\"occurred_at\":\"").nth(1))
        .filter_map(|rest| rest.split('"').next())
        .collect();
    assert!(shapes.iter().any(|at| at.len() == "2026-01-01T00:00:00.123456789Z".len()));
    assert!(shapes.iter().any(|at| at.len() == "2026-01-01T00:00:00.123456Z".len()));
    assert!(shapes.contains(&"2026-01-03T04:05:06Z"));
}

#[test]
fn trace_files_round_trip_byte_for_byte() {
    // TraceWriter writes `serde_json::to_string_pretty(result)`.
    for (name, chrono_text) in [
        ("trace-0.json", chrono_text!("trace-0.json")),
        ("trace-1.json", chrono_text!("trace-1.json")),
    ] {
        let trace: ProcessResult = serde_json::from_str(chrono_text).expect("chrono trace parses");
        assert_eq!(serde_json::to_string_pretty(&trace).unwrap(), chrono_text, "{name}");
    }
}
