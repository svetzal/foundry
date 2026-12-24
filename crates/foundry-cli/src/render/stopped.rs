//! Stopped work in the `foundry queue` views, by who has the next move.
//!
//! The daemon says who settles each stopped item ([`WorkItemCare`]) and which
//! questions Foundry asks. These functions sort the rows into "Needs you",
//! "Foundry is on it" and "Kept", and name one thing once: work behind a
//! question shows as that question. Work nobody accounts for, because the
//! files were read directly or the daemon is older, goes under a plain
//! "Stopped" heading that claims nothing.
//!
//! [`WorkItemCare`]: crate::proto::WorkItemCare

use std::collections::BTreeSet;
use std::fmt::Write as _;

use foundry_sdk::time::UtcDateTime;
use foundry_sdk::work_item::WorkItemState;
use foundry_sdk::work_source::WorkSourceKind;

use super::queue::{Group, UNRECORDED_ESCALATION, campaign_next_line, group_of, neutral_section};
use crate::proto::{Campaign, ExecutiveInvestigation, Initiative, WorkItem};

/// Heading for what waits for the owner.
pub const NEEDS_YOU_HEADING: &str = "Needs you";
/// Heading for the stopped work Foundry settles.
pub const FOUNDRY_HEADING: &str = "Foundry is on it";
/// Heading for work the owner stopped and kept.
pub const KEPT_HEADING: &str = "Kept";
/// Heading for stopped work nobody accounts for.
pub const STOPPED_HEADING: &str = "Stopped";

/// What the command knows of Foundry's own decisions and questions.
#[derive(Debug, Clone, Copy)]
pub enum Decisions<'a> {
    /// The files were read directly, so nobody was asked.
    Offline,
    /// The daemon did not answer, and why.
    Unavailable(&'a str),
    /// What the daemon reported.
    Known(&'a [ExecutiveInvestigation]),
}

/// Everything one `foundry queue` list renders.
#[derive(Debug, Clone, Copy)]
pub struct Queue<'a> {
    /// The ledger items, in the daemon's order.
    pub items: &'a [WorkItem],
    /// The escalated campaigns.
    pub campaigns: &'a [Campaign],
    /// The escalated initiatives.
    pub initiatives: &'a [Initiative],
    /// Foundry's decisions and questions.
    pub decisions: Decisions<'a>,
    /// The time ages are counted to.
    pub now: UtcDateTime,
}

/// Whether `item` is work of `initiative`, itself or through a member campaign.
#[must_use]
pub fn is_work_of(initiative: &Initiative, item: &WorkItem) -> bool {
    item.source.as_ref().is_some_and(|source| {
        (source.kind == WorkSourceKind::Initiative.tag() && source.r#ref == initiative.name)
            || (source.kind == WorkSourceKind::Campaign.tag()
                && initiative.members.iter().any(|member| member.name == source.r#ref))
    })
}

fn is_cycle_of(name: &str, item: &WorkItem) -> bool {
    item.source
        .as_ref()
        .is_some_and(|source| source.kind == WorkSourceKind::Campaign.tag() && source.r#ref == name)
}

/// The questions that wait for the owner, in the daemon's order.
pub fn questions(
    records: &[ExecutiveInvestigation],
) -> impl Iterator<Item = &ExecutiveInvestigation> {
    records.iter().filter(|record| is_asking(record))
}

/// Whether `record` waits for the owner's answer.
#[must_use]
pub fn is_asking(record: &ExecutiveInvestigation) -> bool {
    record.state == "needs_attention"
}

/// Whether one of `records` asks the owner about `initiative`. Its answer goes
/// to the initiative, so it stands for the initiative's own question.
fn asks_for(records: &[ExecutiveInvestigation], initiative: &Initiative) -> bool {
    questions(records)
        .any(|record| record.authority == "initiative" && record.target_id == initiative.name)
}

/// Whether Foundry is working on `record` now.
fn is_underway(record: &ExecutiveInvestigation) -> bool {
    matches!(record.state.as_str(), "queued" | "investigating" | "waiting")
}

/// One thing that stopped: what it is, then one line saying what comes next.
struct Row {
    project: String,
    age: String,
    what: String,
    detail: Vec<String>,
}

/// The rows of each section.
#[derive(Default)]
struct Board<'a> {
    needs_you: Vec<Row>,
    foundry: Vec<Row>,
    kept: Vec<Row>,
    /// Nobody said who holds these.
    unclaimed: Vec<&'a WorkItem>,
    unclaimed_campaigns: Vec<&'a Campaign>,
}

/// The first line of `text` on one line, cut at a word when it is longer than
/// `limit` characters.
#[must_use]
pub fn shorten(text: &str, limit: usize) -> String {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        return line;
    }
    let kept: String = line.chars().take(limit.saturating_sub(3)).collect();
    let kept = kept.rsplit_once(' ').map_or(kept.as_str(), |(head, _)| head);
    format!("{}...", kept.trim_end_matches([',', ';', ':', '.']))
}

/// How long ago `stamp` was, in its largest whole unit.
fn age(stamp: Option<&str>, now: UtcDateTime) -> String {
    let Some(at) = stamp.and_then(|stamp| UtcDateTime::parse_from_rfc3339(stamp).ok()) else {
        return "-".to_string();
    };
    let minutes = (now.timestamp() - at.timestamp()).max(0) / 60;
    match minutes {
        0..60 => format!("{minutes}m"),
        60..1440 => format!("{}h", minutes / 60),
        _ => format!("{}d", minutes / 1440),
    }
}

/// When a record reached the state it is in.
fn record_age(record: &ExecutiveInvestigation, now: UtcDateTime) -> String {
    age(record.updates.last().map(|update| update.at.as_str()), now)
}

fn item_age(item: &WorkItem, now: UtcDateTime) -> String {
    age(item.settled_at.as_deref(), now)
}

/// An item in a few words: its id, what stopped, and what it was for.
fn item_words(item: &WorkItem) -> String {
    format!(
        "{}  {} {}: {}",
        item.id,
        item.kind.replace('_', " "),
        item.state.replace('_', " "),
        shorten(&item.objective, 80)
    )
}

/// The commands that settle `item`: resume what can be resumed, or read it,
/// or close it.
#[must_use]
pub fn settle_commands(item: &WorkItem) -> String {
    let resumable = item.state == WorkItemState::Preserved.tag() || item.follow_up.is_some();
    let verb = if resumable { "resume" } else { "show" };
    format!(
        "next: foundry queue {verb} {0} | foundry queue close {0} --reason \"...\"",
        item.id
    )
}

/// `count` more things of the same kind, or nothing.
fn and_more(count: usize) -> String {
    if count == 0 {
        String::new()
    } else {
        format!(" (and {count} more)")
    }
}

fn question_row(record: &ExecutiveInvestigation, open: &[&WorkItem], queue: &Queue<'_>) -> Row {
    let asked = record
        .question
        .as_ref()
        .map(|question| question.text.as_str())
        .filter(|text| !text.trim().is_empty())
        .unwrap_or(&record.title);
    let item = open
        .iter()
        .find(|item| item.care.as_ref().is_some_and(|care| care.investigation_id == record.id))
        .or_else(|| open.iter().find(|item| item.id == record.work_item_id));
    let mut detail = answer_lines(record);
    if !record.campaign.is_empty() {
        detail.push(format!("more: foundry campaign show {}", record.campaign));
    } else if let Some(item) = item {
        detail.push(format!("more: foundry queue show {}", item.id));
    }
    let project = if record.project.is_empty() {
        "-"
    } else {
        &record.project
    };
    Row {
        project: project.to_string(),
        age: record_age(record, queue.now),
        what: shorten(asked, 160),
        detail,
    }
}

/// The options of the question `record` asks, then the command that answers it.
fn answer_lines(record: &ExecutiveInvestigation) -> Vec<String> {
    let options = record.question.as_ref().map_or(&[][..], |question| &question.options);
    let width = options.iter().map(|option| option.id.len()).max().unwrap_or(0);
    let mut lines: Vec<String> = options
        .iter()
        .map(|option| {
            let mark = if option.recommended {
                " (recommended)"
            } else {
                ""
            };
            format!("{:<width$}  {}{mark}", option.id, option.label)
        })
        .collect();
    let choice = if options.is_empty() {
        "--text \"...\"".to_string()
    } else {
        let recommended = options.iter().find(|option| option.recommended);
        let id = recommended.map_or("<option-id>", |option| option.id.as_str());
        format!("--option {id}")
    };
    lines.push(format!("next: foundry queue answer {} {choice}", record.id));
    lines
}

/// Confirmation of an answer: the question, the choice, and what follows.
///
/// `asked` is the record as it stood before the answer, and `receipt` as the
/// daemon returned it. Once an answer is recorded the question is gone from
/// the record, so sending it again names the record's title.
#[must_use]
pub fn answer_receipt(
    asked: &ExecutiveInvestigation,
    option: &str,
    receipt: &ExecutiveInvestigation,
) -> String {
    if !is_asking(asked) {
        return format!(
            "Already answered: {}\nNothing new was recorded. It is {} now.\n",
            shorten(&asked.title, 160),
            receipt.state.replace('_', " ")
        );
    }
    let question = asked.question.clone().unwrap_or_default();
    let text = if question.text.trim().is_empty() {
        &asked.title
    } else {
        &question.text
    };
    let mut out = format!("Answered: {}\n", shorten(text, 160));
    if let Some(chosen) = question.options.iter().find(|offered| offered.id == option) {
        let _ = writeln!(out, "{}: {}", chosen.label, chosen.effect);
    }
    out.push_str("Foundry carries your answer out on its next pass.\n");
    out
}

/// Whether `record` is work Foundry has under way that no item in `open` stands
/// for. A blocked or idle campaign can leave none.
fn stands_alone(record: &ExecutiveInvestigation, open: &[&WorkItem]) -> bool {
    record.origin == "standing"
        && record.campaign.is_empty()
        && is_underway(record)
        && !open.iter().any(|item| {
            item.id == record.work_item_id
                || item.care.as_ref().is_some_and(|care| care.investigation_id == record.id)
        })
}

/// The row of a record that [`stands_alone`].
fn record_row(record: &ExecutiveInvestigation, now: UtcDateTime) -> Row {
    let step = record.updates.last().map_or("", |update| update.detail.as_str());
    Row {
        project: record.project.clone(),
        age: record_age(record, now),
        what: shorten(&record.title, 160),
        detail: vec![shorten(step, 200)],
    }
}

fn initiative_row(initiative: &Initiative, now: UtcDateTime) -> Row {
    let questions = &initiative.open_questions;
    let what = match questions.first() {
        Some(first) => format!(
            "initiative {} asks: {}{}",
            initiative.name,
            shorten(&first.question, 160),
            and_more(questions.len() - 1)
        ),
        None => format!("initiative {} has stopped and asks nothing.", initiative.name),
    };
    let oldest = questions.iter().map(|question| question.opened_at.as_str()).min();
    Row {
        project: match initiative.projects.as_slice() {
            [] => "-".to_string(),
            [only] => only.clone(),
            [first, rest @ ..] => format!("{first} +{}", rest.len()),
        },
        age: age(oldest, now),
        what,
        detail: vec![format!("next: foundry initiative show {}", initiative.name)],
    }
}

fn campaign_row(campaign: &Campaign, detail: String, now: UtcDateTime) -> Row {
    let escalation = campaign.open_escalation.as_ref();
    let reason = escalation.map_or(UNRECORDED_ESCALATION, |open| open.reason.as_str());
    Row {
        project: campaign.project.clone(),
        age: age(escalation.map(|open| open.escalated_at.as_str()), now),
        what: format!("campaign {} stopped: {}", campaign.name, shorten(reason, 120)),
        detail: vec![detail],
    }
}

/// Put every stopped thing in exactly one section.
fn arrange<'a>(queue: &Queue<'a>) -> Board<'a> {
    let mut board = Board::default();
    let now = queue.now;
    let open: Vec<&WorkItem> =
        queue.items.iter().filter(|item| group_of(&item.state) == Group::Open).collect();
    let records = match queue.decisions {
        Decisions::Known(records) => records,
        Decisions::Unavailable(_) | Decisions::Offline => &[],
    };
    let asked: BTreeSet<&str> = questions(records).map(|record| record.id.as_str()).collect();
    board
        .needs_you
        .extend(questions(records).map(|record| question_row(record, &open, queue)));
    board.needs_you.extend(
        queue
            .initiatives
            .iter()
            .filter(|initiative| !asks_for(records, initiative))
            .map(|initiative| initiative_row(initiative, now)),
    );

    // The campaigns with a row of their own, and the decisions that row covers.
    let mut waiting_campaigns = BTreeSet::new();
    let mut decided_campaigns = BTreeSet::new();
    let mut told: BTreeSet<&str> = BTreeSet::new();
    for campaign in queue.campaigns {
        let name = campaign.name.as_str();
        if questions(records).any(|record| record.campaign == name) {
            waiting_campaigns.insert(name);
        } else if let Some(record) =
            records.iter().find(|record| record.campaign == name && is_underway(record))
        {
            decided_campaigns.insert(name);
            told.insert(&record.id);
            let step = record.updates.last().map_or("Foundry decides this.", |u| &u.detail);
            board.foundry.push(campaign_row(campaign, shorten(step, 160), now));
        } else if matches!(queue.decisions, Decisions::Known(_)) {
            waiting_campaigns.insert(name);
            board.needs_you.push(campaign_row(campaign, campaign_next_line(campaign), now));
        } else {
            board.unclaimed_campaigns.push(campaign);
        }
    }

    for item in &open {
        let Some(care) = &item.care else {
            board.unclaimed.push(item);
            continue;
        };
        let record = care.investigation_id.as_str();
        if asked.contains(record) {
            continue;
        }
        let row = |detail| Row {
            project: item.project.clone(),
            age: item_age(item, now),
            what: item_words(item),
            detail,
        };
        let step = shorten(&care.next_step, 200);
        match care.holder.as_str() {
            "owner" => {
                let listed = queue.initiatives.iter().any(|one| is_work_of(one, item))
                    || waiting_campaigns.iter().any(|name| is_cycle_of(name, item));
                if !listed {
                    let next = format!("next: foundry queue show {}", item.id);
                    board.needs_you.push(row(vec![step, next]));
                }
            }
            "foundry" => {
                let listed = decided_campaigns.iter().any(|name| is_cycle_of(name, item))
                    || (!record.is_empty() && !told.insert(record));
                if !listed {
                    let same = open.iter().filter(|other| {
                        !record.is_empty()
                            && other.care.as_ref().is_some_and(|care| {
                                care.holder == "foundry" && care.investigation_id == record
                            })
                    });
                    let mut row = row(vec![step]);
                    row.what.push_str(&and_more(same.count().saturating_sub(1)));
                    board.foundry.push(row);
                }
            }
            "kept" => board.kept.push(row(vec![settle_commands(item)])),
            _ => board.unclaimed.push(item),
        }
    }
    // A daemon that says nothing about its items cannot tell these from the rest.
    if board.unclaimed.is_empty() {
        board.foundry.extend(
            records
                .iter()
                .filter(|record| stands_alone(record, &open))
                .map(|record| record_row(record, now)),
        );
    }
    board
}

fn rows(out: &mut String, rows: &[Row]) {
    let project = rows.iter().map(|row| row.project.len()).max().unwrap_or(0);
    let age = rows.iter().map(|row| row.age.len()).max().unwrap_or(0);
    let indent = project + age + 6;
    for row in rows {
        let _ = writeln!(out, "  {:<project$}  {:>age$}  {}", row.project, row.age, row.what);
        for line in &row.detail {
            let _ = writeln!(out, "{:indent$}{line}", "");
        }
    }
}

/// Every stopped thing, each section followed by a blank line.
pub fn sections(out: &mut String, queue: &Queue<'_>) {
    if matches!(queue.decisions, Decisions::Offline) {
        let items: Vec<&WorkItem> = queue
            .items
            .iter()
            .filter(|item| group_of(&item.state) == Group::Open)
            .filter(|item| !queue.initiatives.iter().any(|one| is_work_of(one, item)))
            .collect();
        let campaigns: Vec<&Campaign> = queue.campaigns.iter().collect();
        neutral_section(out, STOPPED_HEADING, &items, &campaigns, queue.initiatives);
        return;
    }
    let board = arrange(queue);
    let unclaimed = !board.unclaimed.is_empty() || !board.unclaimed_campaigns.is_empty();

    let _ = writeln!(out, "{NEEDS_YOU_HEADING}");
    if let Decisions::Unavailable(why) = queue.decisions {
        let _ = writeln!(out, "  Could not read Foundry's questions: {}", shorten(why, 160));
    } else if board.needs_you.is_empty() {
        let nothing = if unclaimed {
            "Foundry has no question for you. See also the stopped work below."
        } else {
            "Nothing needs you."
        };
        let _ = writeln!(out, "  {nothing}");
    }
    rows(out, &board.needs_you);
    let _ = writeln!(out, "\n{FOUNDRY_HEADING}");
    if board.foundry.is_empty() {
        let _ = writeln!(out, "  (none)");
    }
    rows(out, &board.foundry);
    let _ = writeln!(out);
    if !board.kept.is_empty() {
        let _ = writeln!(out, "{KEPT_HEADING}");
        rows(out, &board.kept);
        let _ = writeln!(out);
    }
    if unclaimed {
        neutral_section(out, STOPPED_HEADING, &board.unclaimed, &board.unclaimed_campaigns, &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{
        CampaignEscalation, ExecutiveOption, ExecutiveQuestion, ExecutiveUpdate, InitiativeMember,
        InitiativeQuestion, WorkItemCare, WorkSource,
    };

    const NOW: &str = "2026-10-20T12:00:00+00:00";

    fn stopped(id: &str, state: &str, care: Option<(&str, &str, &str)>) -> WorkItem {
        WorkItem {
            id: id.into(),
            project: "alpha".into(),
            objective: "Fix the parser".into(),
            kind: "task".into(),
            state: state.into(),
            reason: "boom".into(),
            settled_at: Some("2026-10-20T09:30:00+00:00".into()),
            care: care.map(|(holder, step, investigation)| WorkItemCare {
                holder: holder.into(),
                next_step: step.into(),
                investigation_id: investigation.into(),
            }),
            ..WorkItem::default()
        }
    }

    fn from(mut item: WorkItem, kind: &str, name: &str) -> WorkItem {
        item.source = Some(WorkSource {
            kind: kind.into(),
            r#ref: name.into(),
            cycle: Some(1),
        });
        item
    }

    fn option(id: &str, recommended: bool) -> ExecutiveOption {
        ExecutiveOption {
            id: id.into(),
            label: format!("Do {id}"),
            effect: format!("Foundry does {id}."),
            recommended,
        }
    }

    fn record(id: &str, state: &str, campaign: &str, words: &str) -> ExecutiveInvestigation {
        ExecutiveInvestigation {
            id: id.into(),
            project: "alpha".into(),
            state: state.into(),
            campaign: campaign.into(),
            updates: vec![ExecutiveUpdate {
                at: "2026-10-18T11:00:00+00:00".into(),
                detail: words.into(),
            }],
            question: (state == "needs_attention").then(|| ExecutiveQuestion {
                text: words.into(),
                options: vec![option("repeat", false), option("close", true)],
                ..ExecutiveQuestion::default()
            }),
            ..ExecutiveInvestigation::default()
        }
    }

    fn campaign(name: &str) -> Campaign {
        Campaign {
            name: name.into(),
            project: "alpha".into(),
            status: "escalated".into(),
            open_escalation: Some(CampaignEscalation {
                reason: "two ways to go".into(),
                escalated_at: "2026-10-20T11:15:00+00:00".into(),
                ..CampaignEscalation::default()
            }),
            ..Campaign::default()
        }
    }

    fn initiative(name: &str, member: &str, asked: &[&str]) -> Initiative {
        Initiative {
            name: name.into(),
            projects: vec!["alpha".into(), "beta".into()],
            members: vec![InitiativeMember {
                name: member.into(),
                ..InitiativeMember::default()
            }],
            open_questions: asked
                .iter()
                .map(|question| InitiativeQuestion {
                    question: (*question).into(),
                    opened_at: "2026-10-20T11:58:00+00:00".into(),
                    ..InitiativeQuestion::default()
                })
                .collect(),
            ..Initiative::default()
        }
    }

    fn render(
        items: &[WorkItem],
        campaigns: &[Campaign],
        initiatives: &[Initiative],
        decisions: Decisions<'_>,
    ) -> String {
        let mut out = String::new();
        let queue = Queue {
            items,
            campaigns,
            initiatives,
            decisions,
            now: UtcDateTime::parse_from_rfc3339(NOW).unwrap(),
        };
        sections(&mut out, &queue);
        out
    }

    #[test]
    fn nothing_stopped_says_so_in_words() {
        assert_eq!(
            render(&[], &[], &[], Decisions::Known(&[])),
            "Needs you\n  Nothing needs you.\n\nFoundry is on it\n  (none)\n\n"
        );
    }

    #[test]
    fn a_question_is_one_row_and_its_items_are_not_listed_again() {
        let items = [
            stopped("wi_a", "preserved", Some(("owner", "Answer this question: Which?", "ex1"))),
            stopped("wi_b", "failed", Some(("owner", "Answer this question: Which?", "ex1"))),
        ];
        let records = [record(
            "ex1",
            "needs_attention",
            "",
            "Which parser do you want?",
        )];
        assert_eq!(
            render(&items, &[], &[], Decisions::Known(&records)),
            "Needs you\n  alpha  2d  Which parser do you want?\n             \
             repeat  Do repeat\n             \
             close   Do close (recommended)\n             \
             next: foundry queue answer ex1 --option close\n             \
             more: foundry queue show wi_a\n\n\
             Foundry is on it\n  (none)\n\n"
        );
    }

    #[test]
    fn the_answer_command_never_picks_an_option_foundry_does_not_recommend() {
        let mut asked = record("ex1", "needs_attention", "", "Which one?");
        let next = |record: &ExecutiveInvestigation| {
            let records = [record.clone()];
            let out = render(&[], &[], &[], Decisions::Known(&records));
            out.lines().find(|line| line.contains("next:")).unwrap().trim().to_string()
        };
        asked.question.as_mut().unwrap().options = vec![option("a", false), option("b", false)];
        assert_eq!(next(&asked), "next: foundry queue answer ex1 --option <option-id>");
        asked.question.as_mut().unwrap().options.clear();
        assert_eq!(next(&asked), "next: foundry queue answer ex1 --text \"...\"");
        asked.question = None;
        assert_eq!(next(&asked), "next: foundry queue answer ex1 --text \"...\"");
    }

    #[test]
    fn a_receipt_names_the_question_and_what_follows_or_that_it_was_known() {
        let asked = record("ex1", "needs_attention", "", "Which one?");
        let after = record("ex1", "queued", "", "Operator response: Do close.");
        assert_eq!(
            answer_receipt(&asked, "close", &after),
            "Answered: Which one?\nDo close: Foundry does close.\n\
             Foundry carries your answer out on its next pass.\n"
        );
        assert_eq!(
            answer_receipt(&asked, "", &after),
            "Answered: Which one?\nFoundry carries your answer out on its next pass.\n"
        );
        let mut done = record("ex1", "completed", "", "Closed as you asked.");
        done.title = "A release failed in alpha".into();
        assert_eq!(
            answer_receipt(&done, "close", &done),
            "Already answered: A release failed in alpha\n\
             Nothing new was recorded. It is completed now.\n"
        );
    }

    #[test]
    fn a_campaign_is_a_question_or_being_decided_or_the_owners_but_only_once() {
        let campaigns = [campaign("asks"), campaign("decided"), campaign("excluded")];
        let owner = Some(("owner", "Foundry may not act on alpha.", ""));
        let items = [
            from(stopped("wi_asks", "failed", owner), "campaign", "asks"),
            from(
                stopped("wi_decided", "failed", Some(("foundry", "It decides.", "ex2"))),
                "campaign",
                "decided",
            ),
            from(stopped("wi_excluded", "failed", owner), "campaign", "excluded"),
        ];
        let records = [
            record("ex1", "needs_attention", "asks", "Keep going?"),
            record("ex2", "investigating", "decided", "Weighing two options."),
        ];
        assert_eq!(
            render(&items, &campaigns, &[], Decisions::Known(&records)),
            "Needs you\n  \
             alpha   2d  Keep going?\n              repeat  Do repeat\n              \
             close   Do close (recommended)\n              \
             next: foundry queue answer ex1 --option close\n              \
             more: foundry campaign show asks\n  \
             alpha  45m  campaign excluded stopped: two ways to go\n              \
             next: foundry campaign show excluded (cancel)\n\n\
             Foundry is on it\n  \
             alpha  45m  campaign decided stopped: two ways to go\n              \
             Weighing two options.\n\n"
        );
    }

    #[test]
    fn an_escalated_initiative_shows_its_question_and_hides_what_waits_for_it() {
        let wait = |holder| Some((holder, "The initiative big asks: Which?", ""));
        let items = [
            from(stopped("wi_member", "preserved", wait("owner")), "campaign", "one"),
            from(stopped("wi_own", "failed", wait("owner")), "initiative", "big"),
            from(stopped("wi_healing", "failed", wait("foundry")), "campaign", "one"),
        ];
        let out = render(
            &items,
            &[],
            &[initiative("big", "one", &["Which?", "When?"])],
            Decisions::Known(&[]),
        );
        assert!(
            out.contains("alpha +1  2m  initiative big asks: Which? (and 1 more)\n"),
            "{out}"
        );
        assert!(out.contains("next: foundry initiative show big\n"), "{out}");
        assert!(!out.contains("wi_member") && !out.contains("wi_own"), "{out}");
        assert!(out.contains("wi_healing"), "{out}");
    }

    #[test]
    fn an_initiative_a_question_already_follows_is_that_question() {
        let mut asked = record("ex1", "needs_attention", "", "Which way for big?");
        asked.authority = "initiative".into();
        asked.target_id = "big".into();
        let items = [from(
            stopped("wi_own", "failed", Some(("owner", "It asks.", ""))),
            "initiative",
            "big",
        )];
        let out = render(
            &items,
            &[],
            &[
                initiative("big", "one", &["Which?"]),
                initiative("other", "two", &["When?"]),
            ],
            Decisions::Known(&[asked]),
        );
        assert!(out.contains("Which way for big?"), "{out}");
        assert!(!out.contains("initiative big asks") && !out.contains("wi_own"), "{out}");
        assert!(out.contains("initiative other asks: When?"), "{out}");
    }

    #[test]
    fn an_item_the_owner_holds_without_a_question_says_why() {
        let step = "self_heal is false in executive-policy.json.";
        let out = render(
            &[stopped("wi_a", "failed", Some(("owner", step, "")))],
            &[],
            &[],
            Decisions::Known(&[]),
        );
        assert!(
            out.contains(&format!(
                "  alpha  2h  wi_a  task failed: Fix the parser\n             {step}\n             \
                 next: foundry queue show wi_a\n"
            )),
            "{out}"
        );
    }

    #[test]
    fn work_under_one_investigation_is_one_row_with_foundrys_next_step() {
        let care = |id| Some(("foundry", "Foundry repairs this.", id));
        let items = [
            stopped("wi_a", "failed", care("ex1")),
            stopped("wi_b", "failed", care("ex1")),
            stopped("wi_c", "failed", care("")),
            stopped("wi_d", "failed", care("")),
        ];
        let out = render(&items, &[], &[], Decisions::Known(&[]));
        assert!(out.contains("wi_a  task failed: Fix the parser (and 1 more)"), "{out}");
        assert!(!out.contains("wi_b"), "{out}");
        assert!(out.contains("wi_c") && out.contains("wi_d"), "unlinked work stays apart: {out}");
        assert!(out.starts_with("Needs you\n  Nothing needs you.\n"), "{out}");
    }

    #[test]
    fn a_stopped_campaign_without_a_stopped_item_is_still_listed_once() {
        let mut waiting = record("ex1", "waiting", "", "Foundry tries again in a while.");
        waiting.origin = "standing".into();
        waiting.title = "The campaign ship is blocked".into();
        let row = "Foundry is on it\n  alpha  2d  The campaign ship is blocked\n             \
                   Foundry tries again in a while.\n";
        let mut instruction = record("ex2", "waiting", "", "Following it.");
        instruction.origin = "operator".into();
        let records = [waiting.clone(), instruction];
        let out = render(&[], &[], &[], Decisions::Known(&records));
        assert!(out.contains(row), "{out}");
        assert!(!out.contains("Following it."), "only stopped work belongs here: {out}");

        let care = Some(("foundry", "Foundry tries again in a while.", "ex1"));
        let out = render(&[stopped("wi_a", "failed", care)], &[], &[], Decisions::Known(&records));
        assert!(out.contains("wi_a") && !out.contains("is blocked"), "{out}");

        // An older daemon says nothing about its items, so this stays apart.
        let out = render(&[stopped("wi_a", "failed", None)], &[], &[], Decisions::Known(&records));
        assert!(out.contains("wi_a") && !out.contains("is blocked"), "{out}");

        let mut asking = record("ex1", "needs_attention", "", "Is what blocks ship fixed?");
        asking.origin = "standing".into();
        let out = render(&[], &[], &[], Decisions::Known(&[asking]));
        assert!(out.starts_with("Needs you\n  alpha  2d  Is what blocks ship fixed?"), "{out}");
        assert!(out.contains("Foundry is on it\n  (none)"), "{out}");
    }

    #[test]
    fn kept_work_has_its_own_section_with_the_commands_for_it() {
        let items = [stopped(
            "wi_a",
            "preserved",
            Some(("kept", "Nothing is left to do.", "")),
        )];
        let out = render(&items, &[], &[], Decisions::Known(&[]));
        assert!(out.contains("Nothing needs you."), "{out}");
        assert!(out.contains("\nKept\n  alpha  2h  wi_a"), "{out}");
        assert!(
            out.contains("next: foundry queue resume wi_a | foundry queue close wi_a"),
            "{out}"
        );
    }

    #[test]
    fn without_care_nothing_is_claimed() {
        let items = [stopped("wi_a", "failed", None)];
        let campaigns = [campaign("one")];
        let initiatives = [initiative("big", "two", &["Which?"])];
        let out = render(&items, &campaigns, &initiatives, Decisions::Offline);
        assert!(out.starts_with("Stopped\n"), "{out}");
        for shown in ["wi_a", "campaign  one", "initiative big"] {
            assert!(out.contains(shown), "{shown} is missing: {out}");
        }
        for claimed in [NEEDS_YOU_HEADING, FOUNDRY_HEADING] {
            assert!(!out.contains(claimed), "{out}");
        }

        // An older daemon that answers about its questions but not about items.
        let out = render(&items, &[], &[], Decisions::Known(&[]));
        assert!(!out.contains("Nothing needs you."), "{out}");
        assert!(out.contains("\nStopped\n  wi_a"), "{out}");
    }

    #[test]
    fn unread_questions_are_a_stated_gap_and_never_read_as_none() {
        let items = [stopped(
            "wi_a",
            "failed",
            Some(("owner", "Answer this question: Q?", "ex1")),
        )];
        let campaigns = [campaign("one")];
        let out = render(&items, &campaigns, &[], Decisions::Unavailable("not implemented"));
        assert!(out.contains("Could not read Foundry's questions: not implemented"), "{out}");
        assert!(!out.contains("Nothing needs you."), "{out}");
        assert!(out.contains("Answer this question: Q?"), "the item still shows it: {out}");
        assert!(out.contains("\nStopped\n  campaign  one"), "{out}");
    }

    #[test]
    fn long_text_is_cut_at_a_word() {
        assert_eq!(shorten("one two three four", 12), "one two...");
        assert_eq!(shorten("\n  one   two\nthree", 12), "one two");
        let mut item = stopped("wi_a", "failed", Some(("foundry", &"word ".repeat(100), "")));
        item.objective = "long ".repeat(100);
        let out = render(&[item], &[], &[], Decisions::Known(&[]));
        assert!(out.lines().all(|line| line.chars().count() < 230), "{out}");
    }

    #[test]
    fn an_age_uses_its_largest_whole_unit() {
        let now = UtcDateTime::parse_from_rfc3339(NOW).unwrap();
        for (stamp, expected) in [
            (Some("2026-10-20T12:05:00+00:00"), "0m"),
            (Some("2026-10-20T11:01:00+00:00"), "59m"),
            (Some("2026-10-19T12:01:00+00:00"), "23h"),
            (Some("2026-10-01T12:00:00+00:00"), "19d"),
            (Some("nonsense"), "-"),
            (None, "-"),
        ] {
            assert_eq!(age(stamp, now), expected, "{stamp:?}");
        }
    }
}
