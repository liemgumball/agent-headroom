//! These tests use the real systemd user manager, in their own slice:
//! `cargo test --test systemd -- --ignored --test-threads=1`

use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use headroom::core::classify::Verdict;
use headroom::core::config::Class;
use headroom::core::jobs::NewJob;
use headroom::linux::proc::read_stat;
use headroom::linux::systemd::{ScopeInfo, Systemd};

const SLICE: &str = "headroomtest.slice";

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
    assert!(now.contains("app.slice/headroomtest-released-"), "{now}");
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
                "headroomtest-heavy-*",
            ])
            .output()
            .unwrap();
        let units = String::from_utf8_lossy(&units.stdout).into_owned();
        !names.iter().any(|name| units.contains(name))
    });
}
