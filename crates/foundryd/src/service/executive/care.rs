//! Who settles each stopped item, for every read of the ledger.
//!
//! An executive pass works the answer out from the stores it has just read and
//! keeps it in memory. A read looks it up, so it touches no file and cannot
//! fail. The answer belongs to the item as the pass saw it: once the item has
//! changed, Foundry has not looked at it yet, and the read says so.
use super::{
    heal::{Dealt, Survey, concerns},
    obligations::{Moot, Need, Obligation},
    policy::ExecutivePolicy,
    store::Record,
    wording,
};
use crate::proto::{ExecutiveInvestigation, WorkItemCare};
use foundry_sdk::{
    time::UtcDateTime,
    work_item::{WorkItem, WorkItemState},
};
use std::collections::{BTreeMap, BTreeSet};

const NEXT_STEP_LIMIT: usize = 400;

/// Who has the next move on a stopped item. There is no fourth holder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::service) enum Holder {
    Foundry,
    Owner,
    /// The owner asked for the work to be kept. Nothing is owed.
    Kept,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::service) struct Care {
    pub holder: Holder,
    pub next_step: String,
    pub investigation_id: Option<String>,
}

impl Care {
    pub(super) fn foundry(next_step: impl Into<String>) -> Self {
        Self::held(Holder::Foundry, next_step)
    }

    pub(super) fn owner(next_step: impl Into<String>) -> Self {
        Self::held(Holder::Owner, next_step)
    }

    fn held(holder: Holder, next_step: impl Into<String>) -> Self {
        Self {
            holder,
            next_step: next_step.into(),
            investigation_id: None,
        }
    }

    /// The step an investigation has reached, in the words its record shows.
    fn from_record(view: &ExecutiveInvestigation) -> Self {
        let latest = view.updates.last().map_or("", |update| update.detail.as_str());
        let (holder, step) = match view.state.as_str() {
            "needs_attention" => {
                let asked = view.question.as_ref().map_or(latest, |question| &question.text);
                (Holder::Owner, format!("Answer this question: {asked}"))
            }
            // The next pass opens it again while the item is still stopped.
            "completed" | "failed" => (Holder::Foundry, "Foundry looks at this again soon.".into()),
            _ => (Holder::Foundry, latest.to_owned()),
        };
        Self {
            holder,
            next_step: wording::brief(&step, NEXT_STEP_LIMIT),
            investigation_id: Some(view.id.clone()),
        }
    }

    pub(in crate::service) fn to_proto(&self) -> WorkItemCare {
        WorkItemCare {
            holder: match self.holder {
                Holder::Foundry => "foundry",
                Holder::Owner => "owner",
                Holder::Kept => "kept",
            }
            .into(),
            next_step: self.next_step.clone(),
            investigation_id: self.investigation_id.clone().unwrap_or_default(),
        }
    }
}

/// The item as a pass saw it. An answer holds for exactly this.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    state: WorkItemState,
    settled_at: Option<UtcDateTime>,
    reason: String,
}

impl Stamp {
    fn of(item: &WorkItem) -> Self {
        Self {
            state: item.state,
            settled_at: item.settled_at,
            reason: item.reason.clone(),
        }
    }
}

#[derive(Clone, Debug)]
enum Placed {
    Held(Care),
    /// Whatever this investigation says now.
    Record(String),
    /// Whoever holds that other stopped item.
    Behind(String),
}

/// What the last pass found, and what the investigations say now.
#[derive(Clone, Default)]
pub(super) struct Watch {
    placed: BTreeMap<String, (Stamp, Placed)>,
    records: BTreeMap<String, Care>,
}

impl Watch {
    /// Take over what `records` say now.
    pub(super) fn follow(&mut self, records: &[Record]) {
        self.records = records
            .iter()
            .map(|record| (record.view.id.clone(), Care::from_record(&record.view)))
            .collect();
    }

    /// Take over what a pass found. Returns the stopped items it changed the
    /// answer for.
    pub(super) fn publish(
        &mut self,
        survey: &Survey,
        policy: &ExecutivePolicy,
        dealt: &[Dealt],
        records: &[Record],
    ) -> Vec<String> {
        let before = self.clone();
        self.follow(records);
        self.placed = placements(survey, policy, dealt, records);
        let items = survey.ledger.items.iter();
        items
            .filter(|item| before.care(item) != self.care(item))
            .map(|item| item.id.clone())
            .collect()
    }

    /// Who holds `item`. `None` for an item that has not stopped.
    pub(super) fn care(&self, item: &WorkItem) -> Option<Care> {
        if !item.state.is_open() {
            return None;
        }
        if item.kept_by_campaign_cancel() {
            return Some(Care::held(
                Holder::Kept,
                "Its campaign was cancelled and its work was kept. Nothing is left to do.",
            ));
        }
        let placed = self.placed.get(&item.id).filter(|(stamp, _)| *stamp == Stamp::of(item));
        Some(
            placed
                .and_then(|(_, placed)| self.resolve(placed, &mut BTreeSet::new()))
                .unwrap_or_else(|| Care::foundry("Foundry has not looked at this yet.")),
        )
    }

    fn resolve<'a>(&'a self, placed: &'a Placed, seen: &mut BTreeSet<&'a str>) -> Option<Care> {
        match placed {
            Placed::Held(care) => Some(care.clone()),
            Placed::Record(id) => self.records.get(id).cloned(),
            Placed::Behind(other) => {
                if !seen.insert(other) {
                    return None;
                }
                let (_, ahead) = self.placed.get(other)?;
                let ahead = self.resolve(ahead, seen)?;
                Some(Care {
                    next_step: format!("This waits for other stopped work. {}", ahead.next_step),
                    ..ahead
                })
            }
        }
    }
}

/// Where a pass put every stopped item it saw.
fn placements(
    survey: &Survey,
    policy: &ExecutivePolicy,
    dealt: &[Dealt],
    records: &[Record],
) -> BTreeMap<String, (Stamp, Placed)> {
    let sensed = &survey.sensed;
    let covered: BTreeMap<&str, Placed> = sensed
        .obligations
        .iter()
        .zip(dealt)
        .flat_map(|(obligation, dealt)| {
            let placed = place_obligation(obligation, dealt, policy, records);
            obligation.items.iter().map(move |id| (id.as_str(), placed.clone()))
        })
        .collect();
    let find = |item: &WorkItem| {
        if let Some(placed) = covered.get(item.id.as_str()) {
            return Some(placed.clone());
        }
        if let Some(moot) = sensed.leftovers.get(&item.id) {
            return Some(Placed::Held(Care::foundry(match moot {
                Moot::Overtaken => "A later run did this work. Foundry is closing this.".to_owned(),
                Moot::Closed(reason) => format!("{reason} Foundry is closing this."),
            })));
        }
        if let Some(other) = sensed.behind.get(&item.id) {
            return Some(Placed::Behind(other.clone()));
        }
        sensed.held.get(&item.id).map(|care| {
            // A question from before the policy changed can still be answered.
            let asked = records.iter().find(|record| {
                care.holder == Holder::Owner
                    && record.view.state == "needs_attention"
                    && record.is_standing()
                    && (record.view.work_item_id == item.id
                        || record
                            .standing
                            .attempts
                            .iter()
                            .any(|attempt| attempt.item.as_deref() == Some(&item.id)))
            });
            asked.map_or_else(
                || Placed::Held(care.clone()),
                |record| Placed::Record(record.view.id.clone()),
            )
        })
    };
    survey
        .ledger
        .items
        .iter()
        .filter(|item| item.state.is_open() && !item.kept_by_campaign_cancel())
        .filter_map(|item| Some((item.id.clone(), (Stamp::of(item), find(item)?))))
        .collect()
}

fn place_obligation(
    obligation: &Obligation,
    dealt: &Dealt,
    policy: &ExecutivePolicy,
    records: &[Record],
) -> Placed {
    let id = match dealt {
        Dealt::Underway => {
            return Placed::Held(Care::foundry("Work on this is queued or running."));
        }
        Dealt::Record(id) | Dealt::Followed(id) => id,
    };
    let repairs = !obligation.busy
        && !obligation.asks_first()
        && !matches!(obligation.need, Need::Decide { .. } | Need::NextRun);
    let waits = records.iter().any(|record| {
        record.view.id == *id && record.view.state == "queued" && concerns(record, obligation)
    });
    if repairs && waits && policy.max_active_repairs == 0 {
        return Placed::Held(Care::owner(
            "max_active_repairs is 0 in executive-policy.json, so Foundry starts no repairs. \
             Raise it, or settle this yourself.",
        ));
    }
    Placed::Record(id.clone())
}
