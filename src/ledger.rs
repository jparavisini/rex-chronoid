use crate::chronoid::{Chronoid, Entry, TimeEntry};
use crate::clock;
use crate::map::Map;
use crate::state::{Block, Clock};
use anyhow::Result;

/// What became of a block handed to the ledger. Every outcome settles the
/// block; only an error, when Chronoid could not be reached, leaves it to try
/// again.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Written,
    /// Chronoid already holds an entry for some of those minutes. That is a
    /// fact about the day, not a failure: something accounts for them.
    Covered,
    /// The block cannot be written, now or later.
    Dropped(String),
}

/// Where each clock is recorded. Attention goes to Chronoid, with the project
/// id from the map. Agent runtime never does: Chronoid refuses overlapping
/// entries and agent hours overlap, so they go to the agent hours ledger.
#[derive(Default)]
pub struct Ledger {
    chronoid: Option<Chronoid>,
}

impl Ledger {
    pub fn write(&mut self, map: &Map, block: &Block) -> Result<Outcome> {
        if block.clock == Clock::Agent {
            crate::agent_hours::append(block)?;
            return Ok(Outcome::Written);
        }
        let Some(project) = block.linear_id.as_deref().and_then(|id| map.project(id)) else {
            return Ok(Outcome::Dropped(format!("{} is not a project in the map", block.project)));
        };
        let chronoid = self.chronoid()?;
        // An overlay claims the activity Chronoid tracked underneath it and
        // nothing more, so it only holds the block's time on a day Chronoid
        // tracked at least that much. On a day it was closed, or all but
        // closed, the block stands in for time Chronoid never saw.
        let tracked = chronoid.tracked_seconds(&clock::local_date(block.start))?;
        let (kind, assignment_policy) = if tracked >= block.seconds() {
            ("project_overlay", "unassigned_only")
        } else {
            ("offline_gap", "none")
        };
        let entry = chronoid.create_time_entry(&TimeEntry {
            title: &block.title(),
            notes: &block.notes(),
            start: clock::to_iso(block.start)?,
            end: clock::to_iso(block.end)?,
            project_id: project.chronoid_id,
            kind,
            assignment_policy,
        })?;
        Ok(match entry {
            Entry::Created => Outcome::Written,
            Entry::Overlaps => Outcome::Covered,
            Entry::Refused(reason) => Outcome::Dropped(reason),
        })
    }

    fn chronoid(&mut self) -> Result<&Chronoid> {
        if self.chronoid.is_none() {
            self.chronoid = Some(Chronoid::connect()?);
        }
        Ok(self.chronoid.as_ref().expect("just connected"))
    }
}
