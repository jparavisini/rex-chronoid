use crate::attention::{self, Prompt};
use crate::clock;
use crate::ledger::{Ledger, Outcome};
use crate::log;
use crate::map::{Attribution, Map};
use crate::rex::Pane;
use crate::state::{bank, Block, Clock, Origin, State, COALESCE_GAP};

/// A merged block shorter than this is noise, not a time entry.
pub const MINIMUM_BLOCK: i64 = 60;
/// Shown on agent runtime that belongs to no project yet.
pub const UNASSIGNED: &str = "Unassigned";
/// A working agent that has reported nothing for this long has stopped,
/// whatever its last status says. The backfill ends a turn at the same
/// silence.
pub const AGENT_SILENCE: i64 = 15 * 60;

pub struct Tracker {
    pub state: State,
    map: Map,
    ledger: Ledger,
}

impl Tracker {
    pub fn new(state: State, map: Map) -> Self {
        Self { state, map, ledger: Ledger::default() }
    }

    /// Fold a pane's current state into the open intervals. Rex resends a
    /// pane on every change, so only transitions start or stop its clock.
    pub fn apply(&mut self, pane: &Pane, now: i64) {
        let (project, linear_id) = match pane.directory.as_deref().map(|dir| self.map.attribute(dir, now)) {
            Some(Attribution::Project { linear_id, project }) => (project.name, Some(linear_id)),
            // Personal panes are not tracked at all.
            Some(Attribution::Personal) | None => {
                self.forget(&pane.pane_id, now);
                return;
            }
            // Business time with no project still spends agent hours worth
            // reporting.
            Some(Attribution::Unmapped) => (UNASSIGNED.to_string(), None),
        };

        if self.state.open.get(&pane.pane_id).is_some_and(|open| open.linear_id != linear_id) {
            // The pane moved to another project. Bank what it did in the old
            // one before the new project takes over.
            self.close(&pane.pane_id, now);
        }

        let open = self.state.open.entry(pane.pane_id.clone()).or_default();
        open.project = project;
        open.linear_id = linear_id;
        if let Some(title) = &pane.title {
            open.title = Some(title.clone());
        }
        if let Some(agent) = &pane.agent {
            open.agent = Some(agent.clone());
        }
        open.working = pane.working;
        open.last_report = pane.last_report;
        self.settle(&pane.pane_id, now);
    }

    /// Start or stop a pane's clock to match what is known about it: it runs
    /// while the agent says it is working and has said so recently. Returns
    /// when the agent went quiet, if that is what stopped the clock.
    fn settle(&mut self, pane_id: &str, now: i64) -> Option<i64> {
        let open = self.state.open.get_mut(pane_id)?;
        // An agent that reports no times at all runs until it says it stopped.
        let last_report = open.last_report.unwrap_or(now);
        let quiet = now - last_report > AGENT_SILENCE;
        match (open.working && !quiet, open.agent_since) {
            (true, None) => open.agent_since = Some(now),
            (false, Some(_)) if open.working => {
                self.close(pane_id, last_report);
                return Some(last_report);
            }
            (false, Some(_)) => self.close(pane_id, now),
            _ => {}
        }
        None
    }

    /// The periodic pass: stop agents that went quiet. Writing is `flush`'s
    /// job.
    pub fn tick(&mut self, now: i64) {
        let panes: Vec<String> = self.state.open.keys().cloned().collect();
        for id in panes {
            if let Some(since) = self.settle(&id, now) {
                log::line(format!("{id}: agent quiet since {}", clock::to_iso(since).unwrap_or_default()));
            }
        }
    }

    /// Turn the prompts typed since the last call into attention.
    pub fn attend(&mut self, prompts: &[Prompt]) {
        for block in attention::blocks(&self.map, &mut self.state.last_prompt, prompts, Origin::Live) {
            bank(&mut self.state.pending, block);
        }
    }

    /// A pane that closed stops its clock.
    pub fn forget(&mut self, pane_id: &str, now: i64) {
        self.close(pane_id, now);
        self.state.open.remove(pane_id);
    }

    /// Close whatever was still running when the daemon last ran, using the
    /// last moment it saw rather than now, so a machine that slept overnight
    /// does not report the night.
    pub fn close_stale(&mut self) {
        let Some(last_seen) = self.state.last_seen else {
            return;
        };
        let panes: Vec<String> = self.state.open.keys().cloned().collect();
        for pane_id in panes {
            self.forget(&pane_id, last_seen);
        }
    }

    fn close(&mut self, pane_id: &str, end: i64) {
        let Some(open) = self.state.open.get_mut(pane_id) else {
            return;
        };
        let Some(start) = open.agent_since.take().filter(|start| end > *start) else {
            return;
        };
        let block = Block {
            clock: Clock::Agent,
            origin: Origin::Live,
            linear_id: open.linear_id.clone(),
            project: open.project.clone(),
            start,
            end,
            titles: open.title.clone().into_iter().collect(),
            sources: vec![pane_id.to_string()],
            agents: open.agent.clone().into_iter().collect(),
        };
        bank(&mut self.state.pending, block);
    }

    /// Write out every block that has gone quiet for longer than the coalescing
    /// window. Each block is settled on its own; only a Chronoid that cannot be
    /// reached holds the rest for the next tick.
    pub fn flush(&mut self, now: i64) {
        let ready: Vec<usize> = self
            .state
            .pending
            .iter()
            .enumerate()
            .filter(|(_, block)| now - block.end >= COALESCE_GAP)
            .map(|(index, _)| index)
            .collect();

        let mut done = Vec::new();
        for index in ready {
            let block = self.state.pending[index].clone();
            if block.seconds() < MINIMUM_BLOCK {
                done.push(index);
                continue;
            }
            let summary = format!(
                "{} {} {} ({})",
                block.clock.label(),
                block.project,
                clock::duration(block.seconds()),
                block.title()
            );
            match self.ledger.write(&self.map, &block) {
                Ok(Outcome::Written) => log::line(format!("wrote {summary}")),
                Ok(Outcome::Covered) => log::line(format!("skipped, already covered: {summary}")),
                Ok(Outcome::Dropped(reason)) => log::line(format!("dropped {summary}: {reason}")),
                Err(error) => {
                    log::line(format!("holding {summary}: {error:#}"));
                    break;
                }
            }
            done.push(index);
        }
        for index in done.into_iter().rev() {
            self.state.pending.remove(index);
        }
    }

    /// Write everything, however recent: used when the daemon is shutting down
    /// and there will be no later tick to close the day out.
    pub fn flush_all(&mut self, now: i64) {
        self.flush(now + COALESCE_GAP);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT: &str = "11111111-2222-3333-4444-555555555555";
    const T: i64 = 1_790_000_000;

    fn tracker() -> Tracker {
        let map: Map = serde_json::from_value(serde_json::json!({
            "projects": {PROJECT: {"name": "Client work", "chronoid_id": 7}},
            "categories": {},
            "issues": {"ABC-1": PROJECT},
            "repos": {},
            "personal_paths": ["/nowhere/personal"],
        }))
        .unwrap();
        Tracker::new(State::default(), map)
    }

    fn pane(id: &str, directory: &str, working: bool, last_report: i64) -> Pane {
        Pane {
            pane_id: id.into(),
            agent: Some("claude-code".into()),
            working,
            last_report: Some(last_report),
            directory: Some(directory.into()),
            title: Some("Fix login".into()),
        }
    }

    const MAPPED: &str = "/nowhere/worktrees/ABC-1";
    const UNMAPPED: &str = "/nowhere/scratch";

    fn spans(tracker: &Tracker) -> Vec<(i64, i64)> {
        tracker.state.pending.iter().map(|block| (block.start - T, block.end - T)).collect()
    }

    #[test]
    fn an_agent_runs_from_working_until_it_says_otherwise() {
        let mut tracker = tracker();
        tracker.apply(&pane("p1", MAPPED, true, T), T);
        tracker.apply(&pane("p1", MAPPED, true, T + 300), T + 300);
        tracker.apply(&pane("p1", MAPPED, false, T + 600), T + 600);
        assert_eq!(spans(&tracker), vec![(0, 600)]);
        let block = &tracker.state.pending[0];
        assert_eq!((block.project.as_str(), block.linear_id.as_deref()), ("Client work", Some(PROJECT)));
        assert_eq!(block.agents, vec!["claude-code"]);
    }

    #[test]
    fn unmapped_panes_record_agent_time_as_unassigned() {
        let mut tracker = tracker();
        tracker.apply(&pane("p1", UNMAPPED, true, T), T);
        tracker.apply(&pane("p1", UNMAPPED, false, T + 600), T + 600);
        assert_eq!(tracker.state.pending[0].project, UNASSIGNED);
        assert_eq!(tracker.state.pending[0].linear_id, None);
    }

    #[test]
    fn personal_panes_are_not_tracked() {
        let mut tracker = tracker();
        tracker.apply(&pane("p1", "/nowhere/personal/notes", true, T), T);
        assert!(tracker.state.open.is_empty());
    }

    #[test]
    fn a_pane_that_moves_to_another_project_banks_the_old_one() {
        let mut tracker = tracker();
        tracker.apply(&pane("p1", MAPPED, true, T), T);
        tracker.apply(&pane("p1", UNMAPPED, true, T + 600), T + 600);
        assert_eq!(spans(&tracker), vec![(0, 600)]);
        assert_eq!(tracker.state.open["p1"].agent_since, Some(T + 600));
    }

    #[test]
    fn a_quiet_agent_stops_at_its_last_report_and_resumes_when_it_reports() {
        let mut tracker = tracker();
        tracker.apply(&pane("p1", MAPPED, true, T), T);
        tracker.apply(&pane("p1", MAPPED, true, T + 300), T + 300);
        // An hour later it still says working, and has said nothing since.
        tracker.tick(T + 3600);
        assert_eq!(spans(&tracker), vec![(0, 300)]);
        assert_eq!(tracker.state.open["p1"].agent_since, None);
        // A title change while quiet does not restart the clock.
        tracker.apply(&pane("p1", MAPPED, true, T + 300), T + 4000);
        assert_eq!(tracker.state.open["p1"].agent_since, None);
        // A new report does.
        tracker.apply(&pane("p1", MAPPED, true, T + 5000), T + 5000);
        assert_eq!(tracker.state.open["p1"].agent_since, Some(T + 5000));
    }

    #[test]
    fn closing_stale_panes_ends_them_when_the_daemon_last_ran() {
        let mut tracker = tracker();
        tracker.apply(&pane("p1", MAPPED, true, T), T);
        tracker.state.last_seen = Some(T + 900);
        tracker.close_stale();
        assert_eq!(spans(&tracker), vec![(0, 900)]);
        assert!(tracker.state.open.is_empty());
    }

    #[test]
    fn typed_prompts_become_attention_on_their_project() {
        let mut tracker = tracker();
        tracker.attend(&[
            Prompt { time: T, directory: MAPPED.into() },
            Prompt { time: T + 200, directory: MAPPED.into() },
            Prompt { time: T + 300, directory: UNMAPPED.into() },
        ]);
        // Two prompts in one sitting are one block; the unmapped one is not
        // recorded.
        assert_eq!(spans(&tracker), vec![(-120, 200)]);
        assert_eq!(tracker.state.pending[0].clock, Clock::Attention);
        assert_eq!(tracker.state.last_prompt, Some(T + 300));
    }

    #[test]
    fn a_block_that_cannot_be_written_does_not_hold_the_rest() {
        // Safe to flush in a test only because both blocks are dropped before
        // the ledger connects to Chronoid. Tests never flush a writable block.
        let mut tracker = tracker();
        // Two attention blocks on a project the map no longer has.
        for start in [T, T + 3600] {
            tracker.state.pending.push(Block {
                clock: Clock::Attention,
                origin: Origin::Live,
                linear_id: Some("gone".into()),
                project: "Gone".into(),
                start,
                end: start + 600,
                titles: vec![],
                sources: vec![],
                agents: vec![],
            });
        }
        tracker.flush(T + 86_400);
        assert!(tracker.state.pending.is_empty());
    }
}
