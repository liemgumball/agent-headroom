---
name: install-headroom
description: Test, build and install headroom on this machine, then check the live service
disable-model-invocation: true
---

Stop at the first step that fails and report it. Do not change `~/.config/headroom/config.toml` or `~/.claude/settings.json`.

1. Run the three commands under "Commands" in `CLAUDE.md`.
2. Show `git status --short`. If there are uncommitted changes, tell the user that they will be installed too.
3. Build and install:

   ```bash
   cargo build --release -j 2 && install -Dm755 target/release/headroom ~/.local/bin/headroom && systemctl --user restart headroom
   ```

   If `packaging/headroom.service` differs from `~/.config/systemd/user/headroom.service`, show the difference and ask before copying it. After a copy, run `systemctl --user daemon-reload` and restart again.
4. Wait 5 seconds, then check:

   ```bash
   systemctl --user is-active headroom; cmp target/release/headroom ~/.local/bin/headroom && echo same; headroom config check; headroom status
   ```

5. Report the commit, the test counts, and if headroom is live or in dry run.
