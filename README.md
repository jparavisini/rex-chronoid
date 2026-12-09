# rex-chronoid

Reports the time you spend in [Rex](https://www.superlogical.com/rex) into
[Chronoid](https://www.chronoid.app), the macOS time tracker. It keeps two
clocks, because they answer different questions.

**Attention** is the time you spent on a project. It goes to the Chronoid
project the work belongs to, and can be invoiced. Mark the projects you bill for
as billable in Chronoid.

**Agent runtime** is the time a pane's coding agent spends `working`. Panes run
concurrently, so these hours overlap each other and the wall clock. Chronoid
refuses overlapping entries, so they go to a local ledger,
`~/.local/state/rex-chronoid/agent-hours.jsonl`, one JSON object per block, for
your own reports. They are never billable.

## Where each clock comes from

Agent runtime comes from Rex. A program tells Rex what it is doing with the
[Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status),
and Claude Code, Antigravity and OpenCode all do. A pane's clock runs while any
of its status records says `working`.

Attention does not come from Rex, because Rex does not report which pane has
focus: the app keeps its selected session and tab to itself. Your prompts are
the record instead. The prompts you type into every agent form one timeline,
since you can only be writing one at a time. Each prompt claims the time since
the one before it, up to 5 minutes; a prompt after a longer gap claims 2
minutes. The total can never exceed the wall clock. Time you spend on a project
without prompting an agent, such as reading in a browser, is not attention
here. Chronoid tracks that itself while it is running.

Prompts are read from the history files that record the directory with each
prompt: Claude Code (`~/.claude/history.jsonl`) and Antigravity
(`~/.gemini/antigravity-cli/history.jsonl`).

## Requirements

- macOS.
- Rex, with `rex` on your `PATH`.
- [Chronoid](https://www.chronoid.app), running. Entries go to its local MCP
  server on `127.0.0.1:17686` with the bearer token the app writes to
  `~/Library/Application Support/com.vu.Chronoid/`. While Chronoid is closed,
  attention stays pending and is written on a later tick.
- A Rust toolchain, 1.85 or later.
- A project map at `~/.config/chronoid/projects.json`. See below.

## Install

```sh
cargo install --locked --path . --root ~/.local
rex-chronoid install
```

`install` writes a launchd agent that runs `rex-chronoid daemon` at login, from
the executable you ran it with, and starts it. Run it again after you install a
new build. `rex-chronoid uninstall` stops the daemon and removes the agent.

## The project map

`~/.config/chronoid/projects.json` decides which Chronoid project time goes to.
You write it, by hand or with your own sync from an issue tracker. It is only
read here; no Chronoid project is ever created. Create projects in Chronoid
first; its MCP server's `create_project` tool returns the id.

```json
{
  "projects": {
    "acme-website": { "name": "Acme website", "chronoid_id": 101 },
    "widgets-api": { "name": "Widgets API", "chronoid_id": 102 }
  },
  "categories": {
    "internal": 200
  },
  "issues": {
    "ABC-12": "acme-website",
    "ABC-31": "widgets-api"
  },
  "repos": {
    "acme-site": "acme-website",
    "widgets": [
      { "target": "acme-website", "until": "2026-03-01" },
      { "target": "widgets-api", "from": "2026-03-01" }
    ],
    "tooling": "category:internal"
  },
  "personal_paths": ["~/notes", "~/git/personal"]
}
```

All five keys must be present; use `{}` or `[]` for the ones you do not need.

- `projects`: your project keys, each with its name and Chronoid project id.
  A key is any string you like, for example a Linear project id.
- `categories`: Chronoid project ids for work that has a category but no
  project of its own. A target names one as `category:<key>`.
- `issues`: tickets to project keys. The prefixes these tickets use (`ABC`
  above) are the ones looked for in branch names and paths.
- `repos`: a repository's default target, by the repository's directory name.
  Worktrees count as their main repository. A list of entries with `from` and
  `until` dates (`from` inclusive, `until` exclusive) covers a repository that
  served different projects over time.
- `personal_paths`: directories whose time is never recorded, by either clock.

A directory's time goes to:

1. The ticket in its branch or path, for example `ABC-12` in
   `feature/abc-12-login`, through `issues`.
2. Else the repository's default from `repos`.
3. Else nowhere for attention. Agent runtime is recorded as Unassigned.

For agent runtime the directory is that of the pane's foreground process. For
attention it is the directory the agent was in when you typed the prompt.

## How it works

The daemon follows `rex events --all --json`, which carries each pane's program
status, foreground process and title, and reads every pane once when the stream
starts. `working` is edge-triggered into intervals. Every 30 seconds it turns
the prompts typed since the last pass into attention.

A closed interval is banked into a pending block, merged with the last block on
the same project when they are within five minutes of each other, and cut at
local midnight. A block is written once it has been quiet for five minutes;
blocks shorter than a minute are dropped.

Two things stop an agent's clock that its status would leave running:

- **Asleep.** When the daemon finds it did not run for two minutes, the machine
  slept: every clock ends at the last moment the daemon saw.
- **Quiet agent.** An agent that says `working` and has reported nothing for
  fifteen minutes has stopped. A single tool call that runs longer than that
  without a report reads as quiet too. Its clock ends at the last report and
  starts again at the next one.

An attention entry overlays the activity Chronoid tracked underneath it
(`project_overlay`, `unassigned_only`) on a day Chronoid tracked at least as
long as the entry. On a day it tracked less, because it was closed, the entry
stands in for time Chronoid never saw (`offline_gap`).

Each pending block is settled on its own. One Chronoid refuses, or that names a
project the map no longer has, is dropped with a log line. One that overlaps an
existing entry is skipped as already covered. Only a Chronoid that cannot be
reached holds the queue for a later tick.

State lives in `~/.local/state/rex-chronoid/` (or `$XDG_STATE_HOME`):
`state.json` (open intervals, pending blocks), `agent-hours.jsonl`,
`daemon.log`, `daemon.pid`.

## Commands

```sh
rex-chronoid status      # what is being tracked, what is waiting to be written
rex-chronoid daemon      # run it in the foreground
rex-chronoid install     # run it at login
rex-chronoid uninstall
```

## Backfill

Time from before the daemon first ran is rebuilt from the agents' own session
history: Claude Code (`~/.claude/projects`), Codex (`~/.codex/sessions`) and
OpenCode (`~/.local/share/opencode/opencode.db`). The plan stops where the
daemon's own tracking starts, so the two never count the same time. Sessions
are split wherever the agent changed directory, so each stretch is filed under
the repository it was actually in.

- **Agent runtime** is each turn: from your prompt (or the agent waking on its
  own) to its last activity before you spoke again, cut at 15 minutes of
  silence. It goes to the agent hours ledger, like live agent time. Claude Code
  sessions are attributed with the branch their transcript records, not the
  branch the directory is on today. Antigravity keeps no transcript that can
  be read, so its runtime is not rebuilt.
- **Attention** is built from your prompts by the same rule the daemon uses.
  Codex and OpenCode prompts are read from their sessions as well.

A directory that has moved since is attributed at its new place with
`--moved OLD=NEW`. A worktree that has since been removed is attributed through
its repository, the nearest directory that still exists.

```sh
rex-chronoid backfill plan --since 2026-03-01   # read-only; writes backfill-plan.json
rex-chronoid backfill plan --since 2026-03-01 --moved ~/code=~/git
rex-chronoid backfill apply                     # agent runtime only
rex-chronoid backfill apply --attention         # plus the attention left in the plan
```

Review the plan before you apply it. `apply` records each entry as written in
the plan, so re-running it resumes without duplicates. An entry Chronoid
refuses, or whose project the map lacks, stays unwritten and is tried again by
the next `apply`.

## License

MIT. See [LICENSE](LICENSE).
