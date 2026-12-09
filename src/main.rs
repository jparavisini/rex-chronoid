mod agent_hours;
mod attention;
mod backfill;
mod chronoid;
mod clock;
mod launchd;
mod ledger;
mod log;
mod map;
mod paths;
mod rex;
mod state;
mod tracker;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use state::State;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracker::Tracker;

/// How often the daemon runs its periodic work, however busy Rex is.
const TICK: i64 = 30;
/// How long the daemon waits for an event before it checks whether to stop.
const POLL: Duration = Duration::from_secs(1);
/// A pause this long between two passes through the event loop means the
/// process was suspended: the machine slept. Nothing that was open then was
/// being worked on.
const SLEPT_AFTER: i64 = 120;
/// How long to wait before following Rex again after the stream ends.
const RECONNECT: Duration = Duration::from_secs(15);

#[derive(Parser)]
#[command(about = "Report time spent in Rex into Chronoid", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Track time and write Chronoid entries until stopped.
    Daemon,
    /// Show what is being tracked and what is waiting to be written.
    Status,
    /// Run the daemon at login, from this executable, and start it now.
    Install,
    /// Stop the daemon and no longer run it at login.
    Uninstall,
    /// Rebuild time from before the daemon ran, out of agent session history.
    Backfill {
        #[command(subcommand)]
        step: BackfillStep,
    },
}

#[derive(Subcommand)]
enum BackfillStep {
    /// Reconstruct agent runtime and attention into a plan file for review.
    Plan {
        /// First day to rebuild, as YYYY-MM-DD.
        #[arg(long)]
        since: String,
        /// A directory that has since moved, as OLD=NEW, so history recorded
        /// under OLD is attributed at NEW. Repeat for several.
        #[arg(long, value_name = "OLD=NEW")]
        moved: Vec<String>,
    },
    /// Write the plan's entries. Agent runtime only, unless --attention says
    /// the reviewed attention should go to Chronoid too.
    Apply {
        #[arg(long)]
        attention: bool,
    },
}

static STOPPING: AtomicBool = AtomicBool::new(false);

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Daemon => daemon(),
        Command::Status => status(),
        Command::Install => launchd::install(),
        Command::Uninstall => launchd::uninstall(),
        Command::Backfill { step: BackfillStep::Plan { since, moved } } => {
            let format = time::macros::format_description!("[year]-[month]-[day]");
            let since = time::Date::parse(&since, format).context("--since must be YYYY-MM-DD")?;
            let moved = moved
                .iter()
                .map(|pair| backfill::Move::parse(pair))
                .collect::<Result<Vec<_>>>()?;
            backfill::plan(since, &moved)
        }
        Command::Backfill { step: BackfillStep::Apply { attention } } => backfill::apply(attention),
    }
}

fn daemon() -> Result<()> {
    std::fs::create_dir_all(paths::state_dir()).context("create the state directory")?;
    std::fs::write(paths::pid_file(), std::process::id().to_string()).context("write the pid file")?;
    install_signal_handlers();

    let mut tracker = Tracker::new(State::load()?, map::Map::load()?);
    tracker.close_stale();
    // From here on time is the daemon's; before it, the backfill's.
    tracker.state.tracking_since.get_or_insert_with(clock::now);
    tracker.state.save()?;
    log::line("daemon started");

    let mut last_error = String::new();
    while !STOPPING.load(Ordering::Relaxed) {
        if let Err(error) = follow(&mut tracker) {
            // Rex can be closed for days. Say so once, not every retry.
            let error = format!("{error:#}");
            if error != last_error {
                log::line(format!("following Rex again after: {error}"));
                last_error = error;
            }
            tracker.close_stale();
            let _ = tracker.state.save();
            let retry_at = std::time::Instant::now() + RECONNECT;
            while !STOPPING.load(Ordering::Relaxed) && std::time::Instant::now() < retry_at {
                std::thread::sleep(POLL);
            }
        }
    }

    let now = clock::now();
    let panes: Vec<String> = tracker.state.open.keys().cloned().collect();
    for pane_id in panes {
        tracker.forget(&pane_id, now);
    }
    tracker.flush_all(now);
    tracker.state.last_seen = Some(now);
    tracker.state.save()?;
    log::line("daemon stopped");
    let _ = std::fs::remove_file(paths::pid_file());
    Ok(())
}

/// One connection's worth of tracking. Returns on any stream error so the
/// caller can reconnect; a Rex restart is not a reason to lose the day.
fn follow(tracker: &mut Tracker) -> Result<()> {
    let mut rex = rex::Rex::connect()?;
    let now = clock::now();
    for pane in rex.panes() {
        tracker.apply(&pane, now);
    }
    tracker.state.last_seen = Some(now);
    periodic(tracker, now)?;
    let mut next_tick = now + TICK;

    while !STOPPING.load(Ordering::Relaxed) {
        let events = rex.next(POLL)?;
        let now = clock::now();
        let paused = now - tracker.state.last_seen.unwrap_or(now);
        if paused > SLEPT_AFTER {
            // The caller closes everything at the last moment seen.
            anyhow::bail!("nothing ran for {}: the machine slept", clock::duration(paused));
        }
        tracker.state.last_seen = Some(now);
        for event in events {
            match event {
                rex::Event::Updated(pane) => tracker.apply(&pane, now),
                rex::Event::Gone(pane_id) => tracker.forget(&pane_id, now),
            }
        }
        if now >= next_tick {
            periodic(tracker, now)?;
            next_tick = now + TICK;
        }
    }
    Ok(())
}

fn periodic(tracker: &mut Tracker, now: i64) -> Result<()> {
    tracker.tick(now);
    let unread = match (tracker.state.last_prompt, tracker.state.tracking_since) {
        (Some(last), _) => last + 1,
        (None, since) => since.unwrap_or(now),
    };
    tracker.attend(&attention::typed_prompts(unread));
    tracker.flush(now);
    tracker.state.save()?;
    // Writing can take a while; the sleep check measures time spent waiting.
    tracker.state.last_seen = Some(clock::now());
    Ok(())
}

fn status() -> Result<()> {
    let state = State::load()?;
    match running_daemon() {
        Some(pid) => println!("daemon running (pid {pid})"),
        None => println!("daemon not running"),
    }
    if let Some(since) = state.tracking_since {
        println!("tracking since {}", clock::to_iso(since)?);
    }

    let now = clock::now();
    println!("\nAgents working now:");
    let mut working = false;
    for (pane_id, open) in &state.open {
        if let Some(since) = open.agent_since {
            working = true;
            println!(
                "  {:20} {:>7}  {} ({pane_id})",
                open.project,
                clock::duration(now - since),
                open.title.as_deref().unwrap_or("-")
            );
        }
    }
    if !working {
        println!("  none");
    }

    println!("\nWaiting to be written:");
    if state.pending.is_empty() {
        println!("  nothing");
    }
    for block in &state.pending {
        println!(
            "  {:9} {:20} {:>7}  {}",
            block.clock.label(),
            block.project,
            clock::duration(block.seconds()),
            block.title()
        );
    }

    let agent_hours = std::fs::read_to_string(agent_hours::path()).unwrap_or_default().lines().count();
    println!("\nAgent hours recorded: {agent_hours} blocks in {}", agent_hours::path().display());
    println!("Project map: {}", map::path().display());
    println!("Log: {}", paths::log_file().display());
    Ok(())
}

fn running_daemon() -> Option<u32> {
    let pid: i32 = std::fs::read_to_string(paths::pid_file()).ok()?.trim().parse().ok()?;
    // Signal 0 asks whether the process is there without touching it.
    (unsafe { libc::kill(pid, 0) } == 0).then_some(pid as u32)
}

fn install_signal_handlers() {
    extern "C" fn stop(_: libc::c_int) {
        STOPPING.store(true, Ordering::Relaxed);
    }
    unsafe {
        libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
    }
}
