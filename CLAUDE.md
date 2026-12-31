# agent-headroom

Linux service and Claude Code hook that keep Claude alive when agent jobs use too much memory. Design: `docs/superpowers/specs/2026-12-28-agent-headroom-design.md`. Update it and `README.md` when behavior changes.

**agent-headroom may be live on this machine.** If it is, a bad build in `~/.local/bin` affects all Claude sessions. Install only when the user asks, with the steps in `.claude/skills/install-agent-headroom/SKILL.md`.

## Commands

```bash
cargo test -j 2 -- --test-threads=2                                  # unit and hook tests
cargo test -j 2 --test systemd -- --ignored --test-threads=1         # needs systemd, skipped by default
cargo clippy -j 2 --all-targets -- -D warnings && cargo fmt --check
```

Run all three before a commit. The systemd tests are the only ones that use real groups, limits and kills.

## Layout

- `src/core/`: rules only. No files, processes or clock: time comes in as `now_s`.
- `src/linux/`: `/proc`, cgroups and systemd.
- `src/daemon.rs`: the 2-second loop and the socket. Never hold the lock while a systemd command runs.
- `src/hook.rs`: the Claude Code hook. `src/status.rs`: text for `status`, `log` and `config check`.

## Rules

- The hook fails open: any error lets the command run. It never prints `allow`, only `deny` or a message.
- Never pause, stop or limit Claude or a parent of Claude.
- Tests use `agentheadroomtest.slice`, never `agentheadroom.slice`. Start test processes without `CLAUDECODE`, or the live service takes them.
- The service stays under 1% of one CPU core and 15 MB of memory. Measure after changes to the loop.
- Dependencies are `serde`, `serde_json` and `toml`. Do not add others.
- Never log full command lines, they can hold secrets.
