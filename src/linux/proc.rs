use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::core::jobs::{Proc, SMALL_MB, ancestors, is_claude};
use crate::core::state::Reading;

pub struct Machine {
    meminfo: PathBuf,
    sensor: Option<PathBuf>,
}

impl Machine {
    pub fn new(proc_root: &Path, sys_root: &Path) -> Self {
        let zones = fs::read_dir(sys_root.join("class/thermal"));
        let sensor = zones
            .into_iter()
            .flatten()
            .flatten()
            .map(|zone| zone.path())
            .find(|zone| {
                fs::read_to_string(zone.join("type")).is_ok_and(|t| t.trim() == "x86_pkg_temp")
            })
            .map(|zone| zone.join("temp"));
        Machine {
            meminfo: proc_root.join("meminfo"),
            sensor,
        }
    }

    pub fn read(&self) -> io::Result<Reading> {
        let text = fs::read_to_string(&self.meminfo)?;
        let kb = |name| field_kb(&text, name);
        let available = kb("MemAvailable:")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no MemAvailable"))?;
        let swap_used_percent = match (kb("SwapTotal:"), kb("SwapFree:")) {
            (Some(total), Some(free)) if total > 0 => {
                Some(total.saturating_sub(free) as f64 * 100.0 / total as f64)
            }
            _ => None,
        };
        let temp_c = self
            .sensor
            .as_ref()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|text| text.trim().parse::<f64>().ok())
            .map(|milli| milli / 1000.0);
        Ok(Reading {
            available_mb: available / 1024,
            swap_used_percent,
            temp_c,
        })
    }
}

/// All memory of the machine, or `None` if it cannot be read.
pub fn total_memory_mb() -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    Some(field_kb(&text, "MemTotal:")? / 1024)
}

fn field_kb(text: &str, name: &str) -> Option<u64> {
    let line = text.lines().find_map(|line| line.strip_prefix(name))?;
    line.split_whitespace().next()?.parse().ok()
}

/// Parent pid, start time and name from `/proc/<pid>/stat`.
pub fn read_stat(proc_dir: &Path) -> Option<(u32, u64, String)> {
    let text = String::from_utf8_lossy(&fs::read(proc_dir.join("stat")).ok()?).into_owned();
    // The name can contain spaces and parentheses, so the last `)` ends it.
    let (open, close) = (text.find('(')?, text.rfind(')')?);
    let rest: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    Some((
        rest.get(1)?.parse().ok()?,
        rest.get(19)?.parse().ok()?,
        text.get(open + 1..close)?.to_string(),
    ))
}

fn read_marker(proc_dir: &Path) -> Option<u32> {
    let environ = fs::read(proc_dir.join("environ")).ok()?;
    let mut is_agent = false;
    let mut agent_pid = None;
    for entry in environ.split(|&b| b == 0) {
        if entry == b"CLAUDECODE=1" {
            is_agent = true;
        } else if let Some(value) = entry.strip_prefix(b"CLAUDE_PID=") {
            agent_pid = std::str::from_utf8(value).ok()?.parse().ok();
        }
    }
    agent_pid.filter(|_| is_agent)
}

struct Known {
    argv: Vec<String>,
    agent_pid: Option<u32>,
}

pub struct ProcTable {
    root: PathBuf,
    uid: u32,
    scope_prefix: String,
    known: HashMap<(u32, u64), Known>,
}

impl ProcTable {
    pub fn new(proc_root: &Path, slice: &str) -> Self {
        ProcTable {
            root: proc_root.to_path_buf(),
            uid: fs::metadata("/proc/self").map_or(u32::MAX, |m| m.uid()),
            scope_prefix: format!("{}-", slice.trim_end_matches(".slice")),
            known: HashMap::new(),
        }
    }

    /// The user's own processes. One that ends during the scan is left out.
    pub fn scan(&mut self) -> Vec<Proc> {
        let mut known = HashMap::new();
        let mut procs = Vec::new();
        for entry in fs::read_dir(&self.root).into_iter().flatten().flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            if entry.metadata().is_ok_and(|m| m.uid() == self.uid)
                && let Some((proc, marker)) = self.read(pid, &entry.path())
            {
                known.insert((pid, proc.start), marker);
                procs.push(proc);
            }
        }
        self.known = known;
        self.split_shared(&mut procs);
        procs
    }

    /// Forked workers each show the memory they share with their parent. Splitting it is slow
    /// to read, so this is only done where one command has several processes that look large.
    /// shortcut: workers that rename themselves are not split, compare `exe` if that shows up.
    fn split_shared(&self, procs: &mut [Proc]) {
        let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
        let in_job = |p: &&Proc| p.agent_pid.is_some() && !is_claude(p);
        let mut groups: HashMap<_, Vec<usize>> = HashMap::new();
        for (index, proc) in procs.iter().enumerate().filter(|(_, p)| in_job(p)) {
            let (scope, root) = match &proc.scope {
                Some(scope) => (Some(scope.as_str()), 0),
                None => {
                    let above = ancestors(&by_pid, proc);
                    let root = above.into_iter().take_while(in_job).last();
                    (None, root.unwrap_or(proc).pid)
                }
            };
            groups
                .entry((scope, root, &proc.argv))
                .or_default()
                .push(index);
        }
        let large: Vec<usize> = groups
            .into_values()
            .filter(|group| group.len() > 1)
            .filter(|group| group.iter().map(|&i| procs[i].anon_mb).sum::<u64>() >= SMALL_MB)
            .flatten()
            .collect();
        for index in large {
            let proc = &mut procs[index];
            let path = self.root.join(proc.pid.to_string()).join("smaps_rollup");
            if let Some(kb) = fs::read_to_string(path)
                .ok()
                .and_then(|text| field_kb(&text, "Pss_Anon:"))
            {
                proc.anon_mb = kb / 1024;
            }
        }
    }

    fn read(&self, pid: u32, dir: &Path) -> Option<(Proc, Known)> {
        let (ppid, start, name) = read_stat(dir)?;
        let cmdline = fs::read(dir.join("cmdline")).ok()?;
        let argv: Vec<String> = String::from_utf8_lossy(&cmdline)
            .trim_end_matches(['\0', ' '])
            .split('\0')
            .map(String::from)
            .collect();
        // A new process shows its parent's environment until it runs its own program,
        // so a changed command line means the marker has to be read again.
        let agent_pid = match self.known.get(&(pid, start)) {
            Some(known) if known.argv == argv => known.agent_pid,
            _ => read_marker(dir),
        };
        let mut proc = Proc {
            pid,
            ppid,
            start,
            name,
            argv: argv.clone(),
            anon_mb: 0,
            agent_pid,
            scope: None,
            cgroup: String::new(),
        };
        if agent_pid.is_some() || is_claude(&proc) {
            let status = fs::read_to_string(dir.join("status")).ok()?;
            proc.anon_mb = field_kb(&status, "RssAnon:").unwrap_or(0) / 1024;
            let cgroup = fs::read_to_string(dir.join("cgroup")).ok()?;
            proc.cgroup = cgroup.trim().trim_start_matches("0::").to_string();
            proc.scope = proc
                .cgroup
                .split('/')
                .find(|part| part.starts_with(&self.scope_prefix) && part.ends_with(".scope"))
                .map(String::from);
        }
        Some((proc, Known { argv, agent_pid }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("agent-headroom-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Fixture(root)
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn process(&self, pid: u32, name: &str, cmdline: &str, environ: &str) {
            let rest = "S 7 1 1 0 -1 4194304 1 0 0 0 5 5 0 0 20 0 1 0 4242 1000 100";
            self.write(&format!("{pid}/stat"), &format!("{pid} ({name}) {rest}"));
            self.write(&format!("{pid}/cmdline"), cmdline);
            self.write(&format!("{pid}/environ"), environ);
            self.write(
                &format!("{pid}/status"),
                "Name:\tx\nRssAnon:\t  204800 kB\n",
            );
            self.write(
                &format!("{pid}/cgroup"),
                "0::/u/agentheadroom.slice/agentheadroom-heavy-5-1.scope\n",
            );
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const AGENT: &str = "PATH=/bin\0CLAUDECODE=1\0CLAUDE_PID=77\0";

    #[test]
    fn reads_machine_state() {
        let f = Fixture::new("machine");
        f.write(
            "meminfo",
            "MemTotal: 4 kB\nMemAvailable:  2097152 kB\nSwapTotal: 1000 kB\nSwapFree: 250 kB\n",
        );
        f.write("class/thermal/thermal_zone0/type", "acpitz\n");
        f.write("class/thermal/thermal_zone0/temp", "20000\n");
        f.write("class/thermal/thermal_zone1/type", "x86_pkg_temp\n");
        f.write("class/thermal/thermal_zone1/temp", "69500\n");
        let reading = Machine::new(&f.0, &f.0).read().unwrap();
        assert_eq!(reading.available_mb, 2048);
        assert_eq!(reading.swap_used_percent, Some(75.0));
        assert_eq!(reading.temp_c, Some(69.5));
    }

    #[test]
    fn no_swap_and_no_sensor_are_none() {
        let f = Fixture::new("bare");
        f.write(
            "meminfo",
            "MemAvailable: 1024 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
        );
        let reading = Machine::new(&f.0, &f.0).read().unwrap();
        assert_eq!((reading.swap_used_percent, reading.temp_c), (None, None));
    }

    #[test]
    fn missing_available_memory_is_an_error() {
        let f = Fixture::new("nomem");
        f.write("meminfo", "MemTotal: 1024 kB\n");
        assert!(Machine::new(&f.0, &f.0).read().is_err());
    }

    #[test]
    fn parses_name_with_spaces_and_parens() {
        let f = Fixture::new("name");
        f.process(12, "a) (b", "java\0-jar\0x y.jar\0", AGENT);
        f.write("not-a-pid/stat", "x");
        let procs = ProcTable::new(&f.0, "agentheadroom.slice").scan();
        assert_eq!(procs.len(), 1);
        let p = &procs[0];
        assert_eq!(
            (p.pid, p.ppid, p.start, p.name.as_str()),
            (12, 7, 4242, "a) (b")
        );
        assert_eq!(p.argv, ["java", "-jar", "x y.jar"]);
        assert_eq!((p.anon_mb, p.agent_pid), (200, Some(77)));
        assert_eq!(p.scope.as_deref(), Some("agentheadroom-heavy-5-1.scope"));
    }

    #[test]
    fn marker_needs_both_variables() {
        let f = Fixture::new("marker");
        f.process(1, "node", "node\0", "CLAUDECODE=1\0CLAUDE_PLUGIN_ROOT=/x\0");
        f.process(2, "node", "node\0", "CLAUDE_PID=77\0");
        f.process(3, "node", "node\0", "XCLAUDECODE=1\0CLAUDE_PID=77\0");
        f.process(4, "node", "node\0", AGENT);
        let mut marked: Vec<u32> = ProcTable::new(&f.0, "agentheadroom.slice")
            .scan()
            .iter()
            .filter(|p| p.agent_pid.is_some())
            .map(|p| p.pid)
            .collect();
        marked.sort();
        assert_eq!(marked, [4]);
    }

    #[test]
    fn environment_read_again_after_exec() {
        let f = Fixture::new("exec");
        f.process(4, "claude", "claude\0", "PATH=/bin\0");
        let mut table = ProcTable::new(&f.0, "agentheadroom.slice");
        assert_eq!(table.scan()[0].agent_pid, None);
        f.process(4, "zsh", "zsh\0-c\0x\0", AGENT);
        assert_eq!(table.scan()[0].agent_pid, Some(77));
    }

    #[test]
    fn released_scope_outside_the_slice_counts_as_scope() {
        let f = Fixture::new("released");
        f.process(4, "java", "java\0", AGENT);
        f.write(
            "4/cgroup",
            "0::/u/app.slice/agentheadroom-released-4-1.scope\n",
        );
        let procs = ProcTable::new(&f.0, "agentheadroom.slice").scan();
        assert_eq!(
            procs[0].scope.as_deref(),
            Some("agentheadroom-released-4-1.scope")
        );
        f.write("4/cgroup", "0::/u/app.slice/app-Claude.scope\n");
        assert_eq!(
            ProcTable::new(&f.0, "agentheadroom.slice").scan()[0].scope,
            None
        );
    }

    /// Three processes of 200 MB each, which share most of it.
    fn sharing(name: &str) -> Fixture {
        let f = Fixture::new(name);
        for pid in [7, 8, 9] {
            f.process(pid, "python3", "python3\0", AGENT);
            f.write(&format!("{pid}/cgroup"), "0::/u/app.slice/x.scope\n");
            f.write(
                &format!("{pid}/smaps_rollup"),
                "Rss: 300000 kB\nPss: 90000 kB\nPss_Anon:   71680 kB\n",
            );
        }
        f
    }

    fn total_mb(f: &Fixture) -> u64 {
        let procs = ProcTable::new(&f.0, "agentheadroom.slice").scan();
        procs.iter().map(|p| p.anon_mb).sum()
    }

    #[test]
    fn shared_memory_of_a_large_job_is_split() {
        let f = sharing("shared");
        assert_eq!(total_mb(&f), 210);
        // one that cannot be read keeps the simple number
        fs::remove_file(f.0.join("9/smaps_rollup")).unwrap();
        assert_eq!(total_mb(&f), 340);
    }

    #[test]
    fn shared_memory_is_not_read_for_small_jobs() {
        let f = sharing("small");
        fs::remove_dir_all(f.0.join("9")).unwrap();
        assert_eq!(total_mb(&f), 400);
    }

    #[test]
    fn shared_memory_is_not_read_for_different_commands() {
        let f = sharing("different");
        for pid in [7, 8, 9] {
            f.write(&format!("{pid}/cmdline"), &format!("java\0{pid}\0"));
        }
        assert_eq!(total_mb(&f), 600);
    }
}
