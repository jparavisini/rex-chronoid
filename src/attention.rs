//! Attention: the time you spent on a project, read from the prompts you typed.
//!
//! Rex does not report which pane has focus, so attention is not measured from
//! the terminal. Your prompts are the record instead. Every agent's prompts
//! form one timeline, because you can only be writing one of them at a time,
//! and each prompt claims the time since the one before it. The daemon and the
//! backfill both build attention here, so a day reads the same whichever of
//! them wrote it.

use crate::map::{Attribution, Map};
use crate::state::{Block, Clock, Origin};
use serde_json::Value;

/// Time between two of your prompts up to this long counts as attention on the
/// second one: reading the reply, then writing the next message. Checked
/// against Chronoid's measured focus time, a 5 minute cap matched and a 10
/// minute cap ran high.
const LEAD: i64 = 5 * 60;
/// A prompt with nothing before it still took a moment to write.
const LONE_PROMPT: i64 = 2 * 60;

/// A prompt you typed into an agent, and the directory the agent was in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub time: i64,
    pub directory: String,
}

/// Turn prompts, in time order, into attention blocks. `previous` is the
/// prompt before the first of them and is left at the last, so the timeline
/// carries on across calls. A prompt in a directory with no project still
/// moves the timeline on: Chronoid keeps that tracked activity, and the weekly
/// review decides where it belongs.
pub fn blocks(map: &Map, previous: &mut Option<i64>, prompts: &[Prompt], origin: Origin) -> Vec<Block> {
    let mut blocks = Vec::new();
    for prompt in prompts {
        let start = match *previous {
            Some(last) if prompt.time - last <= LEAD => last,
            Some(last) => (prompt.time - LONE_PROMPT).max(last),
            None => prompt.time - LONE_PROMPT,
        };
        *previous = Some(prompt.time);
        let Attribution::Project { linear_id, project } = map.attribute(&prompt.directory, prompt.time) else {
            continue;
        };
        if prompt.time > start {
            blocks.push(Block {
                clock: Clock::Attention,
                origin,
                linear_id: Some(linear_id),
                project: project.name,
                start,
                end: prompt.time,
                titles: Vec::new(),
                sources: vec!["typed prompts".to_string()],
                agents: Vec::new(),
            });
        }
    }
    blocks
}

/// Every prompt typed at or after `since` into an agent that keeps a history
/// of them with the directory: Claude Code and Antigravity. Claude Code's
/// history reaches back further than its transcripts, which it deletes after
/// 30 days.
pub fn typed_prompts(since: i64) -> Vec<Prompt> {
    let home = crate::paths::home();
    let mut prompts = history(&home.join(".claude/history.jsonl"), "project", since);
    prompts.extend(history(&home.join(".gemini/antigravity-cli/history.jsonl"), "workspace", since));
    prompts.sort_by_key(|prompt| prompt.time);
    prompts
}

/// One JSON object per prompt, with a millisecond `timestamp` and the
/// directory under `directory_key`. A missing file is an agent you do not use.
fn history(path: &std::path::Path, directory_key: &str, since: i64) -> Vec<Prompt> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|entry| {
            let time = entry.get("timestamp")?.as_i64()? / 1000;
            let directory = entry.get(directory_key)?.as_str()?.to_string();
            (time >= since).then_some(Prompt { time, directory })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: i64 = 1_790_000_000;

    fn map() -> Map {
        serde_json::from_value(serde_json::json!({
            "projects": {"p": {"name": "Client work", "chronoid_id": 7}},
            "categories": {},
            "issues": {"ABC-1": "p"},
            "repos": {},
            "personal_paths": [],
        }))
        .unwrap()
    }

    fn prompt(offset: i64, directory: &str) -> Prompt {
        Prompt { time: T + offset, directory: directory.into() }
    }

    const MAPPED: &str = "/nowhere/worktrees/ABC-1";
    const UNMAPPED: &str = "/nowhere/scratch";

    fn spans(blocks: &[Block]) -> Vec<(i64, i64)> {
        blocks.iter().map(|block| (block.start - T, block.end - T)).collect()
    }

    #[test]
    fn a_prompt_claims_the_time_since_the_one_before_it_up_to_the_cap() {
        let prompts = [prompt(0, MAPPED), prompt(200, MAPPED), prompt(2000, MAPPED)];
        let mut previous = None;
        let blocks = blocks(&map(), &mut previous, &prompts, Origin::Live);
        // Alone, then within the cap, then after a long gap.
        assert_eq!(spans(&blocks), vec![(-120, 0), (0, 200), (1880, 2000)]);
        assert_eq!(previous, Some(T + 2000));
    }

    #[test]
    fn a_prompt_elsewhere_takes_its_time_off_the_timeline() {
        let prompts = [prompt(0, MAPPED), prompt(100, UNMAPPED), prompt(160, MAPPED)];
        let blocks = blocks(&map(), &mut None, &prompts, Origin::Live);
        assert_eq!(spans(&blocks), vec![(-120, 0), (100, 160)]);
    }

    #[test]
    fn the_timeline_carries_on_from_an_earlier_call() {
        let mut previous = Some(T);
        let blocks = blocks(&map(), &mut previous, &[prompt(90, MAPPED)], Origin::Live);
        assert_eq!(spans(&blocks), vec![(0, 90)]);
    }
}
