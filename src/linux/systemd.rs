use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::Duration;
use std::{fs, io};

use super::proc::read_stat;
use crate::core::config::Class;
use crate::core::jobs::{NewJob, is_claude_name};

#[derive(Debug, Clone)]
pub struct ScopeInfo {
    pub scope: String,
    pub used_mb: u64,
    pub oom_kills: u64,
    pub frozen: bool,
}

pub struct Systemd {
    slice: String,
    cgroup: PathBuf,
}

fn run(program: &str, args: &[&str]) -> io::Result<String> {
    let out = Command::new("timeout")
        .args(["10", program, "--user"])
        .args(args)
        .output()?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let error = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(io::Error::other(format!("{program}: {error}")))
}

fn start_of(pid: u32) -> Option<u64> {
    read_stat(Path::new(&format!("/proc/{pid}"))).map(|(_, start, _)| start)
}

pub fn scope_name(slice: &str, job: &NewJob, start: u64) -> String {
    let class = match job.verdict.class {
        Class::Heavy => "heavy",
        Class::Medium => "medium",
        _ => "unknown",
    };
    let prefix = slice.trim_end_matches(".slice");
    format!("{prefix}-{class}-{}-{start}.scope", job.root)
}

/// Processes killed at a memory limit in this group and all groups inside it.
pub fn read_kills(group: &Path) -> u64 {
    read_field(&group.join("memory.events"), "oom_kill ")
}

fn read_field(file: &Path, key: &str) -> u64 {
    fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix(key)?.trim().parse().ok())
        .unwrap_or(0)
}

impl Systemd {
    pub fn new(slice: &str) -> io::Result<Self> {
        let manager = run("systemctl", &["show", "--property=ControlGroup", "--value"])?;
        Ok(Systemd {
            slice: slice.to_string(),
            cgroup: Path::new("/sys/fs/cgroup")
                .join(manager.trim_start_matches('/'))
                .join(slice),
        })
    }

    pub fn prepare(&self, total_cap_mb: u64) -> io::Result<()> {
        run("systemctl", &["start", &self.slice])?;
        let memory = format!("MemoryMax={total_cap_mb}M");
        let limits = [memory.as_str(), "MemorySwapMax=0", "CPUWeight=50"];
        let args = [
            &["set-property", "--runtime", self.slice.as_str()],
            &limits[..],
        ]
        .concat();
        run("systemctl", &args).map(drop)
    }

    /// Moves running processes into a new scope.
    fn start_scope(&self, name: &str, pids: &[u32], properties: &[&str]) -> io::Result<()> {
        let count = pids.len().to_string();
        let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
        // every property is "name type value", and PIDs and CollectMode are always set
        let total = (properties.len() / 3 + 2).to_string();
        let mut args = vec![
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            name,
            "fail",
            &total,
            "PIDs",
            "au",
            &count,
        ];
        args.extend(pids.iter().map(String::as_str));
        args.extend(["CollectMode", "s", "inactive-or-failed"]);
        args.extend(properties);
        args.push("0");
        run("busctl", &args)?;
        // systemd answers before it moves the processes
        for _ in 0..200 {
            let cgroups: Vec<String> = pids
                .iter()
                .filter_map(|pid| fs::read_to_string(format!("/proc/{pid}/cgroup")).ok())
                .collect();
            if cgroups.iter().any(|cgroup| cgroup.contains(name)) {
                return Ok(());
            }
            if cgroups.is_empty() {
                // systemd never notices that a scope which got no process is over
                let _ = run("systemctl", &["stop", name]);
                return Err(io::Error::other(format!("{name}: the job has ended")));
            }
            sleep(Duration::from_millis(10));
        }
        Err(io::Error::other(format!(
            "{name}: processes were not moved"
        )))
    }

    fn prefix(&self) -> &str {
        self.slice.trim_end_matches(".slice")
    }

    /// Caps a running job and returns the name of its scope.
    pub fn cap(&self, job: &NewJob) -> io::Result<String> {
        let same = |(pid, start): &(u32, u64)| start_of(*pid) == Some(*start);
        let pids: Vec<u32> = job
            .members
            .iter()
            .filter(|m| same(m))
            .map(|m| m.0)
            .collect();
        let Some((_, start)) = job
            .members
            .iter()
            .find(|(pid, _)| *pid == job.root && pids.contains(pid))
        else {
            return Err(io::Error::other(format!("process {} has ended", job.root)));
        };
        let scope = scope_name(&self.slice, job, *start);
        let bytes = (job.verdict.cap_mb << 20).to_string();
        self.start_scope(
            &scope,
            &pids,
            &[
                "MemoryMax",
                "t",
                &bytes,
                "MemorySwapMax",
                "t",
                "0",
                "Slice",
                "s",
                &self.slice,
                "OOMPolicy",
                "s",
                "continue",
            ],
        )?;
        for pid in pids {
            let _ = fs::write(format!("/proc/{pid}/oom_score_adj"), "500");
        }
        Ok(scope)
    }

    /// Moves a job out of the slice, so neither its own cap nor the total cap applies.
    pub fn release(&self, scope: &str) -> io::Result<()> {
        let procs = fs::read_to_string(self.cgroup.join(scope).join("cgroup.procs"))?;
        let pids: Vec<u32> = procs.lines().filter_map(|l| l.parse().ok()).collect();
        let id = scope.splitn(3, '-').nth(2).unwrap_or(scope);
        let name = format!("{}-released-{id}", self.prefix());
        self.start_scope(&name, &pids, &["Slice", "s", "app.slice"])?;
        let own = fs::read_to_string("/proc/self/oom_score_adj")?;
        for pid in pids {
            let _ = fs::write(format!("/proc/{pid}/oom_score_adj"), own.trim());
        }
        Ok(())
    }

    pub fn freeze(&self, scope: &str) -> io::Result<()> {
        run("systemctl", &["freeze", scope]).map(drop)
    }

    pub fn thaw(&self, scope: &str) -> io::Result<()> {
        run("systemctl", &["thaw", scope]).map(drop)
    }

    fn has_claude(&self, scope: &str) -> io::Result<bool> {
        let procs = fs::read_to_string(self.cgroup.join(scope).join("cgroup.procs"))?;
        Ok(procs.lines().any(|pid| {
            fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|name| is_claude_name(name.trim()))
        }))
    }

    pub fn group(&self) -> &Path {
        &self.cgroup
    }

    /// Freezes the job. Returns false, with the job running, if Claude is inside.
    pub fn pause(&self, scope: &str) -> io::Result<bool> {
        self.freeze(scope)?;
        if self.has_claude(scope)? {
            self.thaw(scope)?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Sends a signal to the job. Returns false and sends nothing if Claude is inside.
    pub fn signal(&self, scope: &str, signal: &str) -> io::Result<bool> {
        // A frozen job cannot start Claude between the check and the signal.
        // A job that cannot be frozen now must still be stoppable, so go on without it.
        let _ = self.freeze(scope);
        let safe = !self.has_claude(scope)?;
        let sent = if safe {
            run("systemctl", &["kill", "--signal", signal, scope])
        } else {
            Ok(String::new())
        };
        // A frozen process cannot react to SIGTERM. The scope can already be gone here.
        let _ = self.thaw(scope);
        sent.map(|_| safe)
    }

    pub fn scopes(&self) -> Vec<ScopeInfo> {
        let mut scopes = Vec::new();
        for entry in fs::read_dir(&self.cgroup).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".scope") {
                continue;
            }
            let field = |file: &str, key: &str| read_field(&entry.path().join(file), key);
            if field("cgroup.events", "populated ") == 0 {
                continue;
            }
            scopes.push(ScopeInfo {
                scope: name,
                used_mb: field("memory.stat", "anon ") >> 20,
                oom_kills: read_kills(&entry.path()),
                frozen: field("cgroup.events", "frozen ") == 1,
            });
        }
        scopes
    }

    pub fn thaw_all(&self) -> io::Result<()> {
        for scope in self.scopes().iter().filter(|s| s.frozen) {
            self.thaw(&scope.scope)?;
        }
        Ok(())
    }
}
