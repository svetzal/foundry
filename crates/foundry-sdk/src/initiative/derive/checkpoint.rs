//! Reconcile every published change without replacing the original instructions.
use super::{
    InitiativeError, IntentProjection, PublicationRef,
    reconciliation::{Change, compare},
};
use serde::Deserialize;

#[derive(Debug)]
pub struct Checkpoint {
    pub projection: IntentProjection,
    pub stop: Option<Stop>,
}

#[derive(Debug)]
pub struct Stop {
    pub withdrawn: bool,
    pub reason: String,
}

impl Checkpoint {
    pub fn current(self) -> Result<IntentProjection, InitiativeError> {
        match self.stop {
            Some(stop) => Err(InitiativeError::Precondition(stop.reason)),
            None => Ok(self.projection),
        }
    }
}

#[derive(Deserialize)]
struct Entry {
    version: u64,
}

impl PublicationRef<'_> {
    pub fn inspect(
        &self,
        mut fetch: impl FnMut(&[&str]) -> Result<Vec<u8>, InitiativeError>,
    ) -> Result<Checkpoint, InitiativeError> {
        let original = fetch(&self.args().each_ref().map(String::as_str))?;
        let projection = self.decode(&original)?;
        let entries: Vec<Entry> =
            serde_json::from_slice(&fetch(&["publications", "list", "--json"])?)
                .map_err(|_| InitiativeError::Invalid("invalid Tracker publication list".into()))?;
        let mut versions: Vec<_> = entries
            .into_iter()
            .map(|entry| entry.version)
            .filter(|v| *v >= self.version)
            .collect();
        versions.sort_unstable();
        if versions.first() != Some(&self.version)
            || versions.windows(2).any(|pair| pair[1] - pair[0] != 1)
        {
            return Err(InitiativeError::Precondition(
                "incomplete Tracker publication history".into(),
            ));
        }
        let mut stop = None;
        for version in versions.into_iter().skip(1) {
            let later = fetch(&["publications", "show", &version.to_string(), "--json"])?;
            let change = compare(self, &original, &later, version)?;
            match change {
                Change::Unrelated => (),
                Change::Reconsider => {
                    stop.get_or_insert_with(|| Stop {
                        withdrawn: false,
                        reason: format!(
                            "Publication {version} changed {} since publication {}. Should we retire this initiative or replace it with a new one?",
                            self.interaction, self.version
                        ),
                    });
                }
                Change::Withdrawn => {
                    stop = Some(Stop {
                        withdrawn: true,
                        reason: format!(
                            "Publication {version} withdrew {} from the scope of publication {}.",
                            self.interaction, self.version
                        ),
                    });
                    break;
                }
            }
        }
        Ok(Checkpoint { projection, stop })
    }
}

impl crate::campaign::CampaignStore {
    /// Save the stop before settling queued work. A new publication never edits the pin.
    pub fn reconcile_checkpoint(
        &mut self,
        name: &str,
        checkpoint: &Checkpoint,
    ) -> Result<Vec<String>, InitiativeError> {
        let cancelled = self.refresh_derived_intent(name, &checkpoint.projection)?;
        let Some(stop) = &checkpoint.stop else {
            return Ok(cancelled);
        };
        let current = self.initiative_view(name)?;
        let now = crate::time::UtcDateTime::now();
        if stop.withdrawn {
            if !current.status.is_terminal() {
                self.record_initiative_status(name, &stop.reason, now)?;
                let _transition = self.cancel_initiative(name, &stop.reason, now)?;
            }
        } else {
            self.record_required_question(name, &stop.reason, &[])?;
        }
        Ok(current
            .members
            .into_iter()
            .filter(|member| member.kind != crate::initiative::MemberKind::Candidate)
            .map(|member| member.name)
            .collect())
    }
}
