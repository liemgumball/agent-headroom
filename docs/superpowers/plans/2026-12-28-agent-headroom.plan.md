# agent-headroom Release 1 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Linux service and a Claude Code hook that keep Claude alive when jobs started by an agent use too much memory.

**Architecture:** A pure core decides (class, state, forecast, actions) from plain data and a clock value. A Linux layer reads `/proc` and `/sys` and calls `systemctl` and `busctl`. The daemon connects both every 2 seconds and answers the hook on a Unix socket.

**Tech Stack:** Rust 2024 edition, `serde`, `serde_json`, `toml`, systemd user units, cgroup v2.

**Spec:** `docs/superpowers/specs/2026-12-28-agent-headroom-design.md`

## How to execute this plan

1. Create `~/dev/personal/agent-headroom`, run `git init`, and copy the spec and this plan into its `docs/superpowers/`.
2. Do tasks 1 to 8 in order. Each one ends with passing tests and a commit.
3. Stop after task 8. Installing the service and editing `~/.claude/settings.json` need the user's approval.

## Global Constraints

- Linux only. `src/lib.rs` has `#[cfg(not(target_os = "linux"))] compile_error!("agent-headroom supports only Linux in this release");`. No empty macOS or Windows code.
- Dependencies: `serde` (with `derive`), `serde_json`, `toml`. No others. Threads, no async runtime.
- `src/core/` never reads files, starts programs or reads the clock. Time comes in as `now_s: u64` (monotonic seconds).
- 1 GB is 1024 MB. Config uses GB as decimals (`2.5`), code uses MB as `u64`.
- `dry_run` defaults to `true`. In dry-run mode the daemon only logs: it caps, pauses and stops nothing, and always answers `run`.
- Processes named `claude` or `claude-desktop` are never capped, paused or stopped.
- The hook never prints `allow` or `updatedInput`. On any internal error it exits 0 with no output.
- Service target: under 15 MB of memory and under 1% of one CPU core.
- Tests: `cargo test -j 2 -- --test-threads=2`. Tests that need systemd are `#[ignore]` and run with `--ignored --test-threads=1`. They use `agentheadroomtest.slice`, never `agentheadroom.slice`.
- Before each commit: `cargo fmt --check` and `cargo clippy -j 2 --all-targets -- -D warnings`.
- Code comments explain complex logic only. Do not push.

## Review Focus

1. **MCP servers:** they carry `CLAUDECODE=1` and many are Java. They must never be guarded. Test in task 4.
2. **A guarded job that starts `claude`:** its cap is removed and it is never paused or stopped. Tests in tasks 4 and 5.
3. **A daemon that accepts the connection but does not answer:** the hook must let the command run after 1 second. Test in task 7.
4. **Separators inside quotes:** `git commit -m "fix; cargo build"` is `light`, not `heavy`. Test in task 2.
5. **A process id reused between scan and action:** the new process must not be moved. Test in task 6.

## File Structure

| File | Responsibility |
|---|---|
| `src/lib.rs`, `src/main.rs` | Modules, platform check, command line |
| `src/core/config.rs` | Parse the config, profiles |
| `src/core/classify.rs` | Glob match, command and process classes |
| `src/core/state.rs` | Machine state from rules and time |
| `src/core/admission.rs` | Forecast and reservations |
| `src/core/jobs.rs` | Find new jobs in a process list, choose actions |
| `src/linux/proc.rs` | Read machine state and processes |
| `src/linux/systemd.rs` | Cap, freeze, thaw, stop, list scopes |
| `src/events.rs` | `events.jsonl` with rotation |
| `src/daemon.rs`, `src/hook.rs`, `src/status.rs` | The commands |
| `packaging/agent-headroom.service`, `README.md` | Install material |

---

### Task 1: Config and profiles

**Files:** Create `Cargo.toml`, `.gitignore`, `src/lib.rs`, `src/main.rs`, `src/core/mod.rs`, `src/core/config.rs` (tests inline).

**Interfaces — Produces:**

```rust
pub enum Class { Light, Unknown, Medium, Heavy }            // Ord in this order
pub struct When { pub available_below_mb: Option<u64>, pub swap_over_percent: Option<f64>,
                  pub temp_over_c: Option<f64>, pub for_seconds: u64 }
pub struct StateRules { pub enabled: bool, pub when: Vec<When> }
pub struct States { pub hold: StateRules, pub pause: StateRules, pub stop: StateRules, pub max_frozen_minutes: u64 }
pub struct ClassLimits { pub expected_mb: u64, pub cap_mb: u64 }
pub struct CommandRule { pub pattern: String, pub class: Class, pub expected_mb: Option<u64>, pub cap_mb: Option<u64> }
pub struct Config { pub profile: String, pub dry_run: bool, pub total_cap_mb: u64, pub states: States,
                    pub medium: ClassLimits, pub heavy: ClassLimits, pub commands: Vec<CommandRule> }
impl Config { pub fn parse(text: &str) -> Result<Config, String>; }
impl Default for Config                                      // same as parse("")
```

TOML names are those in the spec, plus `dry_run` (default `true`) and `total_cap_gb` (default 20). Unknown keys are errors. Profile values are the table in the spec's "Defining states". `medium` is 2 GB expected and 4 GB cap, `heavy` is 6 GB and 10 GB.

- [ ] **Step 1: Write the failing tests**

| Test | Input | Assert |
|---|---|---|
| `empty_is_balanced_dry_run` | `""` | profile `balanced`, `dry_run`, pause blocks: under 4096 MB; swap over 80 with under 8192 MB |
| `each_profile_has_spec_values` | `profile = "relaxed"`, then `"strict"` | relaxed pause 2560 MB; strict hold 10240 MB, 85°C for 30 s |
| `when_replaces_only_that_state` | spec's detailed example | hold has 2 blocks (8192 MB; 85°C for 60 s), pause has 1, stop disabled |
| `class_and_command_overrides` | spec's classes example | heavy 8192/12288 MB; second command `expected_mb == Some(5120)`, `cap_mb == None` |
| `rejects_bad_input` | unknown profile; unknown key; empty `when` block; `class = "huge"`; negative GB; `[broken` | each returns `Err` naming the problem |

- [ ] **Step 2: Run** `cargo test -j 2 config -- --test-threads=2`. Expected: compile error, `Config` not found.
- [ ] **Step 3: Implement** `src/core/config.rs`. Use private serde structs with `deny_unknown_fields`, then convert to the public types. `main.rs` prints usage and exits 2 for now.
- [ ] **Step 4: Run the same command.** Expected: 5 passed.
- [ ] **Step 5: Commit** `feat: parse config with profiles and state rules`

---

### Task 2: Command and process classes

**Files:** Create `src/core/classify.rs` (tests inline).

**Interfaces — Consumes:** `Class`, `Config`. **Produces:**

```rust
pub struct Verdict { pub class: Class, pub expected_mb: u64, pub cap_mb: u64 }  // light, unknown: expected 0, cap = heavy cap
pub fn glob_match(pattern: &str, text: &str) -> bool;          // only `*` is special
pub fn classify_command(cfg: &Config, command: &str) -> Verdict;
pub fn classify_process(cfg: &Config, argv: &[String]) -> Verdict;
```

Rules:

1. Split a command on `&&`, `||`, `;`, `|`, `&` and newline, but not inside single or double quotes or after a backslash.
2. From each segment drop leading `NAME=value` words and these wrappers: `rtk`, `sudo`, `time`, `nice`, `nohup`, `env`, `command`, `npx`, `timeout <n>`, `pnpm exec`.
3. Match user rules, then built-in rules, against both the full segment and the segment with its program reduced to the file name.
4. For a process, a shell (`sh`, `bash`, `zsh`, `dash`) is always `unknown`. If the program is `node` or `python3`, skip its options and use the script's file name without `.js`, `.mjs`, `.cjs` or `.py` as the program.
5. The highest class wins. An empty command is `light`.

Built-in programs (each means `name` or `name *`):

- `light`: `git`, `ls`, `grep`, `rg`, `cat`, `head`, `tail`, `echo`, `cd`, `pwd`, `find`, `sed`, `jq`
- `medium`: `tsc`, `eslint`, `vitest`, `jest`, `pytest`, `rsbuild`, `rsbuild-node`
- `heavy`: `gradle`, `gradlew`, `java`, `playwright`, `vite`, `webpack`, `cargo`, `docker run`, `docker build`, `docker compose up`, and the process pattern `*playwright*/cli.js*`

- [ ] **Step 1: Write the failing tests**

| Test | Assert |
|---|---|
| `globs` | `*vitest*--coverage*` matches `npx vitest run --coverage`; `gradle` does not match `gradlew`; `*` matches the empty string |
| `simple_commands` | `git status` light; `tsc -p .` medium; `./gradlew build` heavy with 6144/10240; `./foo.sh` unknown |
| `highest_class_wins` | `cd app && FOO=1 rtk ./gradlew build \| tail -5` heavy; `ls; tsc` medium |
| `quotes_are_not_separators` | `git commit -m "fix; cargo build"` light |
| `wrappers_are_skipped` | `timeout 60 pnpm exec playwright test` heavy |
| `user_rule_first` | with the spec's rules, `npx vitest run --coverage` heavy; `./scripts/import-data.sh x` heavy with expected 5120 |
| `processes` | `["node","/x/node_modules/vitest/vitest.mjs","run"]` medium; `["/opt/jdk/bin/java","-jar","a.jar"]` heavy; `["zsh","-c","./gradlew build"]` unknown |
| `odd_input_does_not_panic` | `""`, `"\""`, `"a \\"`, `"&&;;"` and a 1 MB string all return |

- [ ] **Step 2: Run** `cargo test -j 2 classify -- --test-threads=2`. Expected: compile error.
- [ ] **Step 3: Implement.** `glob_match` must be linear in practice: walk with one saved backtrack position, no recursion.
- [ ] **Step 4: Run again.** Expected: 8 passed.
- [ ] **Step 5: Commit** `feat: classify commands and processes`

---

### Task 3: State and forecast

**Files:** Create `src/core/state.rs`, `src/core/admission.rs` (tests inline).

**Interfaces — Consumes:** `States`, `When`, `Verdict`, `Class`. **Produces:**

```rust
pub struct Reading { pub available_mb: u64, pub swap_used_percent: Option<f64>, pub temp_c: Option<f64> }
pub enum State { Normal, Hold, Pause, Stop }                   // Ord in this order
pub fn when_matches(when: &When, reading: &Reading) -> bool;   // ignores for_seconds; a missing value never matches
pub fn skipped_rules(states: &States, reading: &Reading) -> Vec<String>;
pub struct StateTracker;  impl StateTracker { pub fn new() -> Self; pub fn tick(&mut self, now_s: u64, states: &States, reading: &Reading) -> State; }
pub enum Answer { Run, Wait { reason: String } }
pub struct JobUse { pub first_seen_s: u64, pub used_mb: u64 }
pub struct Admissions;  impl Admissions { pub fn new() -> Self;
    pub fn ask(&mut self, now_s: u64, verdict: &Verdict, reading: &Reading, state: State, states: &States, jobs: &[JobUse]) -> Answer; }
```

- **Reserved memory:** the sum of `expected_mb` of commands admitted in the last 60 s, minus `used_mb` of jobs first seen at or after the oldest of them, never below 0.
- **Forecast reading:** `available_mb - reserved - expected_mb`, floor 0, other values unchanged. Wait if any block of an enabled Pause or Stop matches it.
- `heavy` also waits unless the state is `Normal`. `medium` also waits in `Pause` and `Stop`. `light` and `unknown` always run and reserve nothing.
- Reason text: `"9.0 GB free, this job needs about 6.0 GB. Stop a dev server or retry later."` For a hold by temperature: `"CPU is at 92°C. Retry later."`

- [ ] **Step 1: Write the failing tests**

| Test | Assert (profile `balanced`) |
|---|---|
| `severest_state_wins` | 1000 MB available at t=0 is `Pause`, still 1000 MB at t=30 is `Stop` |
| `timer_restarts` | 1000 MB at t=0, 9000 MB at t=20, 1000 MB at t=31 is `Pause` |
| `full_swap_alone_is_normal` | swap 98%, 17000 MB available is `Normal` |
| `missing_temperature_is_skipped` | `temp_c: None` never holds, and `skipped_rules` names it |
| `spec_forecast_table` | 12 GB: `tsc` and Gradle run. 9 GB: Gradle waits, `tsc` runs |
| `second_build_sees_reservation` | 15 GB: first Gradle runs, second at t=1 waits, second at t=61 runs |
| `reservation_shrinks_with_use` | 15 GB, Gradle admitted at t=0; at t=30 with 10 GB available and a job of 5120 MB: `tsc` runs |
| `medium_runs_in_hold` | state `Hold`, 9 GB: `tsc` runs, Gradle waits |

- [ ] **Step 2: Run** `cargo test -j 2 -- --test-threads=2 state admission`. Expected: compile error.
- [ ] **Step 3: Implement both files.**
- [ ] **Step 4: Run again.** Expected: 8 passed.
- [ ] **Step 5: Commit** `feat: compute machine state and memory forecast`

---

### Task 4: Find agent jobs

**Files:** Create `src/core/jobs.rs` (tests inline).

**Interfaces — Consumes:** `Config`, `classify_process`. **Produces:**

```rust
pub struct Proc { pub pid: u32, pub ppid: u32, pub start: u64, pub name: String, pub argv: Vec<String>,
                  pub anon_mb: u64, pub agent_pid: Option<u32>, pub scope: Option<String> }
// agent_pid: CLAUDE_PID, only when CLAUDECODE=1 is also set. scope: agent-headroom scope it is already in.
pub struct NewJob { pub root: u32, pub members: Vec<(u32, u64)>, pub verdict: Verdict, pub label: String }  // members: pid, start
pub fn is_claude(proc: &Proc) -> bool;                          // name is claude or claude-desktop
pub fn find_new_jobs(cfg: &Config, procs: &[Proc]) -> Vec<NewJob>;
pub fn scopes_with_claude(procs: &[Proc]) -> Vec<String>;
```

Rules:

1. A process is a candidate if it has `agent_pid`, is not `claude`, is in no agent-headroom scope, and its nearest `claude` ancestor (if any) has the pid `agent_pid`.
2. The root of a named job is the topmost candidate in an unbroken chain of candidates whose own class is `medium` or `heavy`. The job takes the highest class in its tree.
3. The root of a large unknown job is the topmost candidate of its chain, if it and its candidate descendants together use more than 2048 MB and none of them is a named job. It gets the `heavy` cap.
4. Members are the root and its candidate descendants. The walk stops at `claude` processes.
5. `label` is the program name and first argument.

- [ ] **Step 1: Write the failing tests** with a helper `p(pid, ppid, name, argv, anon_mb, agent_pid)`

| Test | Process list | Assert |
|---|---|---|
| `build_under_claude` | claude 10 → zsh 11 → java 12 → java 13, marker 10 | one job, root 12, members 12 and 13, heavy |
| `mcp_server_is_ignored` | claude 10 → node 11 → java 12, no `agent_pid` | no jobs |
| `nested_claude_mcp_is_ignored` | claude 10 → zsh 11 → claude 12 → java 13, all with marker 10 | no jobs |
| `detached_daemon_is_found` | java 20 with parent 1, marker 10, claude 10 gone | one job, root 20 |
| `large_unknown` | claude 10 → zsh 11 → import 12 (1500 MB) → import 13 (600 MB) | one job, root 11, cap 10240 |
| `small_unknown_is_ignored` | same with 100 MB each | no jobs |
| `not_agent_is_ignored` | java 30, 9000 MB, no marker | no jobs |
| `already_guarded_is_ignored` | java 12 with a scope | no jobs |
| `claude_inside_scope_is_reported` | claude 14 with scope `agentheadroom-heavy-12-1.scope` | `scopes_with_claude` returns it |
| `parent_cycle_ends` | 40 ↔ 41 as each other's parent | returns |

- [ ] **Step 2: Run** `cargo test -j 2 jobs -- --test-threads=2`. Expected: compile error.
- [ ] **Step 3: Implement.** Build a pid map and a children map once per call.
- [ ] **Step 4: Run again.** Expected: 10 passed.
- [ ] **Step 5: Commit** `feat: find jobs started by an agent`

---

### Task 5: Choose actions

**Files:** Modify `src/core/jobs.rs`.

**Interfaces — Consumes:** `State`. **Produces:**

```rust
pub struct Job { pub scope: String, pub label: String, pub class: Class, pub first_seen_s: u64, pub used_mb: u64,
                 pub frozen_since_s: Option<u64>, pub stopping_since_s: Option<u64>, pub released: bool }
pub enum Action { Freeze(String), Thaw(String), Terminate(String), Kill(String) }
pub struct Policy;  impl Policy { pub fn new() -> Self;
    pub fn decide(&mut self, now_s: u64, state: State, stop_enabled: bool, max_frozen_s: u64, jobs: &[Job]) -> Vec<Action>; }
```

- `released` means the job contains `claude`. It never gets an action.
- `Pause`: freeze the newest running job. `Stop`: terminate the newest job, frozen or not, if no job is already stopping.
- A job that is stopping for 10 s gets `Kill`.
- A job frozen for `max_frozen_s` is terminated in every state, if `stop_enabled`.
- After 30 s of `Normal`, thaw the oldest frozen job.
- At least 10 s between two freezes, and between two thaws, so each one can take effect first.

- [ ] **Step 1: Write the failing tests:** `pause_freezes_newest_then_waits_10s`, `stop_takes_newest_even_if_frozen`, `only_one_stop_at_a_time`, `kill_after_10s`, `frozen_10_minutes_is_stopped`, `stop_disabled_leaves_job_frozen`, `thaw_after_30s_normal_oldest_first`, `released_job_is_never_touched` (states `Pause` and `Stop`, one released job, expect no actions). Each asserts the exact `Vec<Action>`.
- [ ] **Step 2: Run** `cargo test -j 2 jobs -- --test-threads=2`. Expected: compile error.
- [ ] **Step 3: Implement `Policy`.**
- [ ] **Step 4: Run again.** Expected: 18 passed.
- [ ] **Step 5: Commit** `feat: choose pause, resume and stop actions`

---

### Task 6: Linux layer

**Files:** Create `src/linux/mod.rs`, `src/linux/proc.rs`, `src/linux/systemd.rs`, `tests/systemd.rs`, `tests/fixtures/proc/` (recorded samples with no personal data).

**Interfaces — Consumes:** `Reading`, `Proc`, `NewJob`. **Produces:**

```rust
pub struct Machine;  impl Machine { pub fn new(proc_root: &Path, sys_root: &Path) -> Self; pub fn read(&mut self) -> io::Result<Reading>; }
pub struct ProcTable; impl ProcTable { pub fn new(proc_root: &Path, slice: &str) -> Self; pub fn scan(&mut self) -> Vec<Proc>; }
pub struct ScopeInfo { pub scope: String, pub used_mb: u64, pub peak_mb: u64, pub oom_kills: u64, pub frozen: bool }
pub struct Systemd;  impl Systemd { pub fn new(slice: &str) -> Self;
    pub fn prepare(&self, total_cap_mb: u64) -> io::Result<()>;
    pub fn cap(&self, job: &NewJob) -> io::Result<String>;      // returns the scope name
    pub fn release(&self, scope: &str) -> io::Result<()>;       // MemoryMax=infinity, MemorySwapMax=infinity
    pub fn freeze(&self, scope: &str) -> io::Result<()>;  pub fn thaw(&self, scope: &str) -> io::Result<()>;
    pub fn signal(&self, scope: &str, signal: &str) -> io::Result<()>;
    pub fn scopes(&self) -> io::Result<Vec<ScopeInfo>>;  pub fn thaw_all(&self) -> io::Result<()>; }
```

Values:

- Available memory: `MemAvailable`. Temperature: the thermal zone of type `x86_pkg_temp`, else `None`. No swap configured: `swap_used_percent` is `None`.
- Process memory: `RssAnon`. Start: field 22 of `stat`, parsed after the last `)`. Scan only processes of the user's own uid. A process that disappears during the scan is skipped.
- Cache the environment result per `(pid, start)` and read it again when `argv` changes, because a new process first shows its parent's environment.
- Never keep or log environment values, except the number in `CLAUDE_PID`.
- Slice: start it, then `systemctl --user set-property --runtime <slice> MemoryMax=<total> MemorySwapMax=0 CPUWeight=50`.
- Scope name: `agentheadroom-<class>-<pid>-<start>.scope`, with the slice's name as prefix in tests.
- `cap` checks each member's start time again, drops members that changed, and fails if the root changed. Then it runs this call, already tested on this machine, and writes `500` to each member's `oom_score_adj`:

```bash
busctl --user call org.freedesktop.systemd1 /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager \
  StartTransientUnit 'ssa(sv)a(sa(sv))' NAME fail 6 PIDs au COUNT PID... MemoryMax t BYTES \
  MemorySwapMax t 0 Slice s SLICE OOMPolicy s continue CollectMode s inactive-or-failed 0
```

- `scopes` reads the slice's cgroup folder: `anon` in `memory.stat`, `memory.peak`, `oom_kill` in `memory.events`, `frozen` in `cgroup.events`.

- [ ] **Step 1: Write the failing unit tests** on fixtures: `reads_machine_state`, `no_swap_is_none`, `no_sensor_is_none`, `parses_name_with_spaces_and_parens` (`stat` name `a) (b`), `marker_needs_both_variables`, `environment_read_again_after_exec`.
- [ ] **Step 2: Write the failing systemd tests** in `tests/systemd.rs`, all `#[ignore]`:

| Test | Assert |
|---|---|
| `cap_kills_only_the_job` | a `python3` child that takes 600 MB after 2 s, capped at 200 MB, ends by signal 9; the test process lives |
| `freeze_and_thaw` | `frozen` is true, then false |
| `terminate_ends_the_scope` | after `SIGTERM` the scope is gone within 2 s |
| `reused_pid_is_refused` | a `NewJob` with a wrong start time returns `Err`, and the process stays in its old cgroup |
| `release_removes_the_cap` | `memory.max` reads `max` |

- [ ] **Step 3: Run** `cargo test -j 2 -- --test-threads=2`. Expected: compile error.
- [ ] **Step 4: Implement both files.**
- [ ] **Step 5: Run** the same command, then `cargo test -j 2 --test systemd -- --ignored --test-threads=1`. Expected: all pass, and `systemctl --user list-units 'agentheadroomtest*'` is empty.
- [ ] **Step 6: Commit** `feat: add Linux process and systemd layer`

---

### Task 7: Daemon and hook

**Files:** Create `src/events.rs`, `src/daemon.rs`, `src/hook.rs`, `tests/hook.rs`; modify `src/main.rs`.

**Interfaces — Consumes:** everything above. **Produces:**

```rust
pub struct EventLog;  impl EventLog { pub fn open(path: PathBuf) -> io::Result<Self>; pub fn write(&mut self, event: &str, fields: serde_json::Value); }
pub fn socket_path() -> Option<PathBuf>;                       // $AGENT_HEADROOM_SOCKET, else $XDG_RUNTIME_DIR/agent-headroom.sock
pub fn hook::run(input: &str, socket: &Path, limit: Duration, retry: Duration) -> Option<String>;  // Some = deny JSON
pub fn daemon::run(thaw_all_only: bool) -> io::Result<()>;
```

Protocol, one JSON line each way, one request per connection:

| Request | Answer |
|---|---|
| `{"op":"ask","command":"..."}` | `{"answer":"run"}` or `{"answer":"wait","reason":"..."}` |
| `{"op":"refused","command":"...","reason":"..."}` | `{"answer":"ok"}` |
| `{"op":"status"}` | the data shown by task 8 |

**Hook:** reads stdin, connects with a 1 s read and write timeout, asks again every 5 s for up to 300 s, then sends `refused` and prints the deny JSON. The daemon does the classification, so the hook needs no config.

**Paths and test overrides:** config `~/.config/agent-headroom/config.toml` (`AGENT_HEADROOM_CONFIG`), log folder `~/.local/state/agent-headroom` (`AGENT_HEADROOM_STATE_DIR`), slice `agentheadroom.slice` (`AGENT_HEADROOM_SLICE`).

**Daemon loop, every 2 s:** read the machine; scan processes; release scopes that contain `claude`; cap new jobs; run `Policy`; log. The socket thread shares state through one `Mutex`. Never hold it while a `systemctl` or `busctl` call runs.

- Socket file mode is 0600. Remove an old socket file only if nothing answers on it.
- The config is read once at startup. An invalid config means defaults and is logged.
- At startup, adopt existing scopes from `Systemd::scopes()`, and thaw frozen ones.
- `agent-headroom daemon --thaw-all` only thaws and exits. The service file uses it in `ExecStopPost`.
- **Events:** `hold`, `refused`, `cap`, `pause`, `resume`, `stop`, `kill`, `oom_kill`, `job_end` (with peak memory), `release`, `config_error`, `claude_ended`. Each has the time, machine reading, state, `dry_run` and the affected job. Commands are cut to program name and first argument.
- `claude_ended`: a cgroup that held a `claude` or `claude-desktop` process in the last scan holds none now. Log the last reading before it.
- Rotation: above 5 MB, rename to `events.jsonl.1`, replacing the old one.

- [ ] **Step 1: Write the failing tests** in `tests/hook.rs`, with a fake server on a temporary socket:

| Test | Assert |
|---|---|
| `no_service_lets_command_run` | missing socket: `None` |
| `silent_service_lets_command_run` | server accepts and never answers: `None` within 2 s |
| `waits_then_runs` | `wait`, then `run`: `None` |
| `denies_with_reason` | always `wait`, limit 50 ms, retry 10 ms: JSON has `hookEventName` `PreToolUse`, `permissionDecision` `deny` and the reason; no `updatedInput` |
| `bad_input_lets_command_run` | `""`, `not json`, `{}` and a non-Bash tool: `None` |

And inline: `log_rotates_above_5_mb`, `log_cuts_command` (`curl -H "token"` is logged as `curl -H`), `dry_run_always_answers_run`, `invalid_config_uses_defaults`.

- [ ] **Step 2: Run** `cargo test -j 2 -- --test-threads=2`. Expected: compile error.
- [ ] **Step 3: Implement.** Split the loop body into `fn tick(&mut self, now_s: u64)`, so tests can call it.
- [ ] **Step 4: Run again.** Expected: all pass.
- [ ] **Step 5: Restart and safety tests.** `restart_adopts_and_thaws` (`#[ignore]`): freeze a scope in `agentheadroomtest.slice`, start the daemon, and assert that the scope is thawed and listed as a job. `limits_exceeded_touches_only_the_job` (`#[ignore]`): start the daemon with the overrides above, `dry_run = false`, and a pause rule that always matches. Start one marked `sleep` classed as `heavy` by a user rule, and one unmarked `sleep`. Limit the scan to those two pids with the test-only variable `AGENT_HEADROOM_TEST_PIDS`. Both tests are in `tests/systemd.rs`. Assert that the marked one is frozen, the unmarked one is in its old cgroup, and the marked one runs again after the daemon stops with `--thaw-all`.
- [ ] **Step 6: Run** `cargo test -j 2 --test systemd -- --ignored --test-threads=1`. Expected: all pass.
- [ ] **Step 7: Commit** `feat: add daemon and hook`

---

### Task 8: Status, config check and install material

**Files:** Create `src/status.rs`, `packaging/agent-headroom.service`, `README.md`; modify `src/main.rs`.

- `agent-headroom status`: first line is `DRY RUN: nothing is capped, paused or stopped` when it applies. Then state, memory, swap, temperature, skipped rules, jobs (label, class, used and cap memory, running or frozen) and the last 10 events. If the daemon is not running, say so and exit 1.
- `agent-headroom config check`: works without the daemon. Prints errors, the final rules, and the state that applies now without the `for_seconds` delay. Exits 1 on an invalid file.
- Service file: `ExecStart=%h/.local/bin/agent-headroom daemon`, `ExecStopPost=%h/.local/bin/agent-headroom daemon --thaw-all`, `Restart=always`, `RestartSec=2`, `WantedBy=default.target`.
- README: what it does, install, the hook entry (matcher `Bash`, command `agent-headroom hook`, timeout 330), how to turn off dry-run, how to remove it.

- [ ] **Step 1: Write the failing tests:** `status_shows_dry_run_first`, `status_lists_skipped_rules`, `check_reports_invalid_file` (exit code 1), `check_prints_final_rules` (strict profile shows `under 6.0 GB`).
- [ ] **Step 2: Run** `cargo test -j 2 -- --test-threads=2`. Expected: compile error.
- [ ] **Step 3: Implement**, and write the service file and README.
- [ ] **Step 4: Run again.** Expected: all pass.
- [ ] **Step 5: Real check, in dry-run mode, without installing.** Run `cargo run --release -- daemon` in one terminal for 5 minutes. Then check:
  - `agent-headroom status` shows running Gradle or test jobs, and no MCP server and no `claude`.
  - `ps -o rss,cputime -p <pid>` shows under 15 MB, and under 3 s of CPU time.
  - `echo '{"tool_name":"Bash","tool_input":{"command":"./gradlew build"}}' | agent-headroom hook` prints nothing.
- [ ] **Step 6: Commit** `feat: add status, config check and install files`

---

## After task 8: needs the user's approval

1. Install the binary to `~/.local/bin` and enable the service, still in dry-run mode.
2. Add the hook to `~/.claude/settings.json`.
3. After a few days, compare the logged peaks with the expected values, then set `dry_run = false`.
