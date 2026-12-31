use std::collections::{HashMap, HashSet};

use super::classify::{GRADLE_DAEMON, Verdict, classify_process, label};
use super::config::{Class, Config};
use super::state::State;

#[derive(Debug, Clone)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    /// Start time in clock ticks. Together with the pid it identifies one process.
    pub start: u64,
    pub name: String,
    pub argv: Vec<String>,
    pub anon_mb: u64,
    /// `CLAUDE_PID`, only when `CLAUDECODE=1` is set too.
    pub agent_pid: Option<u32>,
    /// The agent-headroom scope this process is already in.
    pub scope: Option<String>,
    pub cgroup: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewJob {
    pub root: u32,
    /// Pid and start time.
    pub members: Vec<(u32, u64)>,
    pub verdict: Verdict,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct Job {
    pub scope: String,
    pub label: String,
    pub class: Class,
    pub first_seen_s: u64,
    pub used_mb: u64,
    pub frozen_since_s: Option<u64>,
    pub stopping_since_s: Option<u64>,
    /// Contains a Claude process, so it must never be paused or stopped.
    pub released: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Freeze(String),
    Thaw(String),
    Terminate(String),
    Kill(String),
}

const LARGE_MB: u64 = 2048;
/// Pausing or stopping a smaller job does not help.
pub(crate) const SMALL_MB: u64 = 500;
const KILL_AFTER_S: u64 = 10;
const ACTION_GAP_S: u64 = 10;
const NORMAL_BEFORE_THAW_S: u64 = 30;

pub fn is_claude_name(name: &str) -> bool {
    matches!(name, "claude" | "claude-desktop")
}

pub fn is_claude(proc: &Proc) -> bool {
    is_claude_name(&proc.name)
}

pub fn scopes_with_claude(procs: &[Proc]) -> Vec<String> {
    procs
        .iter()
        .filter(|p| is_claude(p))
        .filter_map(|p| p.scope.clone())
        .collect()
}

pub(crate) fn ancestors<'a>(by_pid: &HashMap<u32, &'a Proc>, proc: &'a Proc) -> Vec<&'a Proc> {
    let mut seen = HashSet::from([proc.pid]);
    let mut out = Vec::new();
    let mut current = proc;
    while let Some(parent) = by_pid.get(&current.ppid)
        && seen.insert(parent.pid)
    {
        out.push(*parent);
        current = parent;
    }
    out
}

fn is_candidate(by_pid: &HashMap<u32, &Proc>, proc: &Proc) -> bool {
    let Some(agent_pid) = proc.agent_pid else {
        return false;
    };
    // MCP servers of a nested Claude inherit the marker of the outer one, so the pids differ.
    !is_claude(proc)
        && proc.scope.is_none()
        && ancestors(by_pid, proc)
            .iter()
            .find(|a| is_claude(a))
            .is_none_or(|claude| claude.pid == agent_pid)
}

pub fn find_new_jobs(cfg: &Config, procs: &[Proc]) -> Vec<NewJob> {
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    // Pausing or stopping a parent of Claude would hurt Claude too.
    let above_claude: HashSet<u32> = procs
        .iter()
        .filter(|p| is_claude(p))
        .flat_map(|p| ancestors(&by_pid, p))
        .map(|p| p.pid)
        .collect();
    let candidates: HashMap<u32, (&Proc, Verdict)> = procs
        .iter()
        .filter(|p| !above_claude.contains(&p.pid) && is_candidate(&by_pid, p))
        .map(|p| (p.pid, (p, classify_process(cfg, &p.argv))))
        .collect();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (proc, _) in candidates.values() {
        children.entry(proc.ppid).or_default().push(proc.pid);
    }

    let tree = |root: u32| {
        let mut seen = HashSet::from([root]);
        let mut pids = vec![root];
        let mut next = 0;
        while next < pids.len() {
            for &child in children.get(&pids[next]).into_iter().flatten() {
                if seen.insert(child) {
                    pids.push(child);
                }
            }
            next += 1;
        }
        pids
    };
    let new_job = |root: u32, pids: &[u32], verdict: Verdict| NewJob {
        root,
        members: pids
            .iter()
            .map(|pid| (*pid, candidates[pid].0.start))
            .collect(),
        verdict,
        label: pids
            .iter()
            .map(|pid| label(&candidates[pid].0.argv))
            .find(|name| name == GRADLE_DAEMON)
            .unwrap_or_else(|| label(&candidates[&root].0.argv)),
    };

    let mut named_roots = HashSet::new();
    let mut top_roots = HashSet::new();
    for (proc, verdict) in candidates.values() {
        let chain: Vec<u32> = ancestors(&by_pid, proc)
            .iter()
            .map(|a| a.pid)
            .take_while(|pid| candidates.contains_key(pid))
            .collect();
        top_roots.insert(chain.last().copied().unwrap_or(proc.pid));
        if verdict.class >= Class::Medium {
            let topmost = chain
                .iter()
                .rev()
                .find(|pid| candidates[pid].1.class >= Class::Medium);
            named_roots.insert(topmost.copied().unwrap_or(proc.pid));
        }
    }

    let mut jobs = Vec::new();
    for &root in &named_roots {
        let pids = tree(root);
        let mut verdict = candidates[&root].1;
        for pid in &pids {
            if candidates[pid].1.class > verdict.class {
                verdict = candidates[pid].1;
            }
        }
        jobs.push(new_job(root, &pids, verdict));
    }
    for &root in &top_roots {
        let pids = tree(root);
        let total: u64 = pids.iter().map(|pid| candidates[pid].0.anon_mb).sum();
        if total > LARGE_MB && !pids.iter().any(|pid| named_roots.contains(pid)) {
            jobs.push(new_job(root, &pids, candidates[&root].1));
        }
    }
    jobs.sort_by_key(|job| job.root);
    jobs
}

#[derive(Default)]
pub struct Policy {
    normal_since: Option<u64>,
    last_freeze: Option<u64>,
    last_thaw: Option<u64>,
}

impl Policy {
    pub fn decide(
        &mut self,
        now_s: u64,
        state: State,
        stop_enabled: bool,
        max_frozen_s: u64,
        jobs: &[Job],
    ) -> Vec<Action> {
        if state == State::Normal {
            self.normal_since.get_or_insert(now_s);
        } else {
            self.normal_since = None;
        }
        let gap_over = |last: Option<u64>| last.is_none_or(|at| now_s - at >= ACTION_GAP_S);
        let mut jobs: Vec<&Job> = jobs.iter().filter(|job| !job.released).collect();
        jobs.sort_by_key(|job| job.first_seen_s);

        if let Some(job) = jobs.iter().find(|job| job.stopping_since_s.is_some()) {
            let since = job.stopping_since_s.unwrap_or(now_s);
            return if now_s - since >= KILL_AFTER_S {
                vec![Action::Kill(job.scope.clone())]
            } else {
                vec![]
            };
        }
        let expired = jobs.iter().find(|job| {
            job.frozen_since_s
                .is_some_and(|at| now_s - at >= max_frozen_s)
        });
        let to_stop = match state {
            // a frozen job can look small once its memory is swapped out
            State::Stop => jobs
                .iter()
                .rfind(|job| job.used_mb >= SMALL_MB || job.frozen_since_s.is_some()),
            _ => expired,
        };
        if let Some(job) = to_stop
            && stop_enabled
        {
            return vec![Action::Terminate(job.scope.clone())];
        }
        if state == State::Pause
            && gap_over(self.last_freeze)
            && let Some(job) = jobs
                .iter()
                .rfind(|job| job.used_mb >= SMALL_MB && job.frozen_since_s.is_none())
        {
            self.last_freeze = Some(now_s);
            return vec![Action::Freeze(job.scope.clone())];
        }
        if self
            .normal_since
            .is_some_and(|at| now_s - at >= NORMAL_BEFORE_THAW_S)
            && gap_over(self.last_thaw)
            && let Some(job) = jobs.iter().find(|job| job.frozen_since_s.is_some())
        {
            self.last_thaw = Some(now_s);
            return vec![Action::Thaw(job.scope.clone())];
        }
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, ppid: u32, argv: &str, anon_mb: u64, agent_pid: Option<u32>) -> Proc {
        let argv: Vec<String> = argv.split(' ').map(String::from).collect();
        Proc {
            pid,
            ppid,
            start: 1,
            name: argv[0].clone(),
            argv,
            anon_mb,
            agent_pid,
            scope: None,
            cgroup: String::new(),
        }
    }

    fn find(procs: &[Proc]) -> Vec<NewJob> {
        find_new_jobs(&Config::default(), procs)
    }

    fn pids(job: &NewJob) -> Vec<u32> {
        let mut pids: Vec<u32> = job.members.iter().map(|m| m.0).collect();
        pids.sort();
        pids
    }

    const M: Option<u32> = Some(10);

    #[test]
    fn build_under_claude() {
        let jobs = find(&[
            p(10, 1, "claude", 300, None),
            p(11, 10, "zsh -c x", 5, M),
            p(12, 11, "java -jar wrapper.jar", 80, M),
            p(13, 12, "java Worker", 900, M),
        ]);
        assert_eq!(jobs.len(), 1);
        assert_eq!((jobs[0].root, pids(&jobs[0])), (12, vec![12, 13]));
        assert_eq!(jobs[0].verdict.class, Class::Heavy);
        assert_eq!(jobs[0].label, "java");
    }

    #[test]
    fn job_with_a_gradle_daemon_is_named_after_it() {
        let starter = p(20, 1, "java -jar gradle-wrapper.jar", 80, M);
        let daemon = p(21, 20, "java x.GradleDaemon", 80, M);
        assert_eq!(find(&[starter.clone(), daemon])[0].label, "Gradle daemon");
        assert_eq!(find(&[starter])[0].label, "Gradle starter");
    }

    #[test]
    fn job_takes_highest_class_in_tree() {
        let jobs = find(&[p(20, 1, "vitest run", 80, M), p(21, 20, "java x", 80, M)]);
        assert_eq!(jobs.len(), 1);
        assert_eq!((jobs[0].root, jobs[0].verdict.class), (20, Class::Heavy));
    }

    #[test]
    fn mcp_server_is_ignored() {
        let jobs = find(&[
            p(10, 1, "claude", 300, None),
            p(11, 10, "node mcp-wrapper.js", 30, None),
            p(12, 11, "java -jar modelchecker.jar mcp", 3000, None),
        ]);
        assert!(jobs.is_empty(), "{jobs:?}");
    }

    #[test]
    fn nested_claude_mcp_is_ignored() {
        let jobs = find(&[
            p(10, 1, "claude", 300, None),
            p(11, 10, "zsh -c x", 5, M),
            p(12, 11, "claude -p hi", 300, M),
            p(13, 12, "java -jar modelchecker.jar mcp", 3000, M),
        ]);
        assert!(jobs.is_empty(), "{jobs:?}");
    }

    #[test]
    fn nested_claude_command_is_found() {
        let jobs = find(&[
            p(10, 1, "claude", 300, None),
            p(12, 10, "claude -p hi", 300, M),
            p(13, 12, "java -jar a.jar", 90, Some(12)),
        ]);
        assert_eq!(jobs[0].root, 13);
    }

    #[test]
    fn detached_daemon_is_found() {
        assert_eq!(find(&[p(20, 1, "java GradleDaemon", 3000, M)])[0].root, 20);
    }

    #[test]
    fn large_unknown() {
        let procs = |mb| {
            [
                p(10, 1, "claude", 300, None),
                p(11, 10, "zsh -c x", 5, M),
                p(12, 11, "import a", mb, M),
                p(13, 12, "import b", 600, M),
            ]
        };
        let jobs = find(&procs(1500));
        assert_eq!(
            (jobs.len(), jobs[0].root, jobs[0].verdict.cap_mb),
            (1, 11, 10240)
        );
        assert_eq!(pids(&jobs[0]), vec![11, 12, 13]);
        assert!(find(&procs(100)).is_empty());
    }

    #[test]
    fn large_unknown_does_not_count_nested_claude() {
        let jobs = find(&[
            p(11, 1, "run-all.sh", 5, M),
            p(12, 11, "claude -p hi", 5000, M),
        ]);
        assert!(jobs.is_empty(), "{jobs:?}");
    }

    #[test]
    fn parents_of_claude_are_never_guarded() {
        let jobs = find(&[
            p(20, 1, "queue.sh", 5, M),
            p(21, 20, "claude -p hi", 300, M),
            p(22, 20, "import a", 2500, M),
        ]);
        assert_eq!(jobs.len(), 1);
        assert_eq!(pids(&jobs[0]), [22]);
        let jobs = find(&[
            p(30, 1, "java runner", 3000, M),
            p(31, 30, "claude -p hi", 300, M),
        ]);
        assert!(jobs.is_empty(), "{jobs:?}");
    }

    #[test]
    fn not_agent_is_ignored() {
        assert!(find(&[p(30, 1, "java IDE", 9000, None)]).is_empty());
    }

    #[test]
    fn already_guarded_is_ignored() {
        let mut java = p(12, 1, "java x", 80, M);
        java.scope = Some("agentheadroom-heavy-12-1.scope".into());
        assert!(find(&[java]).is_empty());
    }

    #[test]
    fn claude_inside_scope_is_reported() {
        let mut claude = p(14, 1, "claude", 80, M);
        claude.scope = Some("agentheadroom-heavy-12-1.scope".into());
        assert_eq!(
            scopes_with_claude(&[claude]),
            ["agentheadroom-heavy-12-1.scope"]
        );
        assert!(scopes_with_claude(&[p(14, 1, "claude", 80, M)]).is_empty());
    }

    #[test]
    fn parent_cycle_ends() {
        find(&[p(40, 41, "java x", 3000, M), p(41, 40, "import b", 3000, M)]);
    }

    fn job(scope: &str, first_seen_s: u64) -> Job {
        Job {
            scope: scope.into(),
            label: scope.into(),
            class: Class::Heavy,
            first_seen_s,
            used_mb: 1000,
            frozen_since_s: None,
            stopping_since_s: None,
            released: false,
        }
    }

    fn frozen(scope: &str, first_seen_s: u64, since: u64) -> Job {
        Job {
            frozen_since_s: Some(since),
            ..job(scope, first_seen_s)
        }
    }

    fn decide(policy: &mut Policy, now: u64, state: State, jobs: &[Job]) -> Vec<Action> {
        policy.decide(now, state, true, 600, jobs)
    }

    #[test]
    fn pause_freezes_newest_then_waits_10s() {
        let mut policy = Policy::default();
        assert_eq!(
            decide(&mut policy, 100, State::Pause, &[job("a", 1), job("b", 2)]),
            [Action::Freeze("b".into())]
        );
        let jobs = [job("a", 1), frozen("b", 2, 100)];
        assert_eq!(decide(&mut policy, 108, State::Pause, &jobs), []);
        assert_eq!(
            decide(&mut policy, 110, State::Pause, &jobs),
            [Action::Freeze("a".into())]
        );
    }

    #[test]
    fn small_job_is_skipped_unless_already_frozen() {
        let small = |job: Job| Job {
            used_mb: 499,
            ..job
        };
        let jobs = [job("a", 1), small(job("b", 2))];
        assert_eq!(
            decide(&mut Policy::default(), 100, State::Pause, &jobs),
            [Action::Freeze("a".into())]
        );
        assert_eq!(
            decide(&mut Policy::default(), 100, State::Stop, &jobs),
            [Action::Terminate("a".into())]
        );
        assert_eq!(
            decide(&mut Policy::default(), 100, State::Stop, &jobs[1..]),
            []
        );
        let swapped_out = [small(frozen("a", 1, 100))];
        assert_eq!(
            decide(&mut Policy::default(), 110, State::Stop, &swapped_out),
            [Action::Terminate("a".into())]
        );
        assert_eq!(
            decide(&mut Policy::default(), 700, State::Hold, &swapped_out),
            [Action::Terminate("a".into())]
        );
    }

    #[test]
    fn hold_does_nothing_to_running_jobs() {
        assert_eq!(
            decide(&mut Policy::default(), 100, State::Hold, &[job("a", 1)]),
            []
        );
    }

    #[test]
    fn stop_takes_newest_even_if_frozen() {
        let jobs = [job("a", 1), frozen("b", 2, 90)];
        assert_eq!(
            decide(&mut Policy::default(), 100, State::Stop, &jobs),
            [Action::Terminate("b".into())]
        );
    }

    #[test]
    fn only_one_stop_at_a_time() {
        let stopping = Job {
            stopping_since_s: Some(95),
            ..job("b", 2)
        };
        assert_eq!(
            decide(
                &mut Policy::default(),
                100,
                State::Stop,
                &[job("a", 1), stopping]
            ),
            []
        );
    }

    #[test]
    fn kill_after_10s() {
        let stopping = Job {
            stopping_since_s: Some(95),
            ..job("b", 2)
        };
        assert_eq!(
            decide(&mut Policy::default(), 105, State::Normal, &[stopping]),
            [Action::Kill("b".into())]
        );
    }

    #[test]
    fn frozen_10_minutes_is_stopped() {
        let jobs = [frozen("a", 1, 100)];
        assert_eq!(decide(&mut Policy::default(), 699, State::Hold, &jobs), []);
        assert_eq!(
            decide(&mut Policy::default(), 700, State::Hold, &jobs),
            [Action::Terminate("a".into())]
        );
    }

    #[test]
    fn stop_disabled_leaves_job_frozen() {
        let jobs = [frozen("a", 1, 100)];
        assert_eq!(
            Policy::default().decide(9000, State::Pause, false, 600, &jobs),
            []
        );
    }

    #[test]
    fn thaw_after_30s_normal_oldest_first() {
        let mut policy = Policy::default();
        let jobs = [frozen("b", 2, 50), frozen("a", 1, 60)];
        assert_eq!(decide(&mut policy, 100, State::Normal, &jobs), []);
        assert_eq!(decide(&mut policy, 110, State::Hold, &jobs), []);
        assert_eq!(decide(&mut policy, 112, State::Normal, &jobs), []);
        assert_eq!(decide(&mut policy, 140, State::Normal, &jobs), []);
        assert_eq!(
            decide(&mut policy, 142, State::Normal, &jobs),
            [Action::Thaw("a".into())]
        );
        assert_eq!(decide(&mut policy, 144, State::Normal, &jobs[..1]), []);
        assert_eq!(
            decide(&mut policy, 152, State::Normal, &jobs[..1]),
            [Action::Thaw("b".into())]
        );
    }

    #[test]
    fn released_job_is_never_touched() {
        let jobs = [Job {
            released: true,
            ..job("a", 1)
        }];
        assert_eq!(decide(&mut Policy::default(), 100, State::Pause, &jobs), []);
        assert_eq!(decide(&mut Policy::default(), 100, State::Stop, &jobs), []);
        let jobs = [Job {
            released: true,
            stopping_since_s: Some(1),
            ..frozen("a", 1, 1)
        }];
        assert_eq!(decide(&mut Policy::default(), 9000, State::Stop, &jobs), []);
    }
}
