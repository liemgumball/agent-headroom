# agent-headroom: design

Status: approved on 2026-12-28. Release 1 is Linux only.

## Why

Long unattended Claude Code and Claude Desktop runs can die when the machine runs out of memory. One heavy build should not be able to take down the agent that started it.

## Goals

- Claude stays alive when a job started by an agent uses too much memory.
- Medium and heavy jobs start only when the machine has room for them. Heavy jobs also wait when the CPU is too hot.
- The agent gets a clear reason when a command is refused.
- Every action, and every sudden end of Claude, is logged with the machine state at that time.

## Non-goals

- No limits on programs that an agent did not start.
- No control of memory inside Docker containers. They run outside the user's process groups.
- No GUI, no fan or CPU frequency control, no automatic deletion of files.
- Linux without systemd or cgroup v2.
- The same strength of protection on every platform. See "Platforms".

## Must never happen

- The tool kills Claude, the desktop, or a program that an agent did not start.
- A bug in the tool blocks all agent commands.
- The tool weakens existing permission rules or hooks.

## Decisions

Decided by the user: a background service plus a Claude Code hook, written in Rust. States can be defined in a simple way and in a detailed way. The tool supports several platforms.

Everything else in this document is a proposal.

## Approaches

| Approach | Trade-off | Result |
|---|---|---|
| Hook only | Smallest, but blind between commands | Rejected |
| Service + hook | Covers the whole run, two parts to maintain | **Chosen by the user** |
| Service only | Acts late, and the agent does not know why a command died | Rejected |

There are two ways to apply the memory cap:

| Approach | Trade-off | Result |
|---|---|---|
| Hook rewrites the command to start it with a cap | Cap applies from the first moment. Conflicts with the `rtk` hook, which also rewrites commands. Permission rules see the changed command, so deny rules could stop matching. Misses Gradle daemons that already run | Rejected |
| Service moves the running job into a capped group | No command is changed. Also covers Gradle daemons. The job is uncapped until the next scan | **Proposed** |

## How it works

```text
agent wants to run a command
        |
   hook: which class?
        |-- light ----------> run
        |-- unknown --------> run, service measures it
        |-- medium, heavy --> ask service:
                              "if this job takes its expected memory,
                               is the machine still safe?"
                                 | yes --> run
                                 | no  --> wait up to 5 min,
                                           then refuse with a reason
        |
   service moves medium, heavy and large unknown jobs into capped groups
        |
   service watches; pauses or stops jobs if memory gets low
```

One binary, `agent-headroom`, with four commands:

| Command | Purpose |
|---|---|
| `agent-headroom daemon` | The service. Runs as a systemd user service with `Restart=always` |
| `agent-headroom hook` | Called by Claude Code before each Bash command (`PreToolUse`) |
| `agent-headroom status` | Shows machine state, guarded jobs and recent events |
| `agent-headroom log` | Shows the last 1000 events in plain words, grouped by day |
| `agent-headroom config check` | Validates the config, prints the final rules and the current state |

### Platforms

The tool has a shared core and one small layer per platform. The core holds command classes, forecast, states, config, log and hook logic. It contains no platform code, so it behaves the same everywhere.

Each platform layer provides five things:

1. Read machine state: available memory, swap, temperature.
2. List the user's processes with parent, memory use, command line and the agent markers.
3. Cap a job.
4. Pause, resume and stop a job.
5. Run in the background and accept requests from the hook.

| | Linux | macOS | Windows |
|---|---|---|---|
| Cap | cgroup: enforced by the kernel | No kernel cap for a group of processes. The service measures the job and stops it when it is over the cap | Job Object: memory requests over the cap fail |
| Pause | cgroup freeze | `SIGSTOP` / `SIGCONT` | Suspend the threads of each process |
| Temperature | Yes | Not without admin rights | Not reliable |
| Swap rules | Yes | No fixed swap size, so percent rules do not apply | Uses the page file |
| Background service | systemd user service | launchd agent | Scheduled task at logon |
| Hook connection | Unix socket | Unix socket | Named pipe |
| Checked | Yes, on this machine | No | No |

macOS and Windows entries come from general knowledge of these systems. Each needs a small test before its layer is built.

If a platform cannot read a value, rules that use it are skipped. `agent-headroom config check` and `agent-headroom status` say which rules are skipped, so the user never believes a limit is active when it is not.

macOS gives weaker protection than Linux: a job that grows very fast can fill memory between two scans.

**Order:**

| Release | Platform | Reason |
|---|---|---|
| 1 | Linux | The problem happens here, and the key parts are already checked |
| 2 | macOS | Close to Linux: same signals, sockets and shell |
| 3 | Windows | Most different: other process model, paths and shell |

Release 1 keeps the core separate from the Linux code, but adds no empty macOS or Windows code. The build fails with a clear message on platforms that are not supported yet.

The sections below describe Linux where they name systemd, cgroups or `/proc`.

### Command classes

A command is not only "heavy" or "not heavy". Each command gets a class with an expected memory use and a cap:

| Class | Default examples | Expected | Cap | Before start |
|---|---|---|---|---|
| `light` | `git`, `ls`, `grep`, `cat` | - | - | Always runs |
| `medium` | `tsc`, `eslint`, Vitest, Jest, `pytest` | 2 GB | 4 GB | Runs if the forecast is safe |
| `heavy` | Gradle, Java, Playwright, Vite, webpack, `cargo` (but `cargo fmt` is `light`) | 6 GB | 10 GB | Runs if the forecast is safe and the state is Normal |
| `unknown` | Everything else | - | 10 GB once it is large | Runs, then the service measures it |

**Forecast.** The service subtracts the expected memory from the available memory and checks the Pause and Stop rules with the result. If one matches, the command waits. Rules with a swap condition are left out here, because swap often stays full after memory is free again. They still count for the current state. Example with `balanced`, where Pause starts under 4 GB:

| Available | Command | Forecast | Result |
|---|---|---|---|
| 12 GB | `tsc` (2 GB) | 10 GB | Runs |
| 12 GB | `./gradlew build` (6 GB) | 6 GB | Runs |
| 9 GB | `./gradlew build` (6 GB) | 3 GB | Waits |
| 9 GB | `tsc` (2 GB) | 7 GB | Runs |

For 60 seconds after a job starts, its unused expected memory stays reserved. If no job shows up within 10 seconds, or the job ends, the reservation ends too. Without this, two builds that start together would both see the same free memory.

**Unknown commands** are judged by what they do, not by their name. If an agent process and its children use more than 2 GB, the service guards them like a `heavy` job. This covers scripts and tools that no rule names.

If a command line has several commands, the highest class wins: `heavy`, `medium`, `unknown`, `light`.

The user can change classes and add rules. More specific rules go first, because the first match wins:

```toml
[classes.heavy]
expected_gb = 8
cap_gb = 12

[[commands]]
match = "*vitest*--coverage*"
class = "heavy"

[[commands]]
match = "./scripts/import-data.sh*"
class = "heavy"
expected_gb = 5   # only for this command
```

User rules are checked before the built-in rules. The log records the highest memory use of each guarded job, so the user can correct the expected values. It is measured every 2 seconds and does not count cached files, because Linux can free them.

### Hook

1. Read the hook JSON from stdin.
2. Find the class. For `light` and `unknown`, exit 0 with no output.
3. Otherwise ask the service through a Unix socket in `$XDG_RUNTIME_DIR`.
4. If the service says wait, ask again every 5 seconds for up to `max_wait_minutes` (default 5).
5. If the limit is still exceeded, return `permissionDecision: "deny"` with a reason, for example: "3 GB free. Stop a dev server or retry later." The text also says that this is an automatic check and how to allow the command in the config.

The hook never returns `allow` and never changes the command. If the service does not answer, the hook lets the command through. The hook timeout in `settings.json` is 330 seconds.

### Finding agent jobs

Every 2 seconds the service scans the user's processes. A process is guarded when all are true:

- Its environment contains `CLAUDECODE=1` and `CLAUDE_PID`. Both stay there for detached processes such as Gradle daemons. MCP servers have `CLAUDECODE=1` but not `CLAUDE_PID`, so they are never guarded.
- If one of its parents is a `claude` process, `CLAUDE_PID` is the id of the nearest one. This excludes the MCP servers of a nested `claude -p`, which inherit the outer value.
- Its command line matches a `medium` or `heavy` rule, or it and its children use more than 2 GB.

Processes named `claude` or `claude-desktop` are always excluded, including nested `claude -p` workers. A process that is a parent of a `claude` process is never guarded either. If a guarded job starts a `claude` process, the service moves that job out of its capped group and never pauses or stops it. It checks this again right before each pause and stop.

The hook also checks `docker run`, `docker build` and `docker compose up` as `heavy` before they start, but the service cannot cap containers.

### Capping a job

The service puts a guarded process and its children into a new systemd scope, using `StartTransientUnit` with the existing process ids. All scopes are in `agentheadroom.slice` (no dash, because systemd would put `agent-headroom.slice` inside `agent.slice`).

| Limit | Default |
|---|---|
| Memory per job | Cap of its class: 4 GB or 10 GB |
| Memory for all guarded jobs | 20 GB |
| Swap per job | 0, so a job over its cap ends instead of filling the swap |
| CPU | Lower weight than the desktop, no hard limit |
| `oom_score_adj` | 500, so the kernel picks these jobs before Claude |

The scope uses `OOMPolicy=continue`, so systemd does not stop the rest of the job when the kernel kills one process in it.

10 GB for `heavy` is chosen because one Gradle build on this machine already used about 7 GB.

### When memory gets low

The conditions below are the `balanced` profile, which is the default. The user can change them, see "Defining states".

| State | Condition | Action |
|---|---|---|
| Normal | Otherwise | Run |
| Hold | Under 6 GB available, swap over 70% with under 10 GB available, or CPU package at 90°C or more for 30 s | Hook holds new `heavy` commands. `medium` still runs if its forecast is safe |
| Pause | Under 4 GB available | Freeze the newest guarded job that uses 500 MB or more. `medium` and `heavy` commands wait |
| Stop | Under 2 GB for 30 s, or a job has been frozen for 10 min | Stop the newest guarded job that is frozen or uses 500 MB or more: `SIGTERM`, then `SIGKILL` after 10 s |

- Frozen jobs resume when the state is Normal again for 30 seconds.
- Pausing stops memory growth but does not free memory. That is why the Stop step exists.
- A frozen job must be thawed before `SIGTERM`, or it cannot react.
- Swap alone never triggers an action in the built-in profiles. On this machine swap was 98% full while 17 GB of memory was still available, which is not an emergency.
- The built-in Pause rules do not use swap. With swap always full, such a rule paused builds at 8 GB available, and the 10-minute limit would then have stopped them.
- Swap limits stay below 90%, the `systemd-oomd` swap limit on this machine.
- If the service restarts, it finds existing scopes in `agentheadroom.slice` and thaws any that should not be frozen. `ExecStopPost` thaws all of them.

### Defining states

The user can choose a profile, write detailed rules, or combine both. Everything is in `~/.config/agent-headroom/config.toml`.

**Simple: choose a profile.** One line is enough. The two times are optional:

```toml
profile = "strict"
wait_minutes = 5         # how long a command waits before it is refused
stop_after_minutes = 10  # how long a job stays paused before it is stopped
```

The detailed settings `max_wait_minutes` and `max_frozen_minutes` win over these two.

| Profile | Use when | Hold | Pause | Stop |
|---|---|---|---|---|
| `relaxed` | You are at the machine and want speed | Under 4 GB, or 95°C for 30 s | Under 2.5 GB | Under 1 GB for 30 s |
| `balanced` (default) | Normal use | Under 6 GB, swap over 70% with under 10 GB, or 90°C for 30 s | Under 4 GB | Under 2 GB for 30 s |
| `strict` | Overnight runs | Under 10 GB, swap over 60% with under 14 GB, or 85°C for 30 s | Under 6 GB | Under 3 GB for 30 s |

GB values mean available memory. The built-in ones are for 40 GB of memory or more, and get smaller in proportion on a smaller machine. All profiles stop a job that has been frozen for 10 minutes.

**Detailed: write rules for a state.** The profile fills in every state that has no rules of its own:

```toml
profile = "balanced"

# Hold when memory is low OR the CPU is hot
[[states.hold.when]]
available_below_gb = 8

[[states.hold.when]]
temp_over_c = 85
for_seconds = 60

# Pause when swap is high AND memory is low
[[states.pause.when]]
swap_over_percent = 75
available_below_gb = 6

# Never stop a job
[states.stop]
enabled = false
```

- Inside one `when` block, all conditions must be true.
- If a state has several `when` blocks, one true block is enough.
- Writing `when` blocks for a state replaces all profile conditions of that state.

| Setting | Where | Meaning |
|---|---|---|
| `available_below_gb` | `when` | Available memory is below this value |
| `swap_over_percent` | `when` | Used swap is above this value |
| `temp_over_c` | `when` | CPU package temperature is above this value |
| `for_seconds` | `when` | The block must stay true for this long. Default 0 |
| `enabled` | state | `false` turns the state off |
| `max_wait_minutes` | `states.hold` | Refuse a command after it has waited this long, 0 to 60. Default 5. Above 5, the hook timeout in `settings.json` must be raised too |
| `max_frozen_minutes` | `states.stop` | Stop a job after it has been frozen this long. Default 10 |

The states and their actions are fixed: `hold`, `pause` and `stop`. If several states match, the most severe one wins: stop, then pause, then hold. The rules in "Must never happen" cannot be configured.

If `stop` is off, frozen jobs stay frozen until memory recovers or the user acts.

**Checking the result.** `agent-headroom config check` validates the file, prints the final rules and shows which state applies now. The service uses an edited file within about 2 seconds, without a restart.

### Configuration and log

- `~/.config/agent-headroom/config.toml` (Linux path, other platforms use their usual config folder): profile, state rules, classes and command rules. A missing file means defaults. If the file is invalid at startup, the service reports it and uses defaults. After an invalid edit, it keeps the last valid settings.
- `~/.local/state/agent-headroom/events.jsonl`: one line per hold, refusal, cap, pause, resume, stop and kernel kill, with memory, swap, temperature and the affected job. Rotated at 5 MB. When a job is stopped or loses a process at its limit, the agent that started it is told once, through the hook: after its failed command, or at its next Bash command. Other sessions are told about a shared Gradle daemon when one of their commands fails. Command lines are cut to the program name and first argument. Short options, URLs and text after `=` are left out, because they can hold secrets.
- When a Claude process group disappears, the service logs the last known machine state.

### Rust

Dependencies: `serde`, `serde_json`, `toml`. On Linux the service calls `busctl` and `systemctl` instead of using a D-Bus library. The macOS and Windows layers will need a system API crate, such as `libc` or `windows-sys`. It uses threads, not an async runtime. Target for the service: under 15 MB of memory and under 1% of one CPU core.

## What was checked on this machine

| Check | Result |
|---|---|
| Process over its cap | Only that process died (exit 137), the parent stayed alive |
| Moving a running process into a capped scope | Works without root, and the cap is enforced |
| Freeze and thaw of a user scope | Works without root |
| `CLAUDECODE=1` on Gradle daemon, its worker and Postgres | Present |
| `CLAUDECODE=1` on the three `claude` processes checked | Not present |
| `CLAUDE_PID` on processes with `CLAUDECODE=1` | Present on all 24 command processes, on none of the 72 MCP server processes |
| Combining rewritten commands from several hooks | Not documented by Claude Code |

## Cause of the past crashes: not confirmed

- The kernel killed four processes for low memory since boot. Two were tests for this design. The other two are not identified.
- GNOME shows an "Application Stopped" popup from `gnome-settings-daemon` after a low-memory kill. The popup at 15:45 on 2026-12-28 matches a test for this design. GNOME reported that kill; the kernel did it.
- Claude's network process ended today at 10:26 and 15:37 with signal 15, a normal stop request. A low-memory kill uses signal 9. Something asked Claude to close, and the log does not say what.
- GNOME processes are not large: `gnome-shell` used about 400 MB. This does not rule out GNOME as the sender of the stop request.
- About 7 GB in `/tmp` belongs to Claude session folders. `/tmp` is stored in RAM or swap.

This tool protects against low memory. It does not prevent a stop request from another program, but the event log shows whether memory was low at that time.

## Known limits

- GNOME shows the "Application Stopped" popup when a job hits its cap, even if the machine has enough memory.
- A job can use memory freely for up to about 2 seconds before it is capped.
- An unknown command is not held before it starts, and is capped only after it uses more than 2 GB.
- A Gradle daemon always gets the `heavy` cap, whatever class the `gradlew` command has, because it is a separate shared process.
- Expected memory values are estimates. A wrong value makes a job wait too long or start too early.
- Memory used before the move does not count towards the cap.
- A Gradle daemon can serve several sessions. Stopping it stops the builds of all of them.
- Only Bash commands are checked before they start. Heavy processes started by other tools are capped only if they carry both agent markers.

## Testing

- The core runs against a fake platform layer in tests, so its tests pass on every platform.
- Each platform layer is tested on a real system of that platform before release.
- Unit tests: class matching, forecast and reservation, state changes, each profile, detailed rules that override a profile, invalid config and hook JSON, using recorded `/proc` samples.
- Integration tests with small jobs: cap kills only the job, freeze and resume, service restart with a frozen job, and service down means the command still runs.
- Safety test: with limits set so that everything is over them, no unguarded process is touched.
- Dry-run mode (`dry_run = true`) logs actions without doing them. It is the default for the first days of use.

## Left to the builder

Module layout, socket message format, exact text of messages, and log rotation details.

## Location

Proposed repository: `~/dev/personal/agent-headroom`. Installing the service and adding the hook to `~/.claude/settings.json` are separate steps that need the user's approval.
