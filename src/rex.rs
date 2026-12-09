//! What Rex knows about each terminal pane, kept current from its event stream.
//!
//! Everything goes through the `rex` command: the server's socket protocol is
//! not a public interface, and the CLI is. `rex events` is the stream, and
//! `rex block call` reads a pane's state when the stream starts.
//!
//! Rex does not say which pane has focus. The app keeps its selected session
//! and tab to itself, so the server's active window does not follow them.
//! Attention is therefore not measured here; see `attention`.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

const TERMINAL: &str = "com.superlogical.terminal";

/// A pane as the tracker sees it: whether a program in it reports that it is
/// working, and where that work belongs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pane {
    pub pane_id: String,
    /// The program that reports status, such as `claude-code`.
    pub agent: Option<String>,
    pub working: bool,
    /// When the program last reported anything, by the server's clock.
    pub last_report: Option<i64>,
    /// The directory of the pane's foreground process: a worktree, when an
    /// agent moved into one.
    pub directory: Option<String>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Updated(Pane),
    Gone(String),
}

/// One program status record. A pane holds one per id; the root record has
/// the empty id, and a program's workers report under ids of their own.
#[derive(Debug, Clone)]
struct Record {
    working: bool,
    app: Option<String>,
    updated: Option<i64>,
}

impl Record {
    fn parse(record: &Value) -> Self {
        let text = |key: &str| record.get(key).and_then(Value::as_str);
        Self {
            // Rex documents idle, working, done, blocked and error, and asks
            // that an unknown state be read as idle.
            working: text("state") == Some("working"),
            // The agent hours ledger calls Claude Code what its transcripts do.
            app: text("effective_app").or(text("app")).map(|app| match app {
                "claude-code" => "claude".to_string(),
                other => other.to_string(),
            }),
            updated: text("updated_at")
                .and_then(|stamp| OffsetDateTime::parse(stamp, &Rfc3339).ok())
                .map(OffsetDateTime::unix_timestamp),
        }
    }
}

#[derive(Debug, Default)]
struct Terminal {
    session_id: String,
    records: BTreeMap<String, Record>,
    directory: Option<String>,
    title: Option<String>,
}

impl Terminal {
    fn pane(&self, pane_id: &str) -> Pane {
        Pane {
            pane_id: pane_id.to_string(),
            agent: self.records.values().find_map(|record| record.app.clone()),
            working: self.records.values().any(|record| record.working),
            last_report: self.records.values().filter_map(|record| record.updated).max(),
            directory: self.directory.clone().filter(|dir| !dir.is_empty()),
            title: self.title.as_deref().map(str::trim).filter(|title| !title.is_empty()).map(str::to_string),
        }
    }
}

/// Every terminal on the server, folded from events. Separate from the stream
/// so the folding can be tested without a server.
#[derive(Debug, Default)]
struct Terminals {
    known: HashMap<String, Terminal>,
}

impl Terminals {
    /// Fold one line of `rex events --all --json` into the table. Most lines
    /// change nothing the tracker reads, and return no events.
    fn fold(&mut self, line: &str) -> Vec<Event> {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        let payload = &event["payload"];
        match event["type"].as_str() {
            Some("session_destroyed") => {
                let session = payload["session_id"].as_str().unwrap_or_default();
                let gone: Vec<String> = self
                    .known
                    .iter()
                    .filter(|(_, terminal)| terminal.session_id == session)
                    .map(|(id, _)| id.clone())
                    .collect();
                gone.into_iter().filter_map(|id| self.close(&id)).collect()
            }
            Some("session_event") => {
                let session = payload["session_id"].as_str().unwrap_or_default();
                let inner = &payload["event"];
                let Some(block) = inner["payload"]["block_id"].as_str() else {
                    return Vec::new();
                };
                match inner["type"].as_str() {
                    Some("block_closed") => self.close(block).into_iter().collect(),
                    Some("block_event") if inner["payload"]["creator_name"] == TERMINAL => {
                        let name = inner["payload"]["name"].as_str().unwrap_or_default();
                        self.terminal_event(session, block, name, &inner["payload"]["payload"])
                            .into_iter()
                            .collect()
                    }
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    fn terminal_event(&mut self, session: &str, block: &str, name: &str, payload: &Value) -> Option<Event> {
        let terminal = self.known.entry(block.to_string()).or_default();
        // A tab moved to another session keeps its block id.
        terminal.session_id = session.to_string();
        match name {
            "program_status_changed" => {
                let id = payload["id"].as_str().unwrap_or_default().to_string();
                terminal.records.insert(id, Record::parse(&payload["record"]));
            }
            "program_status_removed" => {
                for id in payload["ids"].as_array().into_iter().flatten() {
                    terminal.records.remove(id.as_str().unwrap_or_default());
                }
            }
            "process_changed" => {
                terminal.directory = payload["foreground"]["cwd"].as_str().map(str::to_string);
            }
            "title_changed" => {
                terminal.title = payload["title"].as_str().map(str::to_string);
            }
            _ => return None,
        }
        Some(Event::Updated(terminal.pane(block)))
    }

    fn close(&mut self, block: &str) -> Option<Event> {
        self.known.remove(block).map(|_| Event::Gone(block.to_string()))
    }

    fn panes(&self) -> Vec<Pane> {
        self.known.iter().map(|(id, terminal)| terminal.pane(id)).collect()
    }
}

/// A live view of every pane on the local Rex server.
pub struct Rex {
    terminals: Terminals,
    lines: Receiver<std::io::Result<String>>,
    stream: Child,
}

impl Rex {
    /// Start following the server. The stream opens before the panes are read,
    /// so a change made while reading them arrives as an event afterwards.
    pub fn connect() -> Result<Self> {
        let mut stream = rex()
            .args(["events", "--all", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("start `rex events` (is rex on PATH?)")?;
        let output = stream.stdout.take().expect("stdout was piped");
        let (sender, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                if sender.send(line).is_err() {
                    return;
                }
            }
        });
        let mut rex = Self { terminals: Terminals::default(), lines, stream };
        rex.read_panes()?;
        Ok(rex)
    }

    fn read_panes(&mut self) -> Result<()> {
        let sessions = call(&["api", "call", "session.list"])?;
        for session in sessions["sessions"].as_array().into_iter().flatten() {
            let Some(session_id) = session["session_id"].as_str() else {
                continue;
            };
            let blocks = call(&["block", "ls", "-s", session_id, "--json"])?;
            for block in blocks["blocks"].as_array().into_iter().flatten() {
                let Some(block_id) = block["block_id"].as_str().filter(|_| block["creator_name"] == TERMINAL) else {
                    continue;
                };
                let read = |method: &str| call(&["block", "call", "-s", session_id, "-b", block_id, method]);
                // A pane can close between the listing and the read.
                let (Ok(status), Ok(process), Ok(title)) = (read("program_status"), read("process"), read("title")) else {
                    continue;
                };
                let terminal = Terminal {
                    session_id: session_id.to_string(),
                    records: status["records"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|record| (record["id"].as_str().unwrap_or_default().to_string(), Record::parse(record)))
                        .collect(),
                    directory: process["foreground"]["cwd"].as_str().map(str::to_string),
                    title: title["title"].as_str().map(str::to_string),
                };
                self.terminals.known.insert(block_id.to_string(), terminal);
            }
        }
        Ok(())
    }

    pub fn panes(&self) -> Vec<Pane> {
        self.terminals.panes()
    }

    /// The events of the next line from the server, or none when `timeout`
    /// passed first, so the caller can run its periodic work and come back.
    pub fn next(&mut self, timeout: Duration) -> Result<Vec<Event>> {
        match self.lines.recv_timeout(timeout) {
            Ok(line) => Ok(self.terminals.fold(&line.context("read a Rex event")?)),
            Err(RecvTimeoutError::Timeout) => Ok(Vec::new()),
            Err(RecvTimeoutError::Disconnected) => Err(anyhow!("Rex closed the event stream")),
        }
    }
}

impl Drop for Rex {
    fn drop(&mut self) {
        let _ = self.stream.kill();
        let _ = self.stream.wait();
    }
}

/// The `rex` command against the local server. A tracker that finds no server
/// waits for one; it never starts one.
fn rex() -> Command {
    let mut command = Command::new("rex");
    command.arg("--autostart=false");
    // A daemon started from a Rex pane must not act as that pane.
    command.env_remove("REX_BLOCK").env_remove("REX_SESSION").env_remove("REX_SERVER");
    command
}

fn call(args: &[&str]) -> Result<Value> {
    let output = rex().args(args).output().context("run rex (is rex on PATH?)")?;
    if !output.status.success() {
        bail!("rex {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
    }
    serde_json::from_slice(&output.stdout).with_context(|| format!("parse the reply to rex {}", args.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn terminal_event(block: &str, name: &str, payload: Value) -> String {
        json!({"type": "session_event", "payload": {"session_id": "session:1", "event": {
            "type": "block_event",
            "payload": {"block_id": block, "creator_name": TERMINAL, "name": name, "payload": payload},
        }}})
        .to_string()
    }

    fn status(state: &str, id: &str) -> Value {
        json!({"id": id, "reason": "report", "record": {
            "state": state, "app": "claude-code", "effective_app": "claude-code",
            "updated_at": "2026-12-09T06:30:17.894715-05:00",
        }})
    }

    fn updated(events: Vec<Event>) -> Pane {
        match events.as_slice() {
            [Event::Updated(pane)] => pane.clone(),
            other => panic!("expected one update, got {other:?}"),
        }
    }

    #[test]
    fn a_pane_is_built_up_from_its_events() {
        let mut terminals = Terminals::default();
        terminals.fold(&terminal_event("block:1", "process_changed", json!({"foreground": {"cwd": "/work/repo"}})));
        terminals.fold(&terminal_event("block:1", "title_changed", json!({"title": " Fix login "})));
        let pane = updated(terminals.fold(&terminal_event("block:1", "program_status_changed", status("working", ""))));
        assert_eq!(pane, Pane {
            pane_id: "block:1".into(),
            agent: Some("claude".into()),
            working: true,
            last_report: Some(1_796_815_817),
            directory: Some("/work/repo".into()),
            title: Some("Fix login".into()),
        });
    }

    #[test]
    fn a_pane_works_while_any_of_its_records_does() {
        let mut terminals = Terminals::default();
        terminals.fold(&terminal_event("block:1", "program_status_changed", status("working", "worker/1")));
        let pane = updated(terminals.fold(&terminal_event("block:1", "program_status_changed", status("idle", ""))));
        assert!(pane.working);
        let removed = json!({"ids": ["worker/1"], "reason": "owner_exited"});
        let pane = updated(terminals.fold(&terminal_event("block:1", "program_status_removed", removed)));
        assert!(!pane.working);
    }

    #[test]
    fn blocked_done_and_unknown_states_are_not_working() {
        let mut terminals = Terminals::default();
        for state in ["blocked", "done", "error", "idle", "a-state-from-the-future"] {
            let pane = updated(terminals.fold(&terminal_event("block:1", "program_status_changed", status(state, ""))));
            assert!(!pane.working, "{state}");
        }
    }

    #[test]
    fn closing_a_pane_or_its_session_ends_it() {
        let mut terminals = Terminals::default();
        for block in ["block:1", "block:2"] {
            terminals.fold(&terminal_event(block, "program_status_changed", status("working", "")));
        }
        let closed = json!({"type": "session_event", "payload": {"session_id": "session:1", "event": {
            "type": "block_closed", "payload": {"block_id": "block:1", "reason": "exit"},
        }}});
        assert_eq!(terminals.fold(&closed.to_string()), vec![Event::Gone("block:1".into())]);
        let destroyed = json!({"type": "session_destroyed", "payload": {"session_id": "session:1"}});
        assert_eq!(terminals.fold(&destroyed.to_string()), vec![Event::Gone("block:2".into())]);
        assert!(terminals.panes().is_empty());
    }

    #[test]
    fn other_events_change_nothing() {
        let mut terminals = Terminals::default();
        for line in [
            json!({"type": "client_joined", "payload": {"client": {}}}).to_string(),
            terminal_event("block:1", "size_changed", json!({"columns": 80})),
            "Error: interrupted".to_string(),
        ] {
            assert!(terminals.fold(&line).is_empty());
        }
    }
}
