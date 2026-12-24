//! Pure rendering for the work-item ledger — the `foundry queue` views.
//!
//! Everything here takes already-fetched [`WorkItem`] wire records and returns
//! a `String`. Nothing in this module sorts: the daemon's `ListWorkItems`
//! contract already returns items in the reading order an operator wants, and
//! re-sorting here would silently disagree with it. The only arrangement these
//! functions apply is *grouping by state*, which partitions the daemon order
//! without disturbing the relative order inside any group.
//!
//! The overview and `open` views show stopped work through [`super::stopped`],
//! by who has the next move. Escalated campaigns and initiatives and Foundry's
//! questions are not ledger records, so in JSON each has its own array beside
//! `items`.

use std::fmt::Write as _;

use foundry_sdk::work_item::WorkItemState;
use foundry_sdk::work_source::{WorkSource, WorkSourceKind};
use serde::Serialize;

use super::stopped::{self, Decisions, Queue, settle_commands, shorten};
use crate::proto::{Campaign, ExecutiveInvestigation, Initiative, WorkItem, WorkItemEvent};

/// One wire source as text: `kind:ref`, with ` cycle <n>` when recorded.
///
/// Rendered through the SDK's own display so the ledger, the daemon log and
/// this CLI all spell a source the same way. A kind this build does not know
/// (a newer daemon) is shown as sent rather than dropped.
fn source_text(source: &crate::proto::WorkSource) -> String {
    WorkSourceKind::from_tag(&source.kind).map_or_else(
        || format!("{}:{}", source.kind, source.r#ref),
        |kind| {
            WorkSource {
                kind,
                reference: source.r#ref.clone(),
                cycle: source.cycle,
            }
            .to_string()
        },
    )
}

/// The source column of one row: the recorded source, or `-` when the item
/// records none.
fn source_column(item: &WorkItem) -> String {
    item.source.as_ref().map_or_else(|| "-".to_string(), source_text)
}

/// How many settled items the overview shows.
///
/// The settled group is unbounded on disk and grows forever, so the overview
/// shows only the newest page of it. The daemon returns settled items newest
/// first, so this is a prefix rather than a selection.
pub const SETTLED_SHOWN: usize = 20;

/// Confirmation of one daemon-authoritative owner settlement.
pub fn cancellation_notice(item: &WorkItem) -> String {
    transition_notice(item)
}

/// Confirmation of one daemon-authoritative owner transition: the item, the
/// state it is now in and why.
pub fn transition_notice(item: &WorkItem) -> String {
    format!("{}: {} — {}\n", item.id, item.state, item.reason)
}

/// Whether `item` is a campaign cycle that `foundry campaign cancel --now`
/// stopped and kept open for its owner.
fn kept_by_campaign_cancel(item: &WorkItem) -> bool {
    group_of(&item.state) == Group::Open
        && item
            .operator_action
            .as_ref()
            .is_some_and(|action| action.command == foundry_sdk::work_item::CAMPAIGN_CANCEL_COMMAND)
}

/// The owner's commands for a cycle a cancellation kept: resume preserved
/// work, or look at a worktree whose preservation failed, and close either.
fn kept_next_line(item: &WorkItem) -> String {
    format!("            {}", settle_commands(item))
}

/// What a `campaign cancel --now` did to the in-flight cycle's item, once its
/// disposal settled it: kept for the owner (with the commands that act on
/// it), or cancelled.
#[must_use]
pub fn cancelled_cycle(item: &WorkItem) -> String {
    if kept_by_campaign_cancel(item) {
        format!(
            "In-flight cycle {} kept for you, {}: {}\n{}\n",
            item.id,
            item.state,
            item.reason,
            kept_next_line(item).trim_start()
        )
    } else {
        format!("In-flight cycle {} {}: {}\n", item.id, item.state, item.reason)
    }
}

/// The in-flight cycle's item when its disposal had not settled it by the
/// time the CLI stopped waiting.
#[must_use]
pub fn cancelled_cycle_pending(id: &str) -> String {
    format!(
        "In-flight cycle {id}: disposal has not settled it yet.\nnext: foundry queue show {id}\n"
    )
}

/// Which of the four reading groups an item belongs to.
///
/// This mirrors the ordering groups the `ListWorkItems` contract documents, so
/// grouping the daemon's response by this never reorders anything within a
/// group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Group {
    /// An agent is working on it.
    Running,
    /// Admitted but not started.
    Queued,
    /// Stopped, and still to be settled.
    Open,
    /// Done with.
    Settled,
}

/// The group a serialized state tag puts an item in.
///
/// An unrecognised tag is treated as *open*: a state this build does not know
/// about is something to look at, so it is
/// surfaced rather than dropped from every group.
pub(super) fn group_of(state: &str) -> Group {
    match WorkItemState::from_tag(state) {
        Some(WorkItemState::Running) => Group::Running,
        Some(WorkItemState::Submitted | WorkItemState::Queued | WorkItemState::Held) => {
            Group::Queued
        }
        Some(WorkItemState::Landed | WorkItemState::Cancelled) => Group::Settled,
        Some(WorkItemState::Preserved | WorkItemState::NeedsDecision | WorkItemState::Failed)
        | None => Group::Open,
    }
}

/// The timestamp that placed an item in its group.
///
/// One rule per group, derived from the group rather than chosen by the caller,
/// so every view shows the same timestamp for the same item.
fn group_stamp(item: &WorkItem) -> &str {
    match group_of(&item.state) {
        Group::Running => item.started_at.as_deref().unwrap_or("-"),
        Group::Queued => item.submitted_at.as_str(),
        Group::Open | Group::Settled => item.settled_at.as_deref().unwrap_or("-"),
    }
}

/// The four groups of one fetched item list, each in the order it arrived.
#[derive(Debug, Default)]
pub struct Groups<'a> {
    /// Items an agent is working on.
    pub running: Vec<&'a WorkItem>,
    /// Items admitted but not started.
    pub queued: Vec<&'a WorkItem>,
    /// Items that stopped and are still to be settled.
    pub open: Vec<&'a WorkItem>,
    /// Terminal items, newest first, capped at [`SETTLED_SHOWN`].
    pub settled: Vec<&'a WorkItem>,
}

/// Partition `items` into the four reading groups, preserving the given order.
///
/// The settled group is truncated to [`SETTLED_SHOWN`]; every other group is
/// complete. Truncation is a prefix of the daemon's newest-first settled
/// order, so it drops the oldest terminal items rather than an arbitrary
/// subset.
#[must_use]
pub fn group(items: &[WorkItem]) -> Groups<'_> {
    let mut groups = Groups::default();
    for item in items {
        match group_of(&item.state) {
            Group::Running => groups.running.push(item),
            Group::Queued => groups.queued.push(item),
            Group::Open => groups.open.push(item),
            Group::Settled => {
                if groups.settled.len() < SETTLED_SHOWN {
                    groups.settled.push(item);
                }
            }
        }
    }
    groups
}

/// The most characters of a reason one row prints. `queue show` prints it all.
const ROW_REASON: usize = 160;

/// Column widths for one rendered section.
///
/// Computed per section so a section of short ids does not inherit the padding
/// of a wide one, and so the reason column always starts at a predictable
/// place within the block a reader is scanning.
struct Widths {
    id: usize,
    project: usize,
    kind: usize,
    lane: usize,
    source: usize,
    state: usize,
    stamp: usize,
}

impl Widths {
    fn of(items: &[&WorkItem]) -> Self {
        let mut widths = Self {
            id: 0,
            project: 0,
            kind: 0,
            lane: 0,
            source: 0,
            state: 0,
            stamp: 0,
        };
        for item in items {
            widths.id = widths.id.max(item.id.len());
            widths.project = widths.project.max(item.project.len());
            widths.kind = widths.kind.max(item.kind.len());
            widths.lane = widths.lane.max(item.lane.len());
            widths.source = widths.source.max(source_column(item).len());
            widths.state = widths.state.max(item.state.len());
            widths.stamp = widths.stamp.max(group_stamp(item).len());
        }
        widths
    }
}

/// One item as a single unwrapped line: id, project, kind, lane, source,
/// state, the timestamp that placed it in its group, then the one-line reason.
fn item_line(item: &WorkItem, widths: &Widths) -> String {
    let resumes = item.resumes.as_ref().map_or_else(String::new, |id| format!(" (resumes {id})"));
    let continues = if item.continues.is_empty() {
        String::new()
    } else {
        format!(" (continues {})", item.continues.join(", "))
    };
    format!(
        "  {id:<id_w$}  {project:<project_w$}  {kind:<kind_w$}  {lane:<lane_w$}  {source:<source_w$}  {state:<state_w$}  {stamp:<stamp_w$}  {reason}{resumes}{continues}",
        id = item.id,
        project = item.project,
        kind = item.kind,
        lane = item.lane,
        source = source_column(item),
        state = item.state,
        stamp = group_stamp(item),
        reason = shorten(&item.reason, ROW_REASON),
        id_w = widths.id,
        project_w = widths.project,
        kind_w = widths.kind,
        lane_w = widths.lane,
        source_w = widths.source,
        state_w = widths.state,
        stamp_w = widths.stamp,
    )
}

/// One headed block of items, or `(none)` when the group is empty.
fn section(out: &mut String, heading: &str, items: &[&WorkItem]) {
    let _ = writeln!(out, "{heading}");
    if items.is_empty() {
        let _ = writeln!(out, "  (none)");
    } else {
        let widths = Widths::of(items);
        for item in items {
            let _ = writeln!(out, "{}", item_line(item, &widths));
        }
    }
    let _ = writeln!(out);
}

/// Heading for the running group.
pub const RUNNING_HEADING: &str = "Running";
/// Heading for the queued group.
pub const QUEUED_HEADING: &str = "Queued";

/// Heading for the settled group, naming the cap it applies.
fn settled_heading() -> String {
    format!("Settled (last {SETTLED_SHOWN})")
}

/// The whole queue on one screen: running, queued, what has stopped by who has
/// the next move, then the newest settled items.
#[must_use]
pub fn queue_overview(queue: &Queue<'_>) -> String {
    let groups = group(queue.items);
    let mut out = String::new();
    section(&mut out, RUNNING_HEADING, &groups.running);
    section(&mut out, QUEUED_HEADING, &groups.queued);
    stopped::sections(&mut out, queue);
    section(&mut out, &settled_heading(), &groups.settled);
    out
}

/// Only what has stopped, by who has the next move.
#[must_use]
pub fn open_only(queue: &Queue<'_>) -> String {
    let mut out = String::new();
    stopped::sections(&mut out, queue);
    out
}

/// Stopped work with no word of who settles it: the items, then one row per
/// escalated campaign and initiative, or `(none)`.
pub(super) fn neutral_section(
    out: &mut String,
    heading: &str,
    items: &[&WorkItem],
    escalated: &[&Campaign],
    initiatives: &[Initiative],
) {
    let _ = writeln!(out, "{heading}");
    if items.is_empty() && escalated.is_empty() && initiatives.is_empty() {
        let _ = writeln!(out, "  (none)");
    }
    if !items.is_empty() {
        let widths = Widths::of(items);
        for item in items {
            let _ = writeln!(out, "{}", item_line(item, &widths));
            if kept_by_campaign_cancel(item) {
                let _ = writeln!(out, "{}", kept_next_line(item));
            }
        }
    }
    let name_width = escalated.iter().map(|c| c.name.len()).max().unwrap_or(0);
    let project_width = escalated.iter().map(|c| c.project.len()).max().unwrap_or(0);
    for campaign in escalated {
        let _ = writeln!(
            out,
            "{}",
            escalated_campaign_line(campaign, items, name_width, project_width)
        );
    }
    for initiative in initiatives {
        let _ = writeln!(
            out,
            "  initiative {0}  escalated  {1} open question(s)\n            next: foundry initiative show {0}",
            initiative.name,
            initiative.open_questions.len(),
        );
    }
    let _ = writeln!(out);
}

/// The reason printed for an escalated campaign whose reason was never
/// recorded, on the campaign or in the event log.
pub const UNRECORDED_ESCALATION: &str = "(reason not recorded)";

/// The ids of the open items that are cycles of `campaign`, in list order.
fn open_cycles<'a>(campaign: &Campaign, open: &[&'a WorkItem]) -> Vec<&'a str> {
    open.iter()
        .filter(|item| {
            item.source.as_ref().is_some_and(|source| {
                source.kind == WorkSourceKind::Campaign.tag() && source.r#ref == campaign.name
            })
        })
        .map(|item| item.id.as_str())
        .collect()
}

/// The owner's options for an escalated campaign row.
fn row_options(campaign: &Campaign) -> Vec<foundry_sdk::campaign::OwnerOption> {
    super::campaign::campaign_options(
        &campaign.name,
        &campaign.status,
        &campaign.authorized_by,
        campaign.cycles_completed,
        campaign.max_cycles,
    )
}

/// The command that shows a campaign's options, and the verbs it offers.
pub(super) fn campaign_next_line(campaign: &Campaign) -> String {
    let verbs: Vec<String> =
        row_options(campaign).into_iter().map(|option| option.control).collect();
    format!("next: foundry campaign show {} ({})", campaign.name, verbs.join(", "))
}

/// One escalated campaign as two lines: `campaign`, its name, project, status,
/// when it escalated and why (naming its open cycle items), then the command
/// that shows its options and the verbs it offers.
fn escalated_campaign_line(
    campaign: &Campaign,
    open: &[&WorkItem],
    name_width: usize,
    project_width: usize,
) -> String {
    let escalation = campaign.open_escalation.as_ref();
    let stamp = escalation.map_or("-", |e| e.escalated_at.as_str());
    let reason =
        shorten(escalation.map_or(UNRECORDED_ESCALATION, |e| e.reason.as_str()), ROW_REASON);
    let cycles = open_cycles(campaign, open);
    let cycles = if cycles.is_empty() {
        String::new()
    } else {
        format!(" (open cycle {})", cycles.join(", "))
    };
    format!(
        "  campaign  {name:<name_width$}  {project:<project_width$}  {status}  {stamp}  {reason}{cycles}\n            {next}",
        name = campaign.name,
        project = campaign.project,
        status = campaign.status,
        next = campaign_next_line(campaign),
    )
}

/// Append one labelled field, skipping it entirely when the value is absent.
///
/// Absent means absent: an optional the ledger never recorded produces no line
/// at all, so a reader never has to tell a recorded empty string from a field
/// that was never set.
fn optional_field(out: &mut String, label: &str, value: Option<&str>) {
    if let Some(value) = value {
        let _ = writeln!(out, "{label:<18}{value}");
    }
}

/// One item's full durable record, one field per line.
///
/// Every settlement field is rendered only when the ledger recorded it. That
/// includes `worktree_removed`, where a recorded `false` and "never recorded"
/// are different facts: the first prints `no`, the second prints nothing.
#[must_use]
pub fn item_detail(item: &WorkItem) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{:<18}{}", "Id:", item.id);
    let _ = writeln!(out, "{:<18}{}", "Project:", item.project);
    let _ = writeln!(out, "{:<18}{}", "Objective:", item.objective);
    let _ = writeln!(out, "{:<18}{}", "Kind:", item.kind);
    let _ = writeln!(out, "{:<18}{}", "Lane:", item.lane);
    let _ = writeln!(out, "{:<18}{}", "Origin:", item.origin);
    optional_field(&mut out, "Source:", item.source.as_ref().map(source_text).as_deref());
    let _ = writeln!(out, "{:<18}{}", "State:", item.state);
    let _ = writeln!(out, "{:<18}{}", "Reason:", item.reason);
    if let Some(care) = &item.care {
        let holder = match care.holder.as_str() {
            "foundry" => "Foundry",
            "owner" => "you",
            "kept" => "nobody; you asked to keep it",
            other => other,
        };
        let _ = writeln!(out, "{:<18}{holder}", "Held by:");
        let _ = writeln!(out, "{:<18}{}", "Next step:", care.next_step);
        let investigation = Some(care.investigation_id.as_str()).filter(|id| !id.is_empty());
        optional_field(&mut out, "Investigation:", investigation);
    }
    let _ = writeln!(out, "{:<18}{}", "Submitted:", item.submitted_at);
    optional_field(&mut out, "Started:", item.started_at.as_deref());
    optional_field(&mut out, "Settled:", item.settled_at.as_deref());
    optional_field(&mut out, "Resumes:", item.resumes.as_deref());
    if !item.continues.is_empty() {
        let _ = writeln!(out, "{:<18}{}", "Continues:", item.continues.join(", "));
    }
    if let Some(follow_up) = &item.follow_up {
        follow_up_fields(&mut out, follow_up);
    }
    if let Some(watch) = &item.ci {
        trunk_ci_fields(&mut out, watch);
    }
    if !item.depends_on.is_empty() {
        let _ = writeln!(out, "{:<18}{}", "Depends on:", item.depends_on.join(", "));
    }
    optional_field(&mut out, "Not before:", item.not_before.as_deref());
    optional_field(&mut out, "Trace:", item.trace_id.as_deref());
    optional_field(&mut out, "Verdict:", item.verdict.as_deref());
    optional_field(&mut out, "Landed commit:", item.landed_commit.as_deref());
    optional_field(&mut out, "Preservation ref:", item.preservation_ref.as_deref());
    optional_field(&mut out, "Worktree:", item.worktree.as_deref());
    optional_field(
        &mut out,
        "Worktree removed:",
        item.worktree_removed.map(|removed| if removed { "yes" } else { "no" }),
    );
    if let Some(action) = &item.operator_action {
        let _ = writeln!(out, "{:<18}{} ({})", "Operator action:", action.command, action.origin);
        let _ = writeln!(
            out,
            "{:<18}{} — {}",
            "Previous state:", action.previous_state, action.previous_reason
        );
        optional_field(&mut out, "Prior settlement:", action.previous_settled_at.as_deref());
    }
    out
}

/// A follow-up's obligation: the landed item it follows (and the commit, when
/// recorded), what is owed, then each gap on its own line.
fn follow_up_fields(out: &mut String, follow_up: &crate::proto::WorkItemFollowUp) {
    let commit = follow_up
        .commit
        .as_ref()
        .map_or_else(String::new, |commit| format!(" (landed as {commit})"));
    let _ = writeln!(out, "{:<18}{}{commit}", "Follows up:", follow_up.of);
    let _ = writeln!(out, "{:<18}{}", "Obligation:", follow_up.obligation);
    for (index, gap) in follow_up.gaps.iter().enumerate() {
        let label = if index == 0 { "Gaps:" } else { "" };
        let _ = writeln!(out, "{label:<18}- {gap}");
    }
    optional_field(out, "Red run:", follow_up.run_url.as_deref());
    for (index, job) in follow_up.failing_jobs.iter().enumerate() {
        let label = if index == 0 { "Failing jobs:" } else { "" };
        let _ = writeln!(out, "{label:<18}- {job}");
    }
    if let Some(tail) = follow_up.log_tail.as_deref().filter(|tail| !tail.trim().is_empty()) {
        let _ = writeln!(out, "Log tail:");
        for line in tail.lines() {
            let _ = writeln!(out, "    {line}");
        }
    }
}

/// A watched item's trunk CI: where the watch stands, on which commit, and
/// the run that decided it; then why, and the follow-up red opened, when
/// recorded.
fn trunk_ci_fields(out: &mut String, watch: &crate::proto::WorkItemTrunkCi) {
    let run = watch.run_url.as_deref().map_or_else(String::new, |url| format!(" {url}"));
    let _ = writeln!(
        out,
        "{:<18}{} at {} on {}{run}",
        "Trunk CI:", watch.state, watch.commit, watch.branch
    );
    optional_field(out, "CI detail:", watch.detail.as_deref());
    optional_field(out, "CI follow-up:", watch.follow_up.as_deref());
}

/// The heading above an item's events in `queue show`.
pub const EVENTS_HEADING: &str = "Events:";

/// The line printed under [`EVENTS_HEADING`] when the item has no events, so
/// an empty history reads as a stated fact rather than as nothing.
pub const NO_EVENTS_LINE: &str = "  (no events)";

/// One `work_item_*` event as a single line: when, what, the state it left the
/// item in, the event id and why. An event that records disposal adds a
/// second, indented line naming what was removed and what was left.
#[must_use]
pub fn event_line(event: &WorkItemEvent) -> String {
    let line = format!(
        "  {}  {:<19}  {:<14}  {}  {}",
        event.occurred_at, event.event_type, event.state, event.id, event.reason
    );
    match &event.disposal {
        Some(disposal) => format!("{line}\n  {:<19}  {disposal}", ""),
        None => line,
    }
}

/// An item's events under their heading, one line each in the order they
/// arrived, or [`NO_EVENTS_LINE`] when there are none.
#[must_use]
pub fn events_section(events: &[WorkItemEvent]) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{EVENTS_HEADING}");
    if events.is_empty() {
        let _ = writeln!(out, "{NO_EVENTS_LINE}");
    }
    for event in events {
        let _ = writeln!(out, "{}", event_line(event));
    }
    out
}

/// `queue show`: one item's full durable record, a blank line, then its events.
#[must_use]
pub fn item_with_events_detail(item: &WorkItem, events: &[WorkItemEvent]) -> String {
    format!("{}\n{}", item_detail(item), events_section(events))
}

/// JSON projection of one `work_item_*` event.
#[derive(Serialize)]
struct JsonEvent<'a> {
    id: &'a str,
    event_type: &'a str,
    occurred_at: &'a str,
    state: &'a str,
    reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disposal: Option<&'a str>,
}

impl<'a> From<&'a WorkItemEvent> for JsonEvent<'a> {
    fn from(event: &'a WorkItemEvent) -> Self {
        Self {
            id: &event.id,
            event_type: &event.event_type,
            occurred_at: &event.occurred_at,
            state: &event.state,
            reason: &event.reason,
            trace_id: event.trace_id.as_deref(),
            disposal: event.disposal.as_deref(),
        }
    }
}

/// One item's record with every existing key unchanged, plus its `events`.
#[derive(Serialize)]
struct JsonItemWithEvents<'a> {
    #[serde(flatten)]
    item: JsonItem<'a>,
    events: Vec<JsonEvent<'a>>,
}

/// JSON projection of one wire record.
///
/// The prost-generated [`WorkItem`] carries no `Serialize`, so the JSON shape
/// is stated once here. Every optional is skipped when unset, which is what
/// makes an absent field distinguishable from a recorded empty string or
/// `false` after a round trip.
#[derive(Serialize)]
pub(crate) struct JsonItem<'a> {
    id: &'a str,
    project: &'a str,
    objective: &'a str,
    kind: &'a str,
    lane: &'a str,
    origin: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<JsonSource<'a>>,
    submitted_at: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    settled_at: Option<&'a str>,
    state: &'a str,
    reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verdict: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    landed_commit: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preservation_ref: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree_removed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operator_action: Option<JsonOperatorAction<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resumes: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    continues: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    follow_up: Option<JsonFollowUp<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ci: Option<JsonTrunkCi<'a>>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    depends_on: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    not_before: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    care: Option<JsonCare<'a>>,
}

/// JSON projection of who settles a stopped item.
#[derive(Serialize)]
struct JsonCare<'a> {
    holder: &'a str,
    next_step: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    investigation_id: &'a str,
}

impl<'a> From<&'a crate::proto::WorkItemCare> for JsonCare<'a> {
    fn from(care: &'a crate::proto::WorkItemCare) -> Self {
        Self {
            holder: &care.holder,
            next_step: &care.next_step,
            investigation_id: &care.investigation_id,
        }
    }
}

/// JSON projection of a recorded source: the same keys the ledger writes.
#[derive(Serialize)]
struct JsonSource<'a> {
    kind: &'a str,
    #[serde(rename = "ref")]
    reference: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cycle: Option<u64>,
}

impl<'a> From<&'a crate::proto::WorkSource> for JsonSource<'a> {
    fn from(source: &'a crate::proto::WorkSource) -> Self {
        Self {
            kind: &source.kind,
            reference: &source.r#ref,
            cycle: source.cycle,
        }
    }
}

/// JSON projection of a follow-up's obligation: the same flat keys the ledger
/// writes (`of`, `commit`, the `obligation` tag, then the obligation's fields).
#[derive(Serialize)]
struct JsonFollowUp<'a> {
    of: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<&'a str>,
    obligation: &'a str,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    gaps: &'a [String],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    failing_jobs: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    log_tail: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_url: Option<&'a str>,
}

impl<'a> From<&'a crate::proto::WorkItemFollowUp> for JsonFollowUp<'a> {
    fn from(follow_up: &'a crate::proto::WorkItemFollowUp) -> Self {
        Self {
            of: &follow_up.of,
            commit: follow_up.commit.as_deref(),
            obligation: &follow_up.obligation,
            gaps: &follow_up.gaps,
            failing_jobs: &follow_up.failing_jobs,
            log_tail: follow_up.log_tail.as_deref(),
            run_url: follow_up.run_url.as_deref(),
        }
    }
}

/// JSON projection of a trunk CI watch: the same keys the ledger writes.
#[derive(Serialize)]
struct JsonTrunkCi<'a> {
    repo: &'a str,
    branch: &'a str,
    commit: &'a str,
    state: &'a str,
    requested_at: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    concluded_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_url: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    failing_jobs: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    log_tail: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    follow_up: Option<&'a str>,
}

impl<'a> From<&'a crate::proto::WorkItemTrunkCi> for JsonTrunkCi<'a> {
    fn from(watch: &'a crate::proto::WorkItemTrunkCi) -> Self {
        Self {
            repo: &watch.repo,
            branch: &watch.branch,
            commit: &watch.commit,
            state: &watch.state,
            requested_at: &watch.requested_at,
            concluded_at: watch.concluded_at.as_deref(),
            run_url: watch.run_url.as_deref(),
            failing_jobs: &watch.failing_jobs,
            log_tail: watch.log_tail.as_deref(),
            detail: watch.detail.as_deref(),
            follow_up: watch.follow_up.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct JsonOperatorAction<'a> {
    command: &'a str,
    origin: &'a str,
    previous_state: &'a str,
    previous_reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_settled_at: Option<&'a str>,
}

impl<'a> From<&'a crate::proto::WorkItemOperatorAction> for JsonOperatorAction<'a> {
    fn from(action: &'a crate::proto::WorkItemOperatorAction) -> Self {
        Self {
            command: &action.command,
            origin: &action.origin,
            previous_state: &action.previous_state,
            previous_reason: &action.previous_reason,
            previous_settled_at: action.previous_settled_at.as_deref(),
        }
    }
}

impl<'a> From<&'a WorkItem> for JsonItem<'a> {
    fn from(item: &'a WorkItem) -> Self {
        Self {
            id: &item.id,
            resumes: item.resumes.as_deref(),
            continues: &item.continues,
            follow_up: item.follow_up.as_ref().map(JsonFollowUp::from),
            ci: item.ci.as_ref().map(JsonTrunkCi::from),
            project: &item.project,
            objective: &item.objective,
            kind: &item.kind,
            lane: &item.lane,
            origin: &item.origin,
            source: item.source.as_ref().map(JsonSource::from),
            submitted_at: &item.submitted_at,
            started_at: item.started_at.as_deref(),
            settled_at: item.settled_at.as_deref(),
            state: &item.state,
            reason: &item.reason,
            trace_id: item.trace_id.as_deref(),
            verdict: item.verdict.as_deref(),
            landed_commit: item.landed_commit.as_deref(),
            preservation_ref: item.preservation_ref.as_deref(),
            worktree: item.worktree.as_deref(),
            worktree_removed: item.worktree_removed,
            operator_action: item.operator_action.as_ref().map(JsonOperatorAction::from),
            depends_on: &item.depends_on,
            not_before: item.not_before.as_deref(),
            care: item.care.as_ref().map(JsonCare::from),
        }
    }
}

/// Serialize a borrowed JSON projection.
///
/// Every projection here ([`JsonItem`] and the campaign projections built on
/// it) is strings, integers, bools, sequences and options of those, none of
/// which `serde_json` can fail on, and the failure it would report has no
/// caller-actionable form.
#[allow(
    clippy::expect_used,
    reason = "the JSON projections are strings, numbers and plain options, which are infallibly serializable"
)]
pub(crate) fn to_pretty<T: Serialize>(value: &T) -> String {
    let mut out = serde_json::to_string_pretty(value).expect("JsonItem is infallibly serializable");
    out.push('\n');
    out
}

/// JSON projection of one escalated campaign row.
#[derive(Serialize)]
struct JsonEscalatedCampaign<'a> {
    name: &'a str,
    project: &'a str,
    status: &'a str,
    cycles_completed: u64,
    cycles_landed: u64,
    max_cycles: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    open_escalation: Option<super::campaign::JsonEscalation<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    open_cycles: Vec<&'a str>,
    owner_options: Vec<foundry_sdk::campaign::OwnerOption>,
}

/// The list forms' JSON: the ledger items and, beside them, the escalated
/// campaigns and initiatives, and the questions Foundry asks the owner.
#[derive(Serialize)]
struct JsonQueueList<'a> {
    items: Vec<JsonItem<'a>>,
    escalated_campaigns: Vec<JsonEscalatedCampaign<'a>>,
    escalated_initiatives: &'a [Initiative],
    decisions: Vec<&'a ExecutiveInvestigation>,
    /// Why `decisions` is empty when nobody could say what it holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    decisions_unavailable: Option<&'a str>,
}

/// Work under an escalated initiative is told by that initiative.
fn queue_list_json(queue: &Queue<'_>, open_group_only: bool) -> String {
    let told = |item: &WorkItem| {
        group_of(&item.state) == Group::Open
            && queue.initiatives.iter().any(|one| stopped::is_work_of(one, item))
    };
    let open: Vec<&WorkItem> =
        group(queue.items).open.into_iter().filter(|item| !told(item)).collect();
    let items = if open_group_only {
        open.clone()
    } else {
        queue.items.iter().filter(|item| !told(item)).collect()
    };
    let (decisions, decisions_unavailable) = match queue.decisions {
        Decisions::Known(records) => (stopped::questions(records).collect(), None),
        Decisions::Unavailable(why) => (Vec::new(), Some(why)),
        Decisions::Offline => (Vec::new(), Some("not read with --offline")),
    };
    to_pretty(&JsonQueueList {
        items: items.into_iter().map(JsonItem::from).collect(),
        escalated_campaigns: queue
            .campaigns
            .iter()
            .map(|campaign| JsonEscalatedCampaign {
                name: &campaign.name,
                project: &campaign.project,
                status: &campaign.status,
                cycles_completed: campaign.cycles_completed,
                cycles_landed: campaign.cycles_landed,
                max_cycles: campaign.max_cycles,
                open_escalation: campaign
                    .open_escalation
                    .as_ref()
                    .map(super::campaign::JsonEscalation::from),
                open_cycles: open_cycles(campaign, &open),
                owner_options: row_options(campaign),
            })
            .collect(),
        escalated_initiatives: queue.initiatives,
        decisions,
        decisions_unavailable,
    })
}

/// Every fetched item, in the order it arrived, as one object:
/// `items`, `escalated_campaigns`, `escalated_initiatives` and `decisions`.
///
/// No grouping and no cap: the JSON form is the fetched data, and a consumer
/// that wants groups applies [`group`]'s rules itself.
#[must_use]
pub fn items_json(queue: &Queue<'_>) -> String {
    queue_list_json(queue, false)
}

/// The same object as [`items_json`], with only the stopped items.
#[must_use]
pub fn open_json(queue: &Queue<'_>) -> String {
    queue_list_json(queue, true)
}

/// `queue show --json`: one item as a JSON object carrying every record key
/// [`items_json`] gives it, plus an `events` array in the order it arrived.
#[must_use]
pub fn item_with_events_json(item: &WorkItem, events: &[WorkItemEvent]) -> String {
    to_pretty(&JsonItemWithEvents {
        item: JsonItem::from(item),
        events: events.iter().map(JsonEvent::from).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal wire record in `state`, with the timestamps that state implies.
    fn item(id: &str, state: &str) -> WorkItem {
        let settled =
            matches!(state, "landed" | "cancelled" | "preserved" | "needs_decision" | "failed");
        WorkItem {
            id: id.to_string(),
            project: "alpha".to_string(),
            objective: "do the thing".to_string(),
            kind: "task".to_string(),
            lane: "interactive".to_string(),
            origin: "cli".to_string(),
            submitted_at: "2026-09-30T01:00:00+00:00".to_string(),
            started_at: Some("2026-09-30T01:00:01+00:00".to_string()),
            settled_at: settled.then(|| "2026-09-30T01:00:02+00:00".to_string()),
            state: state.to_string(),
            reason: format!("{state} reason"),
            trace_id: None,
            verdict: None,
            landed_commit: None,
            preservation_ref: None,
            worktree: None,
            worktree_removed: None,
            operator_action: None,
            resumes: None,
            source: None,
            depends_on: Vec::new(),
            not_before: None,
            continues: Vec::new(),
            follow_up: None,
            ci: None,
            care: None,
        }
    }

    /// What `--offline` lists.
    fn offline<'a>(items: &'a [WorkItem], campaigns: &'a [Campaign]) -> Queue<'a> {
        Queue {
            items,
            campaigns,
            initiatives: &[],
            decisions: Decisions::Offline,
            now: foundry_sdk::time::UtcDateTime::from_timestamp(1_790_000_000, 0).unwrap(),
        }
    }

    fn queue_overview(items: &[WorkItem], campaigns: &[Campaign]) -> String {
        super::queue_overview(&offline(items, campaigns))
    }

    fn open_only(items: &[WorkItem], campaigns: &[Campaign]) -> String {
        super::open_only(&offline(items, campaigns))
    }

    fn items_json(items: &[WorkItem], campaigns: &[Campaign]) -> String {
        super::items_json(&offline(items, campaigns))
    }

    fn open_json(items: &[WorkItem], campaigns: &[Campaign]) -> String {
        super::open_json(&offline(items, campaigns))
    }

    #[test]
    fn cancellation_notice_names_the_exact_item_and_owner_reason() {
        let mut cancelled = item("wi_owner_target", "cancelled");
        cancelled.reason = "owner discharged obligation".to_string();
        assert_eq!(
            super::cancellation_notice(&cancelled),
            "wi_owner_target: cancelled — owner discharged obligation\n"
        );
    }

    fn ids(items: &[&WorkItem]) -> Vec<String> {
        items.iter().map(|item| item.id.clone()).collect()
    }

    /// One item in every state, in the order `ListWorkItems` would return them.
    fn every_state() -> Vec<WorkItem> {
        vec![
            item("wi_running", "running"),
            item("wi_submitted", "submitted"),
            item("wi_queued", "queued"),
            item("wi_held", "held"),
            item("wi_preserved", "preserved"),
            item("wi_needs", "needs_decision"),
            item("wi_failed", "failed"),
            item("wi_landed", "landed"),
            item("wi_cancelled", "cancelled"),
        ]
    }

    // ── grouping ──────────────────────────────────────────────────────────────

    #[test]
    fn the_four_groups_hold_exactly_the_expected_ids_in_daemon_order() {
        let items = every_state();
        let groups = group(&items);

        assert_eq!(ids(&groups.running), vec!["wi_running"]);
        assert_eq!(ids(&groups.queued), vec!["wi_submitted", "wi_queued", "wi_held"]);
        assert_eq!(ids(&groups.open), vec!["wi_preserved", "wi_needs", "wi_failed"]);
        assert_eq!(ids(&groups.settled), vec!["wi_landed", "wi_cancelled"]);
    }

    #[test]
    fn grouping_never_reorders_within_a_group() {
        // Deliberately reverse-alphabetical: grouping must not restore order.
        let items = vec![
            item("wi_z", "running"),
            item("wi_a", "running"),
            item("wi_m", "running"),
        ];
        let groups = group(&items);
        assert_eq!(ids(&groups.running), vec!["wi_z", "wi_a", "wi_m"]);
    }

    #[test]
    fn an_unrecognised_state_is_surfaced_as_open_rather_than_dropped() {
        let items = vec![item("wi_strange", "quantum_superposition")];
        let groups = group(&items);
        assert_eq!(ids(&groups.open), vec!["wi_strange"]);
        assert!(
            groups.running.is_empty(),
            "expected `groups.running` to be empty: {:?}",
            groups.running
        );
        assert!(
            groups.queued.is_empty(),
            "expected `groups.queued` to be empty: {:?}",
            groups.queued
        );
        assert!(
            groups.settled.is_empty(),
            "expected `groups.settled` to be empty: {:?}",
            groups.settled
        );
    }

    #[test]
    fn twenty_five_terminal_items_yield_only_the_twenty_newest_ids() {
        // Newest first, as the daemon returns settled items.
        let items: Vec<WorkItem> =
            (0..25).map(|n| item(&format!("wi_t{n:02}"), "landed")).collect();
        let groups = group(&items);

        let shown = ids(&groups.settled);
        assert_eq!(shown.len(), SETTLED_SHOWN);
        assert_eq!(shown.first().map(String::as_str), Some("wi_t00"));
        assert_eq!(shown.last().map(String::as_str), Some("wi_t19"));
        for dropped in ["wi_t20", "wi_t21", "wi_t22", "wi_t23", "wi_t24"] {
            assert!(!shown.contains(&dropped.to_string()), "{dropped} must be omitted");
        }
    }

    #[test]
    fn the_settled_cap_never_truncates_the_other_three_groups() {
        let mut items: Vec<WorkItem> =
            (0..25).map(|n| item(&format!("wi_r{n:02}"), "running")).collect();
        items.extend((0..25).map(|n| item(&format!("wi_f{n:02}"), "failed")));
        let groups = group(&items);
        assert_eq!(groups.running.len(), 25);
        assert_eq!(groups.open.len(), 25);
    }

    // ── overview rendering ────────────────────────────────────────────────────

    #[test]
    fn the_overview_prints_every_id_under_its_own_heading_in_order() {
        let items = every_state();
        let out = queue_overview(&items, &[]);

        let headings = [
            RUNNING_HEADING.to_string(),
            QUEUED_HEADING.to_string(),
            stopped::STOPPED_HEADING.to_string(),
            settled_heading(),
        ];
        let mut cursor = 0usize;
        for heading in &headings {
            let at = out[cursor..]
                .find(heading.as_str())
                .unwrap_or_else(|| panic!("heading '{heading}' missing from:\n{out}"));
            cursor += at + heading.len();
        }

        for expected in [
            ("wi_running", RUNNING_HEADING.to_string()),
            ("wi_queued", QUEUED_HEADING.to_string()),
            ("wi_failed", stopped::STOPPED_HEADING.to_string()),
            ("wi_landed", settled_heading()),
        ] {
            let (id, heading) = expected;
            let start = out.find(heading.as_str()).expect("heading present");
            let rest = &out[start..];
            let id_at = rest.find(id).unwrap_or_else(|| panic!("{id} missing after {heading}"));
            // The id must appear before the next blank-line section break.
            let break_at = rest.find("\n\n").unwrap_or(rest.len());
            assert!(id_at < break_at, "{id} should sit under '{heading}' in:\n{out}");
        }
    }

    #[test]
    fn an_overview_line_carries_id_project_kind_lane_state_stamp_and_reason() {
        let out = queue_overview(&[item("wi_one", "running")], &[]);
        let line = out
            .lines()
            .find(|line| line.contains("wi_one"))
            .expect("the running line must be present");
        for field in [
            "wi_one",
            "alpha",
            "task",
            "interactive",
            "running",
            "2026-09-30T01:00:01+00:00",
            "running reason",
        ] {
            assert!(line.contains(field), "line '{line}' should carry '{field}'");
        }
    }

    #[test]
    fn an_empty_group_renders_as_none_rather_than_a_bare_heading() {
        let out = queue_overview(&[], &[]);
        assert_eq!(out.matches("  (none)").count(), 4, "all four groups empty:\n{out}");
    }

    #[test]
    fn a_running_item_with_no_started_at_shows_a_dash_for_its_stamp() {
        let mut running = item("wi_nostart", "running");
        running.started_at = None;
        let out = queue_overview(&[running], &[]);
        let line = out.lines().find(|line| line.contains("wi_nostart")).expect("line present");
        assert!(line.contains(" - "), "line '{line}' should show a dash stamp");
    }

    // ── queue open ────────────────────────────────────────────────────────────

    #[test]
    fn open_only_carries_the_open_ids_and_none_of_the_running_or_landed_ids() {
        let out = open_only(&every_state(), &[]);
        for present in ["wi_preserved", "wi_needs", "wi_failed"] {
            assert!(out.contains(present), "{present} must appear in:\n{out}");
        }
        for absent in [
            "wi_running",
            "wi_submitted",
            "wi_queued",
            "wi_landed",
            "wi_cancelled",
        ] {
            assert!(!out.contains(absent), "{absent} must not appear in:\n{out}");
        }
    }

    #[test]
    fn open_only_prints_no_other_heading() {
        let out = open_only(&every_state(), &[]);
        assert!(out.contains(stopped::STOPPED_HEADING));
        assert!(!out.contains(RUNNING_HEADING));
        assert!(!out.contains(QUEUED_HEADING));
    }

    /// A cycle `campaign cancel --now` kept, with the owner action it records.
    fn kept(id: &str, state: &str) -> WorkItem {
        let mut kept = item(id, state);
        kept.kind = "campaign_cycle".to_string();
        kept.reason = "campaign ship cancelled: wrong approach; in-flight work kept at \
                       foundry-task/demo-ship-c2-abcdef"
            .to_string();
        kept.operator_action = Some(crate::proto::WorkItemOperatorAction {
            command: foundry_sdk::work_item::CAMPAIGN_CANCEL_COMMAND.to_string(),
            origin: "max-headroom".to_string(),
            previous_state: "running".to_string(),
            previous_reason: "running".to_string(),
            previous_settled_at: None,
        });
        kept
    }

    #[test]
    fn open_only_names_the_owners_commands_for_a_cycle_a_cancellation_kept() {
        let out = open_only(&[kept("wi_kept", "preserved"), item("wi_other", "preserved")], &[]);
        let lines: Vec<&str> = out.lines().collect();
        let row = lines.iter().position(|line| line.contains("wi_kept")).unwrap();
        assert!(lines[row].contains("in-flight work kept at"), "{out}");
        assert_eq!(
            lines[row + 1],
            "            next: foundry queue resume wi_kept | foundry queue close wi_kept --reason \"...\""
        );
        assert!(!out.contains("resume wi_other"), "only kept work gets the hint: {out}");
    }

    #[test]
    fn a_kept_cycle_whose_preservation_failed_points_at_show_not_resume() {
        let out = open_only(&[kept("wi_kept", "failed")], &[]);
        assert!(
            out.contains("next: foundry queue show wi_kept | foundry queue close wi_kept"),
            "{out}"
        );
    }

    #[test]
    fn the_cancel_output_says_what_happened_to_the_in_flight_cycle() {
        assert_eq!(
            cancelled_cycle(&kept("wi_kept", "preserved")),
            "In-flight cycle wi_kept kept for you, preserved: campaign ship cancelled: wrong \
             approach; in-flight work kept at foundry-task/demo-ship-c2-abcdef\n\
             next: foundry queue resume wi_kept | foundry queue close wi_kept --reason \"...\"\n"
        );
        let mut discarded = item("wi_gone", "cancelled");
        discarded.reason = "wrong approach".to_string();
        assert_eq!(
            cancelled_cycle(&discarded),
            "In-flight cycle wi_gone cancelled: wrong approach\n"
        );
        assert!(cancelled_cycle_pending("wi_slow").contains("next: foundry queue show wi_slow"));
    }

    // ── detail rendering ──────────────────────────────────────────────────────

    #[test]
    fn detail_of_an_unsettled_item_omits_every_settlement_field() {
        let out = item_detail(&item("wi_running", "running"));

        assert!(out.contains("Id:               wi_running"), "got:\n{out}");
        assert!(out.contains("Project:          alpha"), "got:\n{out}");
        for omitted in [
            "Settled:",
            "Trace:",
            "Verdict:",
            "Landed commit:",
            "Preservation ref:",
            "Worktree:",
            "Worktree removed:",
        ] {
            assert!(!out.contains(omitted), "'{omitted}' must be absent from:\n{out}");
        }
        assert!(!out.contains("false"), "no optional may render as 'false':\n{out}");
        assert!(!out.contains("Depends on:"), "no dependencies, no line:\n{out}");
        assert!(!out.contains("Not before:"), "no not_before, no line:\n{out}");
        for line in out.lines() {
            assert!(!line.ends_with(':'), "line '{line}' rendered a label with no value");
        }
    }

    #[test]
    fn detail_and_json_carry_a_queued_items_reason_dependencies_and_not_before() {
        let mut queued = item("wi_queued", "queued");
        queued.started_at = None;
        queued.reason = "waits on wi_dep".to_string();
        queued.depends_on = vec!["wi_dep".to_string(), "wi_other".to_string()];
        queued.not_before = Some("2026-10-11T09:00:00+00:00".to_string());

        let out = item_detail(&queued);
        assert!(out.contains("Reason:           waits on wi_dep"), "got:\n{out}");
        assert!(out.contains("Depends on:       wi_dep, wi_other"), "got:\n{out}");
        assert!(out.contains("Not before:       2026-10-11T09:00:00+00:00"), "got:\n{out}");

        let row = queue_overview(&[queued.clone()], &[]);
        assert!(row.contains("waits on wi_dep"), "the row carries the reason:\n{row}");

        let parsed: serde_json::Value =
            serde_json::from_str(&items_json(&[queued], &[])).expect("items_json must parse");
        assert_eq!(parsed["items"][0]["reason"], "waits on wi_dep");
        assert_eq!(parsed["items"][0]["depends_on"], serde_json::json!(["wi_dep", "wi_other"]));
        assert_eq!(parsed["items"][0]["not_before"], "2026-10-11T09:00:00+00:00");
    }

    #[test]
    fn detail_renders_every_recorded_settlement_field() {
        let mut settled = item("wi_preserved", "preserved");
        settled.trace_id = Some("a".repeat(32));
        settled.verdict = Some("remainder".to_string());
        settled.landed_commit = Some("deadbeef".to_string());
        settled.preservation_ref = Some("foundry/wip".to_string());
        settled.worktree = Some("/tmp/wt".to_string());
        settled.worktree_removed = Some(true);

        let out = item_detail(&settled);
        for field in [
            "Verdict:          remainder",
            "Landed commit:    deadbeef",
            "Preservation ref: foundry/wip",
            "Worktree:         /tmp/wt",
            "Worktree removed: yes",
        ] {
            assert!(out.contains(field), "'{field}' missing from:\n{out}");
        }
        assert!(out.contains(&format!("Trace:            {}", "a".repeat(32))), "got:\n{out}");
    }

    #[test]
    fn detail_prints_a_recorded_false_worktree_removed_as_no() {
        let mut settled = item("wi_landed", "landed");
        settled.worktree = Some("/tmp/wt".to_string());
        settled.worktree_removed = Some(false);

        let out = item_detail(&settled);
        assert!(out.contains("Worktree removed: no"), "got:\n{out}");
        assert!(!out.contains("false"), "a recorded false must read as 'no':\n{out}");
    }

    // ── JSON rendering ────────────────────────────────────────────────────────

    #[test]
    fn items_json_round_trips_ids_and_states_in_the_fetched_order() {
        let items = every_state();
        let parsed: serde_json::Value =
            serde_json::from_str(&items_json(&items, &[])).expect("items_json must parse");
        let array = parsed["items"].as_array().expect("an array");

        assert_eq!(array.len(), items.len());
        for (rendered, source) in array.iter().zip(&items) {
            assert_eq!(rendered["id"], serde_json::json!(source.id));
            assert_eq!(rendered["state"], serde_json::json!(source.state));
            assert_eq!(rendered["project"], serde_json::json!(source.project));
        }
    }

    #[test]
    fn items_json_is_not_capped_or_grouped() {
        let items: Vec<WorkItem> =
            (0..25).map(|n| item(&format!("wi_t{n:02}"), "landed")).collect();
        let parsed: serde_json::Value =
            serde_json::from_str(&items_json(&items, &[])).expect("parse");
        assert_eq!(parsed["items"].as_array().expect("array").len(), 25);
    }

    #[test]
    fn json_omits_absent_optionals_rather_than_emitting_empty_or_false() {
        let mut running = item("wi_running", "running");
        running.started_at = None;
        let parsed: serde_json::Value = serde_json::from_str(&item_with_events_json(&running, &[]))
            .expect("item_with_events_json must parse");
        let object = parsed.as_object().expect("an object");

        for absent in [
            "started_at",
            "settled_at",
            "trace_id",
            "verdict",
            "landed_commit",
            "preservation_ref",
            "worktree",
            "worktree_removed",
            "depends_on",
            "not_before",
            "continues",
        ] {
            assert!(!object.contains_key(absent), "'{absent}' must be absent from {parsed}");
        }
    }

    #[test]
    fn json_keeps_a_recorded_false_worktree_removed() {
        let mut settled = item("wi_landed", "landed");
        settled.worktree = Some("/tmp/wt".to_string());
        settled.worktree_removed = Some(false);
        let parsed: serde_json::Value =
            serde_json::from_str(&item_with_events_json(&settled, &[])).expect("parse");
        assert_eq!(parsed["worktree_removed"], serde_json::json!(false));
    }

    #[test]
    fn open_json_carries_only_the_open_ids() {
        let parsed: serde_json::Value =
            serde_json::from_str(&open_json(&every_state(), &[])).expect("open_json must parse");
        let found: Vec<&str> = parsed["items"]
            .as_array()
            .expect("array")
            .iter()
            .map(|item| item["id"].as_str().expect("id is a string"))
            .collect();
        assert_eq!(found, vec!["wi_preserved", "wi_needs", "wi_failed"]);
    }

    #[test]
    fn every_json_document_ends_with_exactly_one_newline() {
        for rendered in [
            items_json(&every_state(), &[]),
            open_json(&every_state(), &[]),
            item_with_events_json(&item("wi_one", "running"), &[]),
        ] {
            assert!(rendered.ends_with('\n'), "must end with a newline: {rendered}");
            assert!(!rendered.ends_with("\n\n"), "must not end with a blank line");
        }
    }

    // ── operator origin ───────────────────────────────────────────────────────

    #[test]
    fn show_json_emits_the_origin_exactly_as_stored() {
        let mut stored = item("wi_1", "running");
        stored.origin = "foundry task (host workbench: asked by Stacey)".to_string();

        let parsed: serde_json::Value =
            serde_json::from_str(&item_with_events_json(&stored, &[])).expect("valid JSON");

        assert_eq!(parsed["origin"], "foundry task (host workbench: asked by Stacey)");
    }

    #[test]
    fn item_detail_prints_the_origin_exactly_as_stored() {
        let mut stored = item("wi_1", "running");
        stored.origin = "campaign tidy-cli cycle 4 (host workbench: by hand)".to_string();

        assert!(
            item_detail(&stored).contains("campaign tidy-cli cycle 4 (host workbench: by hand)")
        );
    }

    // ── typed source ──────────────────────────────────────────────────────────

    fn wire_source(kind: &str, reference: &str, cycle: Option<u64>) -> crate::proto::WorkSource {
        crate::proto::WorkSource {
            kind: kind.to_string(),
            r#ref: reference.to_string(),
            cycle,
        }
    }

    #[test]
    fn a_row_shows_the_recorded_source_and_a_dash_when_none_was_recorded() {
        let mut cycle = item("wi_cycle", "running");
        cycle.source = Some(wire_source("campaign", "tidy-cli", Some(3)));
        let unsourced = item("wi_old", "running");
        let out = queue_overview(&[cycle, unsourced], &[]);
        let cycle_line = out.lines().find(|line| line.contains("wi_cycle")).expect("row");
        assert!(cycle_line.contains("campaign:tidy-cli cycle 3"), "got: {cycle_line}");
        let old_line = out.lines().find(|line| line.contains("wi_old")).expect("row");
        assert!(old_line.contains("  -  "), "an unrecorded source reads as a dash: {old_line}");
    }

    #[test]
    fn detail_prints_a_source_line_only_when_one_was_recorded() {
        let mut nightly = item("wi_nightly", "running");
        nightly.source = Some(wire_source("sentinel", "nightly-maintenance", None));
        let out = item_detail(&nightly);
        assert!(out.contains("Source:           sentinel:nightly-maintenance"), "got:\n{out}");

        let out = item_detail(&item("wi_old", "running"));
        assert!(!out.contains("Source:"), "no recorded source, no line:\n{out}");
    }

    #[test]
    fn a_kind_this_build_does_not_know_is_shown_as_sent() {
        let mut strange = item("wi_strange", "running");
        strange.source = Some(wire_source("dashboard", "kiosk", None));
        assert!(item_detail(&strange).contains("Source:           dashboard:kiosk"));
    }

    #[test]
    fn json_carries_the_source_with_the_ledgers_keys_and_omits_it_when_none() {
        let mut cycle = item("wi_cycle", "running");
        cycle.source = Some(wire_source("campaign", "tidy-cli", Some(3)));
        let parsed: serde_json::Value =
            serde_json::from_str(&item_with_events_json(&cycle, &[])).expect("parses");
        assert_eq!(
            parsed["source"],
            serde_json::json!({"kind": "campaign", "ref": "tidy-cli", "cycle": 3})
        );

        let mut host = item("wi_task", "running");
        host.source = Some(wire_source("operator", "workbench", None));
        let listed: serde_json::Value =
            serde_json::from_str(&items_json(&[host], &[])).expect("parses");
        assert_eq!(
            listed["items"][0]["source"],
            serde_json::json!({"kind": "operator", "ref": "workbench"})
        );

        let old: serde_json::Value =
            serde_json::from_str(&item_with_events_json(&item("wi_old", "running"), &[]))
                .expect("parses");
        assert!(old.get("source").is_none(), "no recorded source, no key: {old}");
    }

    // ── item events ───────────────────────────────────────────────────────────

    fn event(id: &str, event_type: &str, state: &str, second: u32) -> WorkItemEvent {
        WorkItemEvent {
            id: id.to_string(),
            event_type: event_type.to_string(),
            occurred_at: format!("2026-09-30T01:00:{second:02}+00:00"),
            state: state.to_string(),
            reason: format!("{state} because"),
            trace_id: Some("b".repeat(32)),
            disposal: None,
        }
    }

    #[test]
    fn an_event_that_records_disposal_names_it_on_a_second_line() {
        let mut disposed = event("evt_4", "work_item_disposed", "cancelled", 4);
        disposed.disposal =
            Some("removed worktree /w/p/abc, origin refs/heads/foundry-task/p-abc".into());
        let line = event_line(&disposed);
        let lines: Vec<&str> = line.lines().collect();
        assert_eq!(lines.len(), 2, "{line}");
        assert!(lines[0].contains("work_item_disposed"));
        assert_eq!(
            lines[1].trim(),
            "removed worktree /w/p/abc, origin refs/heads/foundry-task/p-abc"
        );
        assert_eq!(
            event_line(&event("evt_1", "work_item_settled", "landed", 1)).lines().count(),
            1
        );
    }

    fn three_events() -> Vec<WorkItemEvent> {
        vec![
            event("evt_1", "work_item_submitted", "submitted", 1),
            event("evt_2", "work_item_started", "running", 2),
            event("evt_3", "work_item_settled", "landed", 3),
        ]
    }

    #[test]
    fn an_event_line_carries_time_type_state_id_and_reason() {
        assert_eq!(
            event_line(&event("evt_1", "work_item_settled", "landed", 3)),
            "  2026-09-30T01:00:03+00:00  work_item_settled    landed          evt_1  landed because"
        );
    }

    #[test]
    fn the_events_section_prints_one_line_per_event_in_the_order_given() {
        let out = events_section(&three_events());
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 4, "heading plus three events:\n{out}");
        assert_eq!(lines[0], EVENTS_HEADING);
        for (line, id) in lines[1..].iter().zip(["evt_1", "evt_2", "evt_3"]) {
            assert!(line.contains(id), "'{id}' missing from '{line}'");
        }
        assert!(!out.contains(NO_EVENTS_LINE), "got:\n{out}");
    }

    #[test]
    fn an_item_with_no_events_says_so_explicitly() {
        assert_eq!(events_section(&[]), format!("{EVENTS_HEADING}\n{NO_EVENTS_LINE}\n"));
    }

    #[test]
    fn show_detail_is_the_record_then_a_blank_line_then_the_events() {
        let record = item("wi_landed", "landed");
        let out = item_with_events_detail(&record, &three_events());
        let expected = format!("{}\n{}", item_detail(&record), events_section(&three_events()));
        assert_eq!(out, expected);
    }

    #[test]
    fn show_json_keeps_every_record_key_unchanged_and_adds_events() {
        let mut record = item("wi_landed", "landed");
        record.worktree = Some("/tmp/wt".to_string());
        record.worktree_removed = Some(false);
        let listed: serde_json::Value =
            serde_json::from_str(&items_json(std::slice::from_ref(&record), &[])).expect("parses");
        let without = &listed["items"][0];
        let with: serde_json::Value =
            serde_json::from_str(&item_with_events_json(&record, &three_events()))
                .expect("item_with_events_json parses");

        let with_object = with.as_object().expect("object");
        for (key, value) in without.as_object().expect("object") {
            assert_eq!(with_object.get(key), Some(value), "key '{key}' changed");
        }
        assert_eq!(with_object.len(), without.as_object().expect("object").len() + 1);

        let events = with["events"].as_array().expect("events array");
        let ids: Vec<&str> = events.iter().map(|e| e["id"].as_str().expect("id")).collect();
        assert_eq!(ids, vec!["evt_1", "evt_2", "evt_3"]);
        assert_eq!(events[2]["event_type"], serde_json::json!("work_item_settled"));
        assert_eq!(events[2]["state"], serde_json::json!("landed"));
        assert_eq!(events[2]["trace_id"], serde_json::json!("b".repeat(32)));
    }

    #[test]
    fn show_json_of_an_item_with_no_events_carries_an_empty_array() {
        let parsed: serde_json::Value =
            serde_json::from_str(&item_with_events_json(&item("wi_one", "running"), &[]))
                .expect("parses");
        assert_eq!(parsed["events"], serde_json::json!([]));
    }
    #[test]
    fn resume_link_is_visible_in_human_and_json_reads() {
        let mut child = item("wi_child", "preserved");
        child.resumes = Some("wi_parent".to_string());
        assert!(item_detail(&child).contains("wi_parent"));
        assert!(queue_overview(&[child.clone()], &[]).contains("resumes wi_parent"));
        assert!(open_only(&[child.clone()], &[]).contains("resumes wi_parent"));
        let json: serde_json::Value = serde_json::from_str(&items_json(&[child], &[])).unwrap();
        assert_eq!(json["items"][0]["resumes"], "wi_parent");
        let legacy: serde_json::Value =
            serde_json::from_str(&items_json(&[item("wi_old", "landed")], &[])).unwrap();
        assert!(legacy["items"][0].get("resumes").is_none());
    }

    #[test]
    fn continuation_lineage_is_visible_in_human_and_json_reads() {
        let mut follow_up = item("wi_follow_up", "running");
        follow_up.continues = vec!["wi_a".to_string(), "wi_b".to_string()];
        assert!(item_detail(&follow_up).contains("Continues:        wi_a, wi_b"));
        assert!(queue_overview(&[follow_up.clone()], &[]).contains("(continues wi_a, wi_b)"));
        let json: serde_json::Value = serde_json::from_str(&items_json(&[follow_up], &[])).unwrap();
        assert_eq!(json["items"][0]["continues"], serde_json::json!(["wi_a", "wi_b"]));
        let legacy: serde_json::Value =
            serde_json::from_str(&items_json(&[item("wi_old", "landed")], &[])).unwrap();
        assert!(legacy["items"][0].get("continues").is_none());
    }

    /// An open follow-up of the landed `wi_parent`, as the daemon sends it.
    fn follow_up_item(commit: Option<&str>) -> WorkItem {
        let mut item = item("wi_follow", "needs_decision");
        item.kind = "follow_up".to_string();
        item.origin = "follow-up of wi_parent".to_string();
        item.reason = "remainder of wi_parent: 2 gap(s): Document the flag.".to_string();
        item.started_at = None;
        item.follow_up = Some(crate::proto::WorkItemFollowUp {
            of: "wi_parent".to_string(),
            commit: commit.map(str::to_string),
            obligation: "remainder".to_string(),
            gaps: vec![
                "Document the flag.".to_string(),
                "Cover it with a test.".to_string(),
            ],
            ..crate::proto::WorkItemFollowUp::default()
        });
        item
    }

    #[test]
    fn show_prints_what_a_follow_up_follows_and_each_gap_on_its_own_line() {
        let detail = item_detail(&follow_up_item(Some("landedcommit")));

        assert!(detail.contains("Kind:             follow_up\n"), "{detail}");
        assert!(
            detail.contains(
                "Follows up:       wi_parent (landed as landedcommit)\n\
                 Obligation:       remainder\n\
                 Gaps:             - Document the flag.\n\
                 \x20                 - Cover it with a test.\n"
            ),
            "{detail}"
        );
        let without_commit = item_detail(&follow_up_item(None));
        assert!(without_commit.contains("Follows up:       wi_parent\n"), "{without_commit}");
        assert!(!item_detail(&item("wi_task", "landed")).contains("Follows up:"));
    }

    #[test]
    fn show_json_carries_the_follow_up_with_the_ledgers_keys_and_omits_it_when_none() {
        let json: serde_json::Value = serde_json::from_str(&item_with_events_json(
            &follow_up_item(Some("landedcommit")),
            &[],
        ))
        .unwrap();
        assert_eq!(json["kind"], "follow_up");
        assert_eq!(
            json["follow_up"],
            serde_json::json!({"of": "wi_parent", "commit": "landedcommit",
                "obligation": "remainder",
                "gaps": ["Document the flag.", "Cover it with a test."]})
        );
        let without_commit: serde_json::Value =
            serde_json::from_str(&items_json(&[follow_up_item(None)], &[])).unwrap();
        assert!(without_commit["items"][0]["follow_up"].get("commit").is_none());
        let task: serde_json::Value =
            serde_json::from_str(&items_json(&[item("wi_task", "landed")], &[])).unwrap();
        assert!(task["items"][0].get("follow_up").is_none());
    }

    #[test]
    fn an_open_follow_up_reads_as_one_open_row_naming_its_kind_and_reason() {
        let follow_up = follow_up_item(Some("landedcommit"));
        let open = open_only(std::slice::from_ref(&follow_up), &[]);

        let row = open.lines().find(|line| line.contains("wi_follow")).expect("an open row");
        assert!(row.contains("follow_up"), "{row}");
        assert!(row.contains("needs_decision"), "{row}");
        assert!(row.ends_with("remainder of wi_parent: 2 gap(s): Document the flag."), "{row}");
        let groups = group(std::slice::from_ref(&follow_up));
        assert_eq!(ids(&groups.open), vec!["wi_follow"]);
        assert!(queue_overview(&[follow_up], &[]).contains(row));
    }

    /// An open red-CI follow-up of the landed `wi_parent`, as the daemon sends it.
    fn trunk_ci_follow_up() -> WorkItem {
        let mut item = item("wi_red", "failed");
        item.kind = "follow_up".to_string();
        item.origin = "follow-up of wi_parent".to_string();
        item.reason = "trunk CI red at abcdef0 after wi_parent: test (macos), lint".to_string();
        item.started_at = None;
        item.follow_up = Some(crate::proto::WorkItemFollowUp {
            of: "wi_parent".to_string(),
            commit: Some("abcdef0123".to_string()),
            obligation: "trunk_ci".to_string(),
            failing_jobs: vec!["test (macos)".to_string(), "lint".to_string()],
            log_tail: Some("error: failed\n  at src/lib.rs:9".to_string()),
            run_url: Some("https://ci/run/9".to_string()),
            ..crate::proto::WorkItemFollowUp::default()
        });
        item
    }

    /// The landed `wi_parent` whose CI watch went red.
    fn watched_item() -> WorkItem {
        let mut item = item("wi_parent", "landed");
        item.ci = Some(crate::proto::WorkItemTrunkCi {
            state: "failed".to_string(),
            commit: "abcdef0123".to_string(),
            branch: "main".to_string(),
            repo: "o/r".to_string(),
            run_url: Some("https://ci/run/9".to_string()),
            failing_jobs: vec!["lint".to_string()],
            follow_up: Some("wi_red".to_string()),
            requested_at: "2026-10-20T12:00:00+00:00".to_string(),
            concluded_at: Some("2026-10-20T12:09:00+00:00".to_string()),
            ..crate::proto::WorkItemTrunkCi::default()
        });
        item
    }

    #[test]
    fn show_prints_a_watched_items_trunk_ci_and_nothing_for_an_unwatched_one() {
        let detail = item_detail(&watched_item());
        assert!(
            detail.contains(
                "Trunk CI:         failed at abcdef0123 on main https://ci/run/9\n\
                 CI follow-up:     wi_red\n"
            ),
            "{detail}"
        );
        assert!(!detail.contains("CI detail:"), "an absent detail prints nothing: {detail}");
        assert!(!item_detail(&item("wi_task", "landed")).contains("Trunk CI:"));
    }

    #[test]
    fn show_prints_a_red_ci_follow_ups_jobs_one_per_line_and_its_log_tail_indented() {
        let detail = item_detail(&trunk_ci_follow_up());
        assert!(
            detail.contains(
                "Obligation:       trunk_ci\n\
                 Red run:          https://ci/run/9\n\
                 Failing jobs:     - test (macos)\n\
                 \x20                 - lint\n\
                 Log tail:\n\
                 \x20   error: failed\n\
                 \x20     at src/lib.rs:9\n"
            ),
            "{detail}"
        );
        assert!(!detail.contains("Gaps:"), "{detail}");
    }

    #[test]
    fn json_carries_the_trunk_ci_watch_and_the_red_follow_up_and_omits_them_when_unset() {
        let json: serde_json::Value =
            serde_json::from_str(&items_json(&[watched_item(), trunk_ci_follow_up()], &[]))
                .unwrap();
        assert_eq!(
            json["items"][0]["ci"],
            serde_json::json!({"repo": "o/r", "branch": "main", "commit": "abcdef0123",
                "state": "failed", "requested_at": "2026-10-20T12:00:00+00:00",
                "concluded_at": "2026-10-20T12:09:00+00:00", "run_url": "https://ci/run/9",
                "failing_jobs": ["lint"], "follow_up": "wi_red"})
        );
        assert_eq!(
            json["items"][1]["follow_up"],
            serde_json::json!({"of": "wi_parent", "commit": "abcdef0123",
                "obligation": "trunk_ci", "failing_jobs": ["test (macos)", "lint"],
                "log_tail": "error: failed\n  at src/lib.rs:9", "run_url": "https://ci/run/9"})
        );
        let plain: serde_json::Value =
            serde_json::from_str(&items_json(&[item("wi_task", "landed")], &[])).unwrap();
        assert!(plain["items"][0].get("ci").is_none());
    }

    #[test]
    fn a_red_ci_follow_up_reads_as_one_open_failed_row() {
        let follow_up = trunk_ci_follow_up();
        let open = open_only(std::slice::from_ref(&follow_up), &[]);
        let row = open.lines().find(|line| line.contains("wi_red")).expect("an open row");
        assert!(row.contains("follow_up"), "{row}");
        assert!(row.contains("failed"), "{row}");
        assert!(
            row.ends_with("trunk CI red at abcdef0 after wi_parent: test (macos), lint"),
            "{row}"
        );
    }

    // ── escalated campaigns ───────────────────────────────────────────────────

    fn escalated_campaign(name: &str, reason: Option<&str>) -> Campaign {
        Campaign {
            recovery: None,
            initiative: None,
            providers: None,
            name: name.to_string(),
            project: "mojentic-ex".to_string(),
            mission: "recover".to_string(),
            status: "escalated".to_string(),
            cycles_completed: 6,
            cycles_landed: 6,
            max_cycles: 6,
            authorized_by: "stacey".to_string(),
            agent_provider: String::new(),
            last_run_event_id: String::new(),
            open_escalation: reason.map(|reason| crate::proto::CampaignEscalation {
                reason: reason.to_string(),
                escalated_at: "2026-10-11T03:12:40+00:00".to_string(),
                cycles_completed: 6,
                cycles_landed: 6,
                question: None,
                choices: vec![],
                from_event_log: true,
            }),
        }
    }

    /// Production on 2026-10-11: a campaign escalated after its last cycle
    /// landed has no open ledger item, and `queue open` must still show it.
    #[test]
    fn open_lists_an_escalated_campaign_with_no_ledger_item_its_reason_and_next_command() {
        let campaign =
            escalated_campaign("mojentic-ex-v2", Some("campaign cycle budget exhausted (6)"));
        for out in [
            open_only(&[], std::slice::from_ref(&campaign)),
            queue_overview(&every_state(), std::slice::from_ref(&campaign)),
        ] {
            let open = &out[out.find(stopped::STOPPED_HEADING).expect("open heading")..];
            let open = &open[..open.find("\n\n").expect("section end")];
            assert!(!open.contains("(none)"), "{out}");
            let row = open
                .lines()
                .find(|line| line.trim_start().starts_with("campaign  mojentic-ex-v2"))
                .unwrap_or_else(|| panic!("no campaign row under the open heading:\n{out}"));
            for field in [
                "mojentic-ex",
                "escalated",
                "2026-10-11T03:12:40+00:00",
                "campaign cycle budget exhausted (6)",
            ] {
                assert!(row.contains(field), "row '{row}' should carry '{field}'");
            }
            assert!(
                open.contains(
                    "next: foundry campaign show mojentic-ex-v2 (decide, resume, edit, complete, cancel)"
                ),
                "{out}"
            );
        }
    }

    #[test]
    fn an_escalated_campaign_names_its_open_cycle_and_the_item_stays_listed() {
        let mut cycle = item("wi_cycle", "preserved");
        cycle.source = Some(wire_source("campaign", "mojentic-sw", Some(4)));
        let out = open_only(
            &[cycle],
            &[escalated_campaign(
                "mojentic-sw",
                Some("owner decision required"),
            )],
        );
        assert!(
            out.lines().any(|line| line.contains("wi_cycle") && line.contains("preserved")),
            "{out}"
        );
        assert!(out.contains("owner decision required (open cycle wi_cycle)"), "{out}");
    }

    #[test]
    fn an_escalated_campaign_with_no_recorded_reason_says_so() {
        let out = open_only(&[], &[escalated_campaign("silent", None)]);
        assert!(out.contains(UNRECORDED_ESCALATION), "{out}");
        assert!(open_only(&[], &[]).contains("  (none)"));
    }

    #[test]
    fn list_json_puts_escalated_campaigns_beside_the_items_not_among_them() {
        let mut cycle = item("wi_cycle", "preserved");
        cycle.source = Some(wire_source("campaign", "mojentic-sw", Some(4)));
        let campaigns = [
            escalated_campaign("mojentic-sw", Some("owner decision required")),
            escalated_campaign("mojentic-ex-v2", None),
        ];
        for rendered in [
            open_json(&[cycle.clone()], &campaigns),
            items_json(&[cycle.clone()], &campaigns),
        ] {
            let parsed: serde_json::Value = serde_json::from_str(&rendered).expect("parses");
            assert_eq!(parsed["items"].as_array().expect("items").len(), 1);
            assert_eq!(parsed["items"][0]["id"], "wi_cycle");
            let rows = parsed["escalated_campaigns"].as_array().expect("escalated_campaigns");
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["name"], "mojentic-sw");
            assert_eq!(rows[0]["status"], "escalated");
            assert_eq!(rows[0]["open_escalation"]["reason"], "owner decision required");
            assert_eq!(rows[0]["open_cycles"], serde_json::json!(["wi_cycle"]));
            assert_eq!(rows[0]["owner_options"][0]["control"], "decide");
            assert!(rows[1].get("open_escalation").is_none(), "unknown reason, no key");
            assert!(rows[1].get("open_cycles").is_none(), "no open cycle, no key");
        }
        let empty: serde_json::Value = serde_json::from_str(&open_json(&[], &[])).expect("parses");
        assert_eq!(
            empty,
            serde_json::json!({
                "items": [],
                "escalated_campaigns": [],
                "escalated_initiatives": [],
                "decisions": [],
                "decisions_unavailable": "not read with --offline",
            })
        );
    }

    #[test]
    fn json_carries_who_holds_an_item_and_the_questions_that_wait() {
        let mut stopped = item("wi_failed", "failed");
        stopped.care = Some(crate::proto::WorkItemCare {
            holder: "owner".to_string(),
            next_step: "Answer this question: Again?".to_string(),
            investigation_id: "ex1".to_string(),
        });
        let record = |id: &str, state: &str| ExecutiveInvestigation {
            id: id.to_string(),
            state: state.to_string(),
            question: Some(crate::proto::ExecutiveQuestion {
                text: "Again?".to_string(),
                options: vec![crate::proto::ExecutiveOption {
                    id: "repeat".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let records = [record("ex1", "needs_attention"), record("ex2", "waiting")];
        let items = [stopped, item("wi_running", "running")];
        let mut queue = offline(&items, &[]);
        queue.decisions = Decisions::Known(&records);
        let parsed: serde_json::Value =
            serde_json::from_str(&super::items_json(&queue)).expect("parses");
        assert_eq!(
            parsed["items"][0]["care"],
            serde_json::json!({
                "holder": "owner",
                "next_step": "Answer this question: Again?",
                "investigation_id": "ex1",
            })
        );
        assert!(parsed["items"][1].get("care").is_none(), "{parsed}");
        assert_eq!(parsed["decisions"].as_array().unwrap().len(), 1, "{parsed}");
        assert_eq!(parsed["decisions"][0]["id"], "ex1");
        assert_eq!(parsed["decisions"][0]["question"]["options"][0]["id"], "repeat");
        assert!(parsed.get("decisions_unavailable").is_none(), "{parsed}");
    }

    #[test]
    fn show_says_who_holds_a_stopped_item_in_full() {
        let mut stopped = item("wi_failed", "failed");
        stopped.care = Some(crate::proto::WorkItemCare {
            holder: "foundry".to_string(),
            next_step: "The next nightly run repairs this first.".to_string(),
            investigation_id: String::new(),
        });
        let out = item_detail(&stopped);
        assert!(
            out.contains(
                "Held by:          Foundry\nNext step:        The next nightly run repairs this first.\n"
            ),
            "{out}"
        );
        assert!(!out.contains("Investigation:"), "{out}");
        assert!(!item_detail(&item("wi_old", "failed")).contains("Held by:"));
    }

    #[test]
    fn a_long_reason_is_shortened_in_a_row_and_whole_in_the_record() {
        let mut long = item("wi_long", "running");
        long.reason = "reason ".repeat(60).trim().to_string();
        assert!(!queue_overview(std::slice::from_ref(&long), &[]).contains(&long.reason));
        assert!(item_detail(&long).contains(&long.reason));
    }
}
