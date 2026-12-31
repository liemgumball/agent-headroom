# agent-headroom

Keeps Claude Code and Claude Desktop alive during long runs. When a job started by an agent uses too much memory, the job is held, capped, paused or stopped, and Claude keeps running.

**Early version.** It has only run on one laptop so far (Ubuntu 26.04, 48 GB of memory). Start with the dry run.

Linux only for now. It needs systemd and cgroup v2. This is an independent project, not made or supported by Anthropic.

## How it works

- **Hook:** before each Bash command, `agent-headroom hook` asks the service if the command fits in memory. If not, it waits up to 5 minutes (you can change this), then refuses. The agent is told the reason and how to allow the command in the config. If the service does not answer, the command runs.
- **Service:** every 2 seconds, `agent-headroom daemon` finds heavy jobs started by an agent and moves them into a group with a memory cap. If memory gets low, it pauses or stops the newest job that uses 500 MB or more.

It never touches Claude, MCP servers, or programs that an agent did not start.

## Install

Download the latest release (64-bit Intel and AMD only):

```bash
curl -fL https://github.com/liemgumball/agent-headroom/releases/latest/download/agent-headroom-x86_64-linux.tar.gz | tar -xz
```

```bash
install -D agent-headroom/agent-headroom ~/.local/bin/agent-headroom && install -Dm644 agent-headroom/agent-headroom.service ~/.config/systemd/user/agent-headroom.service
```

Or build it from a clone of this repository, with a recent stable Rust:

```bash
cargo build --release -j 2 && install -D target/release/agent-headroom ~/.local/bin/agent-headroom && install -Dm644 packaging/agent-headroom.service ~/.config/systemd/user/agent-headroom.service
```

Start the service:

```bash
systemctl --user daemon-reload && systemctl --user enable --now agent-headroom
```

Then add the hook to `~/.claude/settings.json`, next to the existing `PreToolUse` entries. Use the full path of your home folder:

```json
{
  "matcher": "Bash",
  "hooks": [{ "type": "command", "command": "/home/you/.local/bin/agent-headroom hook", "timeout": 330 }]
}
```

To tell the agent at once why a build was killed or stopped, add the same command under `PostToolUseFailure` too, with `"timeout": 10`. Without it, the agent is told at its next Bash command.

## Dry run

agent-headroom starts in dry-run mode: it only logs what it would do. Look at it for a few days:

```bash
agent-headroom status
```

Then set `dry_run = false` in the config. If you turn dry run on again later, jobs that already have a memory cap keep it until they end.

## Config

`~/.config/agent-headroom/config.toml`. All settings are optional. agent-headroom uses a change within about 2 seconds, without a restart. If the file is invalid, `agent-headroom status` says so and the last valid settings stay active.

```toml
dry_run = true         # false turns agent-headroom on
profile = "balanced"   # relaxed, balanced or strict
total_cap_gb = 20      # all jobs together
wait_minutes = 5       # 0 to 60, how long a command waits before it is refused
stop_after_minutes = 10  # how long a job stays paused before it is stopped

[classes.heavy]
expected_gb = 6
cap_gb = 10

# Your own rules for commands. The first match wins.
[[commands]]
match = "./scripts/import-data.sh*"
class = "heavy"        # light, unknown, medium or heavy
expected_gb = 5

# Your own rules for a state replace those of the profile.
# Conditions in one block: all must be true. Several blocks: one is enough.
[[states.pause.when]]
swap_over_percent = 75
available_below_gb = 6

[states.hold]
max_wait_minutes = 5     # same as wait_minutes, and wins if both are set

[states.stop]
max_frozen_minutes = 10  # same as stop_after_minutes, and wins if both are set
# enabled = false        # never stop a job
```

For a wait above 5 minutes, also raise the hook's `timeout` in `~/.claude/settings.json`. It is in seconds and must be 30 or more above the wait. Otherwise Claude Code gives up on the hook first and the command runs.

The built-in GB values are for machines with 40 GB of memory or more. On a smaller machine they get smaller in the same proportion: with 16 GB, new heavy jobs are held under 2.4 GB of free memory instead of 6, and all jobs together get 8 GB instead of 20. The cap of one job only shrinks when it is above the cap of all jobs. Values you set yourself are used as they are.

`agent-headroom config check` prints the final rules and the state that applies now.

`agent-headroom log` shows the last 1000 events in plain words. In a terminal it uses colors: red for problems, yellow for waits and pauses, green for continued jobs, grey for the rest. Set `NO_COLOR=1` to turn them off. The raw log, with all details, is `~/.local/state/agent-headroom/events.jsonl`.

## Limits

- "Used up to" in the log is measured every 2 seconds, so a shorter peak can be missed. Cached files are not counted, and memory shared by worker processes is counted once.
- A job can use memory freely for up to 2 seconds before it is capped.
- It finds agent jobs by the environment variables `CLAUDECODE` and `CLAUDE_PID`, which Claude Code sets. If a new version stops setting them, agent-headroom finds no jobs. After an update, check that `agent-headroom status` still shows your builds.
- The CPU temperature is read from the Intel sensor `x86_pkg_temp`. On other CPUs the temperature rules are skipped.
- Docker containers are not capped. The hook only checks if there is enough memory to start them.
- Stopping a shared Gradle daemon stops the builds of all sessions that use it.
- GNOME shows "Application Stopped" when a job reaches its cap, even if the machine has enough memory.

## Remove

Remove the hook from `~/.claude/settings.json`, then:

```bash
systemctl --user disable --now agent-headroom && rm ~/.local/bin/agent-headroom ~/.config/systemd/user/agent-headroom.service
```

## Tests

```bash
cargo test -j 2 -- --test-threads=2
```

```bash
cargo test -j 2 --test systemd -- --ignored --test-threads=1
```

The second command needs a systemd user session, so it does not run on GitHub.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), as you prefer. Contributions are accepted under both.
