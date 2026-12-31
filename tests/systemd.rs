//! These tests use the real systemd user manager, in their own slice:
//! `cargo test --test systemd -- --ignored --test-threads=1`

use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use agent_headroom::core::classify::Verdict;
use agent_headroom::core::config::Class;
use agent_headroom::core::jobs::NewJob;
use agent_headroom::daemon::{Daemon, Settings};
use agent_headroom::linux::proc::read_stat;
use agent_headroom::linux::systemd::{ScopeInfo, Systemd};

const SLICE: &str = "agentheadroomtest.slice";

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(program: &str, args: &[&str]) -> Killed {
    Killed(
        Command::new(program)
            .args(args)
            // a running agent-headroom service must not take the process
            .env_remove("CLAUDECODE")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

fn job(pid: u32, cap_mb: u64) -> NewJob {
    let start = read_stat(Path::new(&format!("/proc/{pid}"))).unwrap().1;
    NewJob {
        root: pid,
        members: vec![(pid, start)],
        verdict: Verdict {
            class: Class::Heavy,
            expected_mb: 100,
            cap_mb,
        },
        label: "test".into(),
    }
}

fn systemd() -> Systemd {
    let systemd = Systemd::new(SLICE).unwrap();
    systemd.prepare(4096).unwrap();
    systemd
}

fn cgroup(pid: u32) -> String {
    fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap()
}

fn info(systemd: &Systemd, scope: &str) -> Option<ScopeInfo> {
    systemd.scopes().into_iter().find(|s| s.scope == scope)
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(8);
    while !done() {
        assert!(Instant::now() < end, "timeout: {what}");
        sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "needs systemd"]
fn cap_kills_only_the_job() {
    let systemd = systemd();
    let mut child = start(
        "python3",
        &[
            "-c",
            "import time; time.sleep(2); x = bytearray(600 << 20); time.sleep(30)",
        ],
    );
    let scope = systemd.cap(&job(child.0.id(), 200)).unwrap();
    assert!(cgroup(child.0.id()).contains(&format!("{SLICE}/{scope}")));
    let adj = fs::read_to_string(format!("/proc/{}/oom_score_adj", child.0.id())).unwrap();
    assert_eq!(adj.trim(), "500");
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
}

#[test]
#[ignore = "needs systemd"]
fn freeze_and_thaw() {
    let systemd = systemd();
    let child = start("sleep", &["30"]);
    let scope = systemd.cap(&job(child.0.id(), 200)).unwrap();
    assert!(!info(&systemd, &scope).unwrap().frozen);
    systemd.freeze(&scope).unwrap();
    assert!(info(&systemd, &scope).unwrap().frozen);
    systemd.thaw_all().unwrap();
    assert!(!info(&systemd, &scope).unwrap().frozen);
    systemd.freeze(&scope).unwrap();
    systemd.thaw(&scope).unwrap();
    assert!(!info(&systemd, &scope).unwrap().frozen);
}

#[test]
#[ignore = "needs systemd"]
fn terminate_ends_the_scope() {
    let systemd = systemd();
    let mut child = start("sleep", &["30"]);
    let scope = systemd.cap(&job(child.0.id(), 200)).unwrap();
    systemd.signal(&scope, "SIGTERM").unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(15));
    wait_until("scope ends", || info(&systemd, &scope).is_none());
}

#[test]
#[ignore = "needs systemd"]
fn reused_pid_is_refused() {
    let systemd = systemd();
    let child = start("sleep", &["30"]);
    let before = cgroup(child.0.id());
    let mut stale = job(child.0.id(), 200);
    stale.members[0].1 -= 1;
    assert!(systemd.cap(&stale).is_err());
    assert_eq!(cgroup(child.0.id()), before);
}

#[test]
#[ignore = "needs systemd"]
fn release_moves_the_job_out_of_the_slice() {
    let systemd = systemd();
    let child = start("sleep", &["30"]);
    let scope = systemd.cap(&job(child.0.id(), 200)).unwrap();
    systemd.release(&scope).unwrap();
    let now = cgroup(child.0.id());
    assert!(
        now.contains("app.slice/agentheadroomtest-released-"),
        "{now}"
    );
    let path = format!(
        "/sys/fs/cgroup{}/memory.max",
        now.trim().trim_start_matches("0::")
    );
    assert_eq!(fs::read_to_string(path).unwrap().trim(), "max");
    wait_until("old scope ends", || info(&systemd, &scope).is_none());
}

#[test]
#[ignore = "needs systemd"]
fn job_that_ends_during_the_move_leaves_no_scope() {
    let systemd = systemd();
    let mut names = Vec::new();
    for delay_ms in 0..12 {
        let mut child = start("sleep", &["30"]);
        let job = job(child.0.id(), 200);
        names.push(format!("{}-{}.scope", job.root, job.members[0].1));
        std::thread::scope(|s| {
            s.spawn(|| systemd.cap(&job));
            sleep(Duration::from_millis(delay_ms * 2));
            child.0.kill().unwrap();
            child.0.wait().unwrap();
        });
    }
    wait_until("all scopes end", || {
        let units = Command::new("systemctl")
            .args([
                "--user",
                "list-units",
                "--all",
                "--no-legend",
                "agentheadroomtest-heavy-*",
            ])
            .output()
            .unwrap();
        let units = String::from_utf8_lossy(&units.stdout).into_owned();
        !names.iter().any(|name| units.contains(name))
    });
}

struct Live {
    daemon: Daemon,
    dir: std::path::PathBuf,
}

impl Live {
    fn new(name: &str, config: &str, pids: &[u32]) -> Live {
        let dir =
            std::env::temp_dir().join(format!("agent-headroom-live-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), config).unwrap();
        let daemon = Daemon::new(Settings {
            config: dir.join("config.toml"),
            log: dir.join("events.jsonl"),
            slice: SLICE.into(),
            only: Some(pids.iter().copied().collect()),
        })
        .unwrap();
        Live { daemon, dir }
    }

    fn events(&self) -> Vec<String> {
        let text = fs::read_to_string(self.dir.join("events.jsonl")).unwrap_or_default();
        text.lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .map(|v| v["event"].as_str().unwrap().to_string())
            .collect()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn start_marked(program: &str, args: &[&str]) -> Killed {
    Killed(
        Command::new(program)
            .args(args)
            .env("CLAUDECODE", "1")
            .env("CLAUDE_PID", "1")
            .spawn()
            .unwrap(),
    )
}

fn start_unmarked(program: &str, args: &[&str]) -> Killed {
    Killed(
        Command::new(program)
            .args(args)
            .env_remove("CLAUDECODE")
            .env_remove("CLAUDE_PID")
            .spawn()
            .unwrap(),
    )
}

/// Every reading is below this pause limit, and nothing is ever stopped.
const ALWAYS_PAUSE: &str = "total_cap_gb = 4
[[commands]]
match = \"python3 -c*\"
class = \"heavy\"
[[states.pause.when]]
available_below_gb = 100000
[states.stop]
enabled = false
";

/// Uses 600 MB before the daemon sees it, because smaller jobs are never paused.
fn start_big() -> Killed {
    let code = "import time; x = bytearray(600 << 20); time.sleep(31)";
    let child = start_marked("python3", &["-c", code]);
    wait_until("600 MB in use", || rss_anon_mb(child.0.id()) >= 600);
    child
}

fn rss_anon_mb(pid: u32) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:")?.trim().strip_suffix(" kB"))
        .map_or(0, |kb| kb.parse::<u64>().unwrap() / 1024)
}

#[test]
#[ignore = "needs systemd"]
fn limits_exceeded_touches_only_the_job() {
    let marked = start_big();
    let unmarked = start_unmarked("python3", &["-c", "import time; time.sleep(31)"]);
    let before = cgroup(unmarked.0.id());
    let pids = [marked.0.id(), unmarked.0.id()];
    let mut live = Live::new("limits", &format!("dry_run = false\n{ALWAYS_PAUSE}"), &pids);
    live.daemon.tick(0).unwrap();
    live.daemon.tick(2).unwrap();
    assert_eq!(live.events(), ["cap", "pause"]);
    assert_eq!(live.daemon.status()["jobs"][0]["frozen"], true);
    assert!(cgroup(marked.0.id()).contains(SLICE));
    assert_eq!(cgroup(unmarked.0.id()), before);
    let systemd = Systemd::new(SLICE).unwrap();
    systemd.thaw_all().unwrap();
    assert!(systemd.scopes().iter().all(|s| !s.frozen));
}

#[test]
#[ignore = "needs systemd"]
fn dry_run_touches_nothing() {
    let marked = start_big();
    let before = cgroup(marked.0.id());
    let mut live = Live::new("dry", ALWAYS_PAUSE, &[marked.0.id()]);
    live.daemon.tick(0).unwrap();
    live.daemon.tick(2).unwrap();
    assert_eq!(live.events(), ["cap", "pause"]);
    assert_eq!(cgroup(marked.0.id()), before);
}

#[test]
#[ignore = "needs systemd"]
fn memory_shared_by_workers_is_counted_once() {
    let code = "import os, time
x = bytearray(600 << 20)
parent = os.getpid()
for _ in range(4):
    if os.fork() == 0:
        while os.getppid() == parent: time.sleep(0.1)
        os._exit(0)
time.sleep(31)";
    let child = start_marked("python3", &["-c", code]);
    let pid = child.0.id();
    let mut pids = vec![pid];
    wait_until("4 workers", || {
        let text = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap();
        pids.truncate(1);
        pids.extend(text.split_whitespace().map(|p| p.parse::<u32>().unwrap()));
        pids.len() == 5
    });
    assert!(pids.iter().map(|p| rss_anon_mb(*p)).sum::<u64>() >= 3000);
    let mut live = Live::new("workers", ALWAYS_PAUSE, &pids);
    live.daemon.tick(0).unwrap();
    let used = live.daemon.status()["jobs"][0]["used_mb"].as_u64().unwrap();
    assert!((590..700).contains(&used), "{used} MB");
}

#[test]
#[ignore = "needs systemd"]
fn kill_that_ends_the_whole_job_is_logged() {
    let code = "import time; time.sleep(1.5); x = bytearray(1500 << 20); time.sleep(30)";
    let mut child = start_marked("python3", &["-c", code]);
    let config = "dry_run = false\ntotal_cap_gb = 4\n[classes.heavy]\nexpected_gb = 1\ncap_gb = 1\n\
                  [[commands]]\nmatch = \"python3 -c*\"\nclass = \"heavy\"";
    let mut live = Live::new("killed", config, &[child.0.id()]);
    live.daemon.tick(0).unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    live.daemon.tick(2).unwrap();
    live.daemon.tick(4).unwrap();
    assert_eq!(live.events(), ["cap", "oom_kill", "job_end"]);
}

#[test]
#[ignore = "needs systemd"]
fn restart_adopts_and_thaws() {
    let child = start("sleep", &["31"]);
    let systemd = systemd();
    let scope = systemd.cap(&job(child.0.id(), 200)).unwrap();
    systemd.freeze(&scope).unwrap();
    let mut live = Live::new(
        "restart",
        "dry_run = false\ntotal_cap_gb = 4",
        &[child.0.id()],
    );
    assert!(!info(&systemd, &scope).unwrap().frozen);
    live.daemon.tick(0).unwrap();
    assert_eq!(live.daemon.status()["jobs"].as_array().unwrap().len(), 1);
}

#[test]
#[ignore = "needs systemd"]
fn job_with_claude_is_released_and_never_paused() {
    // The job turns into a process named "claude" after it was capped.
    let code = "import time; x = bytearray(600 << 20); time.sleep(1.5); \
                open('/proc/self/comm', 'w').write('claude'); time.sleep(30)";
    let child = start_marked("python3", &["-c", code]);
    let config = "dry_run = false\ntotal_cap_gb = 4\n[[commands]]\nmatch = \"python3 -c*\"\nclass = \"heavy\"\n\
                  [[states.pause.when]]\navailable_below_gb = 100000\nfor_seconds = 1";
    let mut live = Live::new("claude", config, &[child.0.id()]);
    live.daemon.tick(0).unwrap();
    assert!(cgroup(child.0.id()).contains(SLICE));
    sleep(Duration::from_secs(2));
    live.daemon.tick(2).unwrap();
    assert!(cgroup(child.0.id()).contains("-released-"));
    live.daemon.tick(4).unwrap();
    live.daemon.tick(6).unwrap();
    let events = live.events();
    assert!(!events.contains(&"pause".to_string()), "{events:?}");
    assert_eq!(
        events.iter().filter(|e| *e == "release").count(),
        1,
        "{events:?}"
    );
    assert_eq!(
        events.iter().filter(|e| *e == "cap").count(),
        1,
        "{events:?}"
    );
}

/// Claude starts inside the job after the scan, so only the check right before the action sees it.
#[test]
#[ignore = "needs systemd"]
fn claude_started_after_the_scan_is_not_paused_or_stopped() {
    let systemd = systemd();
    let code = "import time; open('/proc/self/comm', 'w').write('claude'); time.sleep(30)";
    let child = start("python3", &["-c", code]);
    let scope = systemd.cap(&job(child.0.id(), 200)).unwrap();
    wait_until("renamed", || {
        fs::read_to_string(format!("/proc/{}/comm", child.0.id()))
            .unwrap()
            .trim()
            == "claude"
    });
    assert!(!systemd.pause(&scope).unwrap());
    assert!(!info(&systemd, &scope).unwrap().frozen);
    assert!(!systemd.signal(&scope, "SIGTERM").unwrap());
    assert!(!info(&systemd, &scope).unwrap().frozen);
    sleep(Duration::from_millis(300));
    assert!(cgroup(child.0.id()).contains(&scope), "still alive");
}

#[test]
#[ignore = "needs systemd"]
fn config_edit_applies_without_restart() {
    let marked = start_big();
    let mut live = Live::new("reload", "", &[marked.0.id()]);
    let edit = |live: &Live, text: &str| fs::write(live.dir.join("config.toml"), text).unwrap();
    live.daemon.tick(0).unwrap();
    assert_eq!(live.daemon.status()["profile"], "balanced");

    edit(&live, "profile = \"strict\"\nwait_minutes = 3");
    live.daemon.tick(2).unwrap();
    assert_eq!(live.daemon.status()["profile"], "strict");
    assert_eq!(live.daemon.status()["wait_minutes"], 3);

    edit(&live, "profile = \"fast\"");
    live.daemon.tick(4).unwrap();
    live.daemon.tick(6).unwrap();
    assert_eq!(live.daemon.status()["profile"], "strict");
    assert!(live.daemon.status()["config_error"].is_string());
    let events = live.events();
    assert_eq!(events, ["config_changed", "config_error"]);

    // turning dry run off and on again takes effect at once
    edit(&live, &format!("dry_run = false\n{ALWAYS_PAUSE}"));
    live.daemon.tick(8).unwrap();
    assert!(live.daemon.status()["config_error"].is_null());
    assert!(cgroup(marked.0.id()).contains(SLICE));
    let systemd = Systemd::new(SLICE).unwrap();
    assert!(systemd.scopes().iter().any(|s| s.frozen));
    edit(&live, "");
    live.daemon.tick(10).unwrap();
    assert_eq!(live.daemon.status()["dry_run"], true);
    assert!(systemd.scopes().iter().all(|s| !s.frozen));
}
