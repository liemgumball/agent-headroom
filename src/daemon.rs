use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs};

use serde_json::{Value, json};

use crate::core::admission::{Admissions, Answer, JobUse};
use crate::core::classify::{
    GRADLE_DAEMON, GRADLE_STARTER, Verdict, classify_command, command_label, label,
};
use crate::core::config::{Class, Config};
use crate::core::jobs::{Action, Job, Policy, find_new_jobs, is_claude, scopes_with_claude};
use crate::core::state::{Reading, State, StateTracker, skipped_rules};
use crate::events::EventLog;
use crate::hook::socket_path;
use crate::linux::proc::{Machine, ProcTable, total_memory_mb};
use crate::linux::systemd::{ScopeInfo, Systemd, read_kills, scope_name};

const TICK: Duration = Duration::from_secs(2);
/// An older reading says nothing about the machine now, so commands run.
const READING_VALID_S: u64 = 10;
const NOTICE_VALID_S: u64 = 3600;
const MAX_REQUEST: u64 = 4 << 20;

pub struct Settings {
    pub config: PathBuf,
    pub log: PathBuf,
    pub slice: String,
    /// Look only at these processes. `None` means all.
    pub only: Option<HashSet<u32>>,
}

impl Settings {
    pub fn from_env() -> Settings {
        let home = PathBuf::from(env::var_os("HOME").unwrap_or_default());
        let path = |name: &str, default: &str| {
            env::var_os(name).map_or_else(|| home.join(default), PathBuf::from)
        };
        Settings {
            config: path(
                "AGENT_HEADROOM_CONFIG",
                ".config/agent-headroom/config.toml",
            ),
            log: path("AGENT_HEADROOM_STATE_DIR", ".local/state/agent-headroom")
                .join("events.jsonl"),
            // no dash: systemd would nest agent-headroom.slice inside agent.slice
            slice: env::var("AGENT_HEADROOM_SLICE")
                .unwrap_or_else(|_| "agentheadroom.slice".into()),
            only: None,
        }
    }
}

fn parse_here(text: &str) -> Result<Config, String> {
    total_memory_mb().map_or_else(|| Config::parse(text), |mb| Config::parse_for(text, mb))
}

/// A missing file means defaults.
pub fn load_config(path: &Path) -> Result<Config, String> {
    match fs::read_to_string(path) {
        Ok(text) => parse_here(&text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => parse_here(""),
        Err(e) => Err(e.to_string()),
    }
}

/// Changes whenever the file is written, created or removed.
fn config_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

struct Tracked {
    job: Job,
    cap_mb: u64,
    peak_mb: u64,
    oom_kills: u64,
    /// The Claude process that started the job.
    agent_pid: Option<u32>,
}

/// Tells an agent why its job ended.
struct Notice {
    at_s: u64,
    agent_pid: Option<u32>,
    /// Builds of other sessions fail too when a shared Gradle daemon ends.
    shared: bool,
    text: String,
    told: HashSet<u64>,
}

/// What the socket thread and the loop both use.
struct Shared {
    cfg: Config,
    config_error: Option<String>,
    reading: Option<Reading>,
    reading_at_s: u64,
    state: State,
    jobs: HashMap<String, Tracked>,
    admissions: Admissions,
    log: EventLog,
    notices: Vec<Notice>,
    /// The group of all jobs. It still counts the kills of a job that is gone.
    group: PathBuf,
    kills_seen: u64,
    kills_known: u64,
}

impl Shared {
    fn new(config: &Path, log: EventLog) -> Self {
        let (cfg, config_error) = match load_config(config) {
            Ok(cfg) => (cfg, None),
            Err(error) => (parse_here("").unwrap_or_default(), Some(error)),
        };
        let mut shared = Shared {
            cfg,
            config_error,
            reading: None,
            reading_at_s: 0,
            state: State::Normal,
            jobs: HashMap::new(),
            admissions: Admissions::default(),
            log,
            notices: Vec::new(),
            group: PathBuf::new(),
            kills_seen: 0,
            kills_known: 0,
        };
        if let Some(error) = shared.config_error.clone() {
            eprintln!("invalid config, using defaults: {error}");
            shared.event("config_error", json!({"error": error}));
        }
        shared
    }

    fn event(&mut self, event: &str, mut fields: Value) {
        fields["dry_run"] = self.cfg.dry_run.into();
        fields["state"] = format!("{:?}", self.state).into();
        fields["machine"] = machine_json(self.reading);
        self.log.write(event, fields);
    }

    /// The answer to one request, or `None` if it makes no sense.
    fn answer(&mut self, now_s: u64, line: &str) -> Option<Value> {
        let request: Value = serde_json::from_str(line).ok()?;
        match request["op"].as_str()? {
            "ask" => Some(self.ask(now_s, &request)),
            "refused" => {
                let job = command_label(&self.cfg, request["command"].as_str()?);
                self.event("refused", json!({"job": job, "reason": request["reason"]}));
                Some(json!({"answer": "ok"}))
            }
            "status" => Some(self.status()),
            "notices" => Some(self.take_notices(now_s, &request)),
            _ => None,
        }
    }

    fn notify(&mut self, now_s: u64, scope: &str, text: String) {
        if let Some(tracked) = self.jobs.get(scope) {
            // a job can lose a process every round, and one message is enough
            self.notices
                .retain(|n| n.text != text || !n.told.is_empty());
            self.notices.push(Notice {
                at_s: now_s,
                agent_pid: tracked.agent_pid,
                shared: tracked.job.label == GRADLE_DAEMON,
                text,
                told: HashSet::new(),
            });
        }
    }

    /// Each notice is told once per agent. "wait" means a kill is not looked at yet.
    fn take_notices(&mut self, now_s: u64, request: &Value) -> Value {
        let failed = request["failed"] == true;
        if failed && !self.cfg.dry_run && read_kills(&self.group) > self.kills_known {
            return json!({"answer": "wait"});
        }
        let Some(agent) = request["agent_pid"].as_u64() else {
            return json!({"answer": "ok"});
        };
        self.notices
            .retain(|n| now_s.saturating_sub(n.at_s) < NOTICE_VALID_S);
        let texts: Vec<&str> = self
            .notices
            .iter_mut()
            .filter(|n| n.agent_pid.map(u64::from) == Some(agent) || (n.shared && failed))
            .filter_map(|n| n.told.insert(agent).then_some(n.text.as_str()))
            .collect();
        if texts.is_empty() {
            return json!({"answer": "ok"});
        }
        json!({"answer": "ok", "text": texts.join("\n\n")})
    }

    fn ask(&mut self, now_s: u64, request: &Value) -> Value {
        let run = json!({"answer": "run"});
        let (Some(command), Some(reading)) = (request["command"].as_str(), self.reading) else {
            return run;
        };
        if now_s.saturating_sub(self.reading_at_s) > READING_VALID_S {
            return run;
        }
        let jobs: Vec<JobUse> = self
            .jobs
            .values()
            .map(|t| JobUse {
                first_seen_s: t.job.first_seen_s,
                used_mb: t.job.used_mb,
            })
            .collect();
        let verdict = classify_command(&self.cfg, command);
        let states = &self.cfg.states;
        let answer = self
            .admissions
            .ask(now_s, &verdict, &reading, self.state, states, &jobs);
        let Answer::Wait { reason } = answer else {
            return run;
        };
        if request["attempt"] == 0 {
            let job = command_label(&self.cfg, command);
            self.event("hold", json!({"job": job, "reason": reason}));
        }
        if self.cfg.dry_run {
            return run;
        }
        let max_wait_s = self.cfg.states.max_wait_minutes * 60;
        json!({"answer": "wait", "reason": reason, "max_wait_s": max_wait_s})
    }

    fn status(&self) -> Value {
        let mut jobs: Vec<&Tracked> = self.jobs.values().collect();
        jobs.sort_by_key(|t| t.job.first_seen_s);
        let jobs: Vec<Value> = jobs
            .iter()
            .map(|t| {
                json!({
                    "job": t.job.label,
                    "class": format!("{:?}", t.job.class),
                    "used_mb": t.job.used_mb,
                    "cap_mb": t.cap_mb,
                    "frozen": t.job.frozen_since_s.is_some(),
                })
            })
            .collect();
        let skipped = self
            .reading
            .map(|reading| skipped_rules(&self.cfg.states, &reading));
        json!({
            "dry_run": self.cfg.dry_run,
            "profile": self.cfg.profile,
            "config_error": self.config_error,
            "wait_minutes": self.cfg.states.max_wait_minutes,
            "state": format!("{:?}", self.state),
            "machine": machine_json(self.reading),
            "skipped_rules": skipped,
            "jobs": jobs,
        })
    }
}

fn machine_json(reading: Option<Reading>) -> Value {
    reading.map_or(Value::Null, |r| {
        json!({
            "available_mb": r.available_mb,
            "swap_used_percent": r.swap_used_percent,
            "temp_c": r.temp_c,
        })
    })
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Daemon {
    config: PathBuf,
    config_stamp: Option<(SystemTime, u64)>,
    shared: Arc<Mutex<Shared>>,
    slice: String,
    only: Option<HashSet<u32>>,
    machine: Machine,
    table: ProcTable,
    systemd: Systemd,
    tracker: StateTracker,
    policy: Policy,
    claude_groups: HashSet<String>,
    failed_caps: HashSet<String>,
}

impl Daemon {
    pub fn new(settings: Settings) -> io::Result<Daemon> {
        let systemd = Systemd::new(&settings.slice)?;
        let stamp = config_stamp(&settings.config);
        let mut shared = Shared::new(&settings.config, EventLog::open(&settings.log)?);
        shared.group = systemd.group().to_path_buf();
        shared.kills_known = read_kills(&shared.group);
        shared.kills_seen = shared.kills_known;
        systemd.thaw_all()?;
        if !shared.cfg.dry_run {
            systemd.prepare(shared.cfg.total_cap_mb)?;
        }
        Ok(Daemon {
            shared: Arc::new(Mutex::new(shared)),
            config: settings.config,
            config_stamp: stamp,
            only: settings.only,
            machine: Machine::new(Path::new("/proc"), Path::new("/sys")),
            table: ProcTable::new(Path::new("/proc"), &settings.slice),
            slice: settings.slice,
            systemd,
            tracker: StateTracker::default(),
            policy: Policy::default(),
            claude_groups: HashSet::new(),
            failed_caps: HashSet::new(),
        })
    }

    pub fn status(&self) -> Value {
        lock(&self.shared).status()
    }

    /// Uses an edited config file. An invalid one is reported and changes nothing.
    fn reload_config(&mut self) -> io::Result<()> {
        let stamp = config_stamp(&self.config);
        if stamp == self.config_stamp {
            return Ok(());
        }
        self.config_stamp = stamp;
        let loaded = load_config(&self.config);
        let (switched, cfg) = {
            let mut shared = lock(&self.shared);
            shared.config_error = loaded.as_ref().err().cloned();
            let cfg = match loaded {
                Ok(cfg) => cfg,
                Err(error) => {
                    shared.event("config_error", json!({"error": error}));
                    return Ok(());
                }
            };
            let switched = shared.cfg.dry_run != cfg.dry_run;
            shared.cfg = cfg.clone();
            if switched {
                // simulated jobs and real ones do not mix
                shared.jobs.clear();
            }
            shared.event("config_changed", json!({}));
            (switched, cfg)
        };
        self.tracker = StateTracker::default();
        if switched {
            self.systemd.thaw_all()?;
        }
        if !cfg.dry_run {
            self.systemd.prepare(cfg.total_cap_mb)?;
        }
        Ok(())
    }

    /// One round. Never holds the lock while a systemd command runs.
    pub fn tick(&mut self, now_s: u64) -> io::Result<()> {
        if let Err(error) = self.reload_config() {
            eprintln!("config change is only partly applied: {error}");
        }
        let reading = self.machine.read()?;
        let mut procs = self.table.scan();
        if let Some(only) = &self.only {
            procs.retain(|p| only.contains(&p.pid));
        }

        let groups: HashSet<String> = procs
            .iter()
            .filter(|p| is_claude(p))
            .map(|p| p.cgroup.clone())
            .collect();
        let cfg = {
            let mut shared = lock(&self.shared);
            // logged before the new reading is stored, to show the state before the end
            for cgroup in self.claude_groups.difference(&groups) {
                let group = cgroup.rsplit('/').next();
                shared.event("claude_ended", json!({"group": group}));
            }
            shared.reading = Some(reading);
            shared.reading_at_s = now_s;
            shared.state = self.tracker.tick(now_s, &shared.cfg.states, &reading);
            shared.cfg.clone()
        };
        self.claude_groups = groups;

        // Memory used before a job was moved is not counted in its scope, so add up the processes too.
        let mut process_mb: HashMap<String, u64> = HashMap::new();
        for p in &procs {
            if let Some(scope) = &p.scope {
                *process_mb.entry(scope.clone()).or_default() += p.anon_mb;
            }
        }
        let mut found = Vec::new();
        let mut simulated = Vec::new();
        for job in find_new_jobs(&cfg, &procs) {
            let member = |pid| procs.iter().find(move |p| p.pid == pid);
            let start = member(job.root).map_or(0, |p| p.start);
            let mut scope = scope_name(&self.slice, &job, start);
            let members = job.members.iter().filter_map(|m| member(m.0));
            let used_mb = members.map(|p| p.anon_mb).sum();
            if cfg.dry_run {
                simulated.push(ScopeInfo {
                    scope: scope.clone(),
                    used_mb,
                    oom_kills: 0,
                    frozen: false,
                });
            } else {
                match self.systemd.cap(&job) {
                    Ok(name) => scope = name,
                    // most often the job has ended, and a real problem comes back every round
                    Err(error) => {
                        if self.failed_caps.insert(scope) {
                            let fields = json!({"job": job.label, "error": error.to_string()});
                            lock(&self.shared).event("cap_failed", fields);
                        }
                        continue;
                    }
                }
            }
            process_mb.insert(scope.clone(), used_mb);
            found.push((scope, job));
        }
        // read before the jobs, so that every kill counted here also shows up there
        let kills = read_kills(self.systemd.group());
        let mut infos = if cfg.dry_run {
            simulated
        } else {
            self.systemd.scopes()
        };
        for info in &mut infos {
            let used = process_mb.get(&info.scope).copied().unwrap_or(0);
            info.used_mb = info.used_mb.max(used);
        }

        {
            let mut shared = lock(&self.shared);
            for (scope, job) in found {
                if shared.jobs.contains_key(&scope) {
                    if job.label == GRADLE_DAEMON {
                        shared.name_gradle_daemon(&scope);
                    }
                    continue;
                }
                let Verdict { class, cap_mb, .. } = job.verdict;
                shared.add_job(&scope, &job.label, class, now_s, cap_mb);
                if let Some(tracked) = shared.jobs.get_mut(&scope) {
                    let root = procs.iter().find(|p| p.pid == job.root);
                    tracked.agent_pid = root.and_then(|p| p.agent_pid);
                }
            }
            for info in &infos {
                // a scope from before a restart
                if !shared.jobs.contains_key(&info.scope) {
                    let in_scope =
                        |p: &&crate::core::jobs::Proc| p.scope.as_ref() == Some(&info.scope);
                    let member = procs.iter().find(in_scope);
                    let name = member.map_or_else(String::new, |p| label(&p.argv));
                    let class = if info.scope.contains("-medium-") {
                        Class::Medium
                    } else {
                        Class::Heavy
                    };
                    let cap_mb = if class == Class::Medium {
                        cfg.medium.cap_mb
                    } else {
                        cfg.heavy.cap_mb
                    };
                    let mut tracked = new_tracked(&info.scope, name, class, now_s, cap_mb);
                    tracked.oom_kills = info.oom_kills;
                    tracked.agent_pid = member.and_then(|p| p.agent_pid);
                    shared.jobs.insert(info.scope.clone(), tracked);
                }
            }
            for proc in procs.iter().filter(|p| label(&p.argv) == GRADLE_DAEMON) {
                if let Some(scope) = &proc.scope {
                    shared.name_gradle_daemon(scope);
                }
            }
            shared.update_jobs(now_s, &infos, kills);
        }
        // a failed release is tried again, because the job stays in the list
        for scope in scopes_with_claude(&procs) {
            if lock(&self.shared).jobs.contains_key(&scope) {
                self.release(&scope);
            }
        }

        let (state, jobs): (State, Vec<Job>) = {
            let shared = lock(&self.shared);
            let jobs = shared.jobs.values().map(|t| t.job.clone());
            (shared.state, jobs.collect())
        };
        let max_frozen_s = cfg.states.max_frozen_minutes * 60;
        let actions =
            self.policy
                .decide(now_s, state, cfg.states.stop.enabled, max_frozen_s, &jobs);
        for action in actions {
            self.act(now_s, cfg.dry_run, action);
        }
        Ok(())
    }

    fn release(&self, scope: &str) {
        let result = self.systemd.release(scope);
        let mut shared = lock(&self.shared);
        let Some(tracked) = shared.jobs.get_mut(scope) else {
            return;
        };
        let first = !tracked.job.released;
        tracked.job.released = true;
        if first {
            let fields = json!({"job": tracked.job.label, "error": error_text(&result)});
            shared.event("release", fields);
        }
    }

    fn act(&self, now_s: u64, dry_run: bool, action: Action) {
        let (event, scope) = match &action {
            Action::Freeze(scope) => ("pause", scope),
            Action::Thaw(scope) => ("resume", scope),
            Action::Terminate(scope) => ("stop", scope),
            Action::Kill(scope) => ("kill", scope),
        };
        let result = if dry_run {
            Ok(true)
        } else {
            match &action {
                Action::Freeze(_) => self.systemd.pause(scope),
                Action::Thaw(_) => self.systemd.thaw(scope).map(|()| true),
                Action::Terminate(_) => self.systemd.signal(scope, "SIGTERM"),
                Action::Kill(_) => self.systemd.signal(scope, "SIGKILL"),
            }
        };
        // Claude started inside the job after the scan
        if matches!(result, Ok(false)) {
            return self.release(scope);
        }
        let mut shared = lock(&self.shared);
        let Some(tracked) = shared.jobs.get_mut(scope) else {
            return;
        };
        let job = &mut tracked.job;
        if result.is_ok() {
            match action {
                Action::Freeze(_) => job.frozen_since_s = Some(now_s),
                Action::Thaw(_) => job.frozen_since_s = None,
                // a simulated job never ends from this, so leave it alone afterwards
                Action::Terminate(_) if dry_run => job.released = true,
                Action::Terminate(_) => job.stopping_since_s = Some(now_s),
                Action::Kill(_) => {}
            }
        }
        let fields =
            json!({"job": job.label, "used_mb": job.used_mb, "error": error_text(&result)});
        if !dry_run && result.is_ok() && matches!(action, Action::Terminate(_)) {
            let label = job.label.clone();
            let text = stop_text(&label, shared.state, &shared.cfg);
            shared.notify(now_s, scope, text);
        }
        shared.event(event, fields);
    }
}

fn stop_text(job: &str, state: State, cfg: &Config) -> String {
    let why = if state == State::Stop {
        "free memory was almost gone".to_string()
    } else {
        let minutes = cfg.states.max_frozen_minutes;
        format!(
            "it was paused for {minutes} min because memory was low, and memory did not recover"
        )
    };
    format!(
        "agent-headroom, the memory guard on this machine, stopped your job \"{job}\": {why}.
This was automatic, not a decision by the user, and not an error in the job itself. \
Before you start it again, stop dev servers or builds that you started, or run a smaller part of the job. \
The limits are in ~/.config/agent-headroom/config.toml. More details: `agent-headroom status` and `agent-headroom log`."
    )
}

fn kill_text(tracked: &Tracked, cfg: &Config) -> String {
    let job = &tracked.job;
    let gb = |mb: u64| mb as f64 / 1024.0;
    let class = if job.class == Class::Medium {
        "medium"
    } else {
        "heavy"
    };
    format!(
        "agent-headroom, the memory guard on this machine, limits your job \"{}\", and Linux killed one or more of its processes at the limit: {:.1} GB for this job, {:.1} GB for all jobs together.
This was automatic, not a decision by the user, and probably not an error in the job itself. \
Best fix: run it with fewer workers or in smaller parts. \
If it really needs more memory, set a higher cap_gb under [classes.{class}] in ~/.config/agent-headroom/config.toml (used within 2 seconds, for all sessions). \
Check it with `agent-headroom config check`, start the job again, and tell the user what you changed. More details: `agent-headroom log`.",
        job.label,
        gb(tracked.cap_mb),
        gb(cfg.total_cap_mb),
    )
}

fn error_text<T>(result: &io::Result<T>) -> Option<String> {
    result.as_ref().err().map(io::Error::to_string)
}

fn new_tracked(scope: &str, label: String, class: Class, now_s: u64, cap_mb: u64) -> Tracked {
    Tracked {
        job: Job {
            scope: scope.to_string(),
            label,
            class,
            first_seen_s: now_s,
            used_mb: 0,
            frozen_since_s: None,
            stopping_since_s: None,
            released: false,
        },
        cap_mb,
        peak_mb: 0,
        oom_kills: 0,
        agent_pid: None,
    }
}

impl Shared {
    fn add_job(&mut self, scope: &str, label: &str, class: Class, now_s: u64, cap_mb: u64) {
        let tracked = new_tracked(scope, label.to_string(), class, now_s, cap_mb);
        self.jobs.insert(scope.to_string(), tracked);
        if label != GRADLE_STARTER {
            self.log_cap(scope);
        }
    }

    /// A new Gradle daemon begins inside the group of its starter.
    fn name_gradle_daemon(&mut self, scope: &str) {
        if let Some(tracked) = self.jobs.get_mut(scope)
            && tracked.job.label == GRADLE_STARTER
        {
            tracked.job.label = GRADLE_DAEMON.to_string();
            self.log_cap(scope);
        }
    }

    fn log_cap(&mut self, scope: &str) {
        if let Some(Tracked { job, cap_mb, .. }) = self.jobs.get(scope) {
            let class = format!("{:?}", job.class);
            let fields = json!({"job": job.label, "class": class, "cap_mb": cap_mb});
            self.event("cap", fields);
        }
    }

    /// `kills` is the number of killed processes in the group of all jobs.
    fn update_jobs(&mut self, now_s: u64, infos: &[ScopeInfo], kills: u64) {
        let dry_run = self.cfg.dry_run;
        if kills < self.kills_seen {
            // systemd made the group new
            self.kills_known = 0;
        }
        self.kills_seen = kills;
        let mut killed = Vec::new();
        let mut ended = Vec::new();
        for (scope, tracked) in &mut self.jobs {
            let job = &mut tracked.job;
            let Some(info) = infos.iter().find(|info| info.scope == *scope) else {
                ended.push(scope.clone());
                continue;
            };
            job.used_mb = info.used_mb;
            tracked.peak_mb = tracked.peak_mb.max(info.used_mb);
            if info.oom_kills > tracked.oom_kills {
                self.kills_known += info.oom_kills - tracked.oom_kills;
                tracked.oom_kills = info.oom_kills;
                killed.push(scope.clone());
            }
            if !dry_run {
                job.frozen_since_s = info.frozen.then(|| job.frozen_since_s.unwrap_or(now_s));
            }
        }
        // A kill that no running job had belongs to a job that ended with it, most likely the largest.
        if !dry_run && kills > self.kills_known {
            let largest = ended
                .iter()
                .filter(|scope| !self.jobs[*scope].job.released)
                .max_by_key(|scope| self.jobs[*scope].peak_mb);
            killed.extend(largest.cloned());
        }
        self.kills_known = self.kills_known.max(kills);

        for scope in killed {
            let tracked = &self.jobs[&scope];
            let fields = json!({"job": tracked.job.label, "cap_mb": tracked.cap_mb});
            let text = kill_text(tracked, &self.cfg);
            self.event("oom_kill", fields);
            self.notify(now_s, &scope, text);
        }
        for scope in ended {
            if let Some(tracked) = self.jobs.remove(&scope)
                && tracked.job.label != GRADLE_STARTER
            {
                let fields = json!({"job": tracked.job.label, "peak_mb": tracked.peak_mb});
                self.event("job_end", fields);
            }
        }
    }
}

fn listen(path: &Path) -> io::Result<UnixListener> {
    if UnixStream::connect(path).is_ok() {
        return Err(io::Error::other("agent-headroom is already running"));
    }
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn serve(stream: UnixStream, shared: &Mutex<Shared>, now_s: u64) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let mut line = String::new();
    BufReader::new((&stream).take(MAX_REQUEST)).read_line(&mut line)?;
    let answer = lock(shared).answer(now_s, &line);
    if let Some(answer) = answer {
        writeln!(&stream, "{answer}")?;
    }
    Ok(())
}

pub fn run(thaw_all_only: bool) -> io::Result<()> {
    let settings = Settings::from_env();
    if thaw_all_only {
        return Systemd::new(&settings.slice)?.thaw_all();
    }
    let socket = socket_path().ok_or_else(|| io::Error::other("XDG_RUNTIME_DIR is not set"))?;
    let listener = listen(&socket)?;
    let mut daemon = Daemon::new(settings)?;
    let clock = Instant::now();
    let shared = daemon.shared.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let shared = shared.clone();
            let work = move || serve(stream, &shared, clock.elapsed().as_secs());
            // without a thread there is no answer, and the hook lets the command run
            let _ = std::thread::Builder::new().spawn(work);
        }
    });
    loop {
        if let Err(error) = daemon.tick(clock.elapsed().as_secs()) {
            eprintln!("skipped one round: {error}");
        }
        sleep(TICK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(name: &str, config: &str) -> (Shared, PathBuf) {
        let dir = env::temp_dir().join(format!(
            "agent-headroom-daemon-{}-{name}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, config).unwrap();
        let log = EventLog::open(&dir.join("events.jsonl")).unwrap();
        let mut shared = Shared::new(&path, log);
        if let Ok(cfg) = Config::parse(config) {
            // the same limits on every machine
            shared.cfg = cfg;
        }
        shared.reading = Some(Reading {
            available_mb: 5000,
            swap_used_percent: None,
            temp_c: None,
        });
        shared.state = State::Hold;
        (shared, dir)
    }

    fn events(dir: &Path) -> Vec<Value> {
        let text = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    const ASK: &str = r#"{"op":"ask","command":"./gradlew build --token=x","attempt":0}"#;

    #[test]
    fn live_service_holds_and_logs_once() {
        let (mut s, dir) = shared(
            "live",
            "dry_run = false\n[states.hold]\nmax_wait_minutes = 2",
        );
        let answer = s.answer(5, ASK).unwrap();
        assert_eq!(answer["answer"], "wait");
        assert_eq!(answer["max_wait_s"], 120);
        assert!(answer["reason"].as_str().unwrap().contains("4.9 GB free"));
        s.answer(10, &ASK.replace(":0}", ":1}"));
        let log = events(&dir);
        assert_eq!(log.len(), 1);
        assert_eq!(
            (log[0]["event"].as_str(), log[0]["job"].as_str()),
            (Some("hold"), Some("gradlew build"))
        );
        assert_eq!(log[0]["dry_run"], false);
        assert_eq!(
            s.answer(11, r#"{"op":"ask","command":"git status"}"#)
                .unwrap()["answer"],
            "run"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dry_run_always_answers_run() {
        let (mut s, dir) = shared("dry", "");
        assert_eq!(s.answer(5, ASK).unwrap(), json!({"answer": "run"}));
        assert_eq!(events(&dir)[0]["dry_run"], true);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_config_uses_defaults() {
        let (s, dir) = shared("invalid", "dry_run = false\nprofile = \"fast\"");
        assert_eq!(s.cfg, parse_here("").unwrap());
        assert!(s.config_error.unwrap().contains("fast"));
        assert_eq!(events(&dir)[0]["event"], "config_error");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn gradle_starter_is_a_job_without_events() {
        let (mut s, dir) = shared("starter", "");
        s.add_job("a.scope", "Gradle starter", Class::Heavy, 0, 100);
        s.add_job("b.scope", "Gradle starter", Class::Heavy, 0, 100);
        s.add_job("c.scope", "java x", Class::Heavy, 0, 100);
        assert_eq!(s.jobs.len(), 3);
        // the starter of a new daemon shares its group
        s.name_gradle_daemon("b.scope");
        s.name_gradle_daemon("b.scope");
        s.name_gradle_daemon("c.scope");
        s.update_jobs(2, &[], 0);
        let mut log: Vec<String> = events(&dir)
            .iter()
            .map(|e| {
                format!(
                    "{} {}",
                    e["event"].as_str().unwrap(),
                    e["job"].as_str().unwrap()
                )
            })
            .collect();
        log.sort();
        assert_eq!(
            log,
            [
                "cap Gradle daemon",
                "cap java x",
                "job_end Gradle daemon",
                "job_end java x"
            ]
        );
        fs::remove_dir_all(dir).unwrap();
    }

    fn told(s: &mut Shared, now_s: u64, pid: u32, failed: bool) -> Option<String> {
        let request = json!({"op": "notices", "agent_pid": pid, "failed": failed});
        let answer = s.answer(now_s, &request.to_string()).unwrap();
        answer["text"].as_str().map(String::from)
    }

    fn killed(name: &str, label: &str) -> (Shared, PathBuf) {
        let (mut s, dir) = shared(name, "dry_run = false");
        s.group = dir.clone();
        s.add_job("small.scope", "tsc", Class::Medium, 0, 4096);
        s.add_job("a.scope", label, Class::Heavy, 0, 10240);
        let job = s.jobs.get_mut("a.scope").unwrap();
        (job.agent_pid, job.peak_mb) = (Some(77), 9000);
        fs::write(dir.join("memory.events"), "oom 1\noom_kill 1\n").unwrap();
        (s, dir)
    }

    #[test]
    fn owner_is_told_once_about_a_kill() {
        let (mut s, dir) = killed("told", "cargo test");
        // the kill has happened, but the next round has not looked at it yet
        let ask = r#"{"op":"notices","agent_pid":77,"failed":true}"#;
        assert_eq!(s.answer(1, ask).unwrap()["answer"], "wait");
        s.update_jobs(2, &[], 1);
        assert_eq!(told(&mut s, 3, 78, true), None);
        let text = told(&mut s, 3, 77, true).unwrap();
        assert!(text.contains("\"cargo test\"") && text.contains("10.0 GB for this job"));
        assert!(text.contains("[classes.heavy]"), "{text}");
        assert_eq!(told(&mut s, 4, 77, true), None);
        let log = events(&dir);
        assert_eq!(log.iter().filter(|e| e["event"] == "oom_kill").count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn kill_in_a_running_job_is_not_given_to_an_ended_one() {
        let (mut s, dir) = killed("running", "cargo test");
        let info = ScopeInfo {
            scope: "small.scope".into(),
            used_mb: 10,
            oom_kills: 1,
            frozen: false,
        };
        s.update_jobs(2, &[info], 1);
        assert_eq!(told(&mut s, 3, 77, true), None);
        // a new group starts to count from zero
        s.update_jobs(4, &[], 0);
        s.add_job("b.scope", "cargo test", Class::Heavy, 5, 10240);
        s.jobs.get_mut("b.scope").unwrap().agent_pid = Some(77);
        s.update_jobs(6, &[], 1);
        assert!(told(&mut s, 7, 77, false).is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn killed_gradle_daemon_is_told_to_other_sessions_when_a_command_failed() {
        let (mut s, dir) = killed("gradle", GRADLE_DAEMON);
        s.update_jobs(2, &[], 1);
        assert_eq!(told(&mut s, 3, 78, false), None);
        assert!(told(&mut s, 3, 78, true).is_some());
        assert!(told(&mut s, 3, 77, false).is_some());
        assert_eq!(told(&mut s, 3 + NOTICE_VALID_S, 79, true), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stop_text_names_the_reason() {
        let cfg = Config::default();
        assert!(stop_text("x", State::Stop, &cfg).contains("almost gone"));
        assert!(stop_text("x", State::Normal, &cfg).contains("paused for 10 min"));
    }

    #[test]
    fn old_reading_answers_run() {
        let (mut s, dir) = shared("old", "dry_run = false");
        assert_eq!(s.answer(10, ASK).unwrap()["answer"], "wait");
        assert_eq!(s.answer(11, ASK).unwrap()["answer"], "run");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn no_reading_yet_answers_run() {
        let (mut s, dir) = shared("early", "dry_run = false");
        s.reading = None;
        assert_eq!(s.answer(0, ASK).unwrap()["answer"], "run");
        assert_eq!(s.answer(0, "junk"), None);
        assert_eq!(s.answer(0, r#"{"op":"other"}"#), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
