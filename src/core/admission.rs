use super::classify::Verdict;
use super::config::{Class, StateRules, States};
use super::state::{Reading, State, when_matches};

#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Run,
    Wait { reason: String },
}

#[derive(Debug, Clone, Copy)]
pub struct JobUse {
    pub first_seen_s: u64,
    pub used_mb: u64,
}

const RESERVE_S: u64 = 60;
/// A command that needs memory shows up as a job within this time.
const APPEAR_S: u64 = 10;

#[derive(Default)]
pub struct Admissions {
    recent: Vec<(u64, u64)>, // admitted at, expected MB
}

impl Admissions {
    pub fn ask(
        &mut self,
        now_s: u64,
        verdict: &Verdict,
        reading: &Reading,
        state: State,
        states: &States,
        jobs: &[JobUse],
    ) -> Answer {
        if verdict.class < Class::Medium {
            return Answer::Run;
        }
        self.recent.retain(|(at, _)| {
            let age = now_s.saturating_sub(*at);
            age <= APPEAR_S || age <= RESERVE_S && jobs.iter().any(|job| job.first_seen_s >= *at)
        });
        let forecast = Reading {
            available_mb: reading
                .available_mb
                .saturating_sub(self.reserved_mb(jobs) + verdict.expected_mb),
            ..*reading
        };
        let hits = |rules: &StateRules| {
            rules.enabled && rules.when.iter().any(|w| when_matches(w, &forecast))
        };
        let fits = !hits(&states.pause) && !hits(&states.stop);
        let highest_ok = if verdict.class == Class::Heavy {
            State::Normal
        } else {
            State::Hold
        };
        if fits && state <= highest_ok {
            self.recent.push((now_s, verdict.expected_mb));
            return Answer::Run;
        }
        let too_hot = states.hold.when.iter().any(|w| {
            w.temp_over_c.is_some() && w.available_below_mb.is_none() && when_matches(w, reading)
        });
        let reason = match reading.temp_c {
            Some(temp) if fits && too_hot => format!("CPU is at {temp:.0}°C. Retry later."),
            _ => format!(
                "{:.1} GB free, this job needs about {:.1} GB. Stop a dev server or retry later.",
                reading.available_mb as f64 / 1024.0,
                verdict.expected_mb as f64 / 1024.0
            ),
        };
        Answer::Wait { reason }
    }

    /// Memory promised to commands that started recently and have not used it yet.
    fn reserved_mb(&self, jobs: &[JobUse]) -> u64 {
        let Some((oldest, _)) = self.recent.first() else {
            return 0;
        };
        let promised: u64 = self.recent.iter().map(|(_, mb)| mb).sum();
        let used: u64 = jobs
            .iter()
            .filter(|job| job.first_seen_s >= *oldest)
            .map(|job| job.used_mb)
            .sum();
        promised.saturating_sub(used)
    }
}

#[cfg(test)]
mod tests {
    use super::super::classify::classify_command;
    use super::super::config::Config;
    use super::*;

    const GRADLE: &str = "./gradlew build";
    const TSC: &str = "tsc -p .";

    fn ask(
        a: &mut Admissions,
        now: u64,
        command: &str,
        gb: u64,
        state: State,
        jobs: &[JobUse],
    ) -> Answer {
        let cfg = Config::default();
        let reading = Reading {
            available_mb: gb * 1024,
            swap_used_percent: None,
            temp_c: Some(60.0),
        };
        a.ask(
            now,
            &classify_command(&cfg, command),
            &reading,
            state,
            &cfg.states,
            jobs,
        )
    }

    fn runs(command: &str, gb: u64, state: State) -> bool {
        ask(&mut Admissions::default(), 0, command, gb, state, &[]) == Answer::Run
    }

    #[test]
    fn spec_forecast_table() {
        assert!(runs(TSC, 12, State::Normal));
        assert!(runs(GRADLE, 12, State::Normal));
        assert!(!runs(GRADLE, 9, State::Normal));
        assert!(runs(TSC, 9, State::Normal));
    }

    #[test]
    fn second_build_sees_reservation() {
        let mut a = Admissions::default();
        assert_eq!(ask(&mut a, 0, GRADLE, 15, State::Normal, &[]), Answer::Run);
        assert_ne!(ask(&mut a, 1, GRADLE, 15, State::Normal, &[]), Answer::Run);
        assert_eq!(ask(&mut a, 61, GRADLE, 15, State::Normal, &[]), Answer::Run);
    }

    #[test]
    fn reservation_shrinks_with_use() {
        let mut a = Admissions::default();
        ask(&mut a, 0, GRADLE, 15, State::Normal, &[]);
        let mut b = Admissions::default();
        ask(&mut b, 0, GRADLE, 15, State::Normal, &[]);
        let idle = JobUse {
            first_seen_s: 2,
            used_mb: 0,
        };
        assert_ne!(
            ask(&mut b, 30, TSC, 10, State::Normal, &[idle]),
            Answer::Run
        );
        let job = JobUse {
            first_seen_s: 2,
            used_mb: 5120,
        };
        assert_eq!(ask(&mut a, 30, TSC, 10, State::Normal, &[job]), Answer::Run);
    }

    #[test]
    fn medium_runs_in_hold() {
        assert!(runs(TSC, 9, State::Hold));
        assert!(!runs(GRADLE, 17, State::Hold));
        assert!(!runs(TSC, 17, State::Pause));
        assert!(runs("git status", 1, State::Stop));
        assert!(runs("./unknown.sh", 1, State::Stop));
    }

    #[test]
    fn reasons_name_the_cause() {
        let Answer::Wait { reason } =
            ask(&mut Admissions::default(), 0, GRADLE, 9, State::Normal, &[])
        else {
            panic!("expected wait");
        };
        assert_eq!(
            reason,
            "9.0 GB free, this job needs about 6.0 GB. Stop a dev server or retry later."
        );
        let cfg = Config::default();
        let hot = Reading {
            available_mb: 20000,
            swap_used_percent: None,
            temp_c: Some(92.4),
        };
        let verdict = classify_command(&cfg, GRADLE);
        let answer = Admissions::default().ask(0, &verdict, &hot, State::Hold, &cfg.states, &[]);
        assert_eq!(
            answer,
            Answer::Wait {
                reason: "CPU is at 92°C. Retry later.".into()
            }
        );
    }

    #[test]
    fn finished_command_gives_its_memory_back() {
        let mut a = Admissions::default();
        assert_eq!(
            ask(&mut a, 0, "cargo fmt", 15, State::Normal, &[]),
            Answer::Run
        );
        assert_ne!(ask(&mut a, 10, GRADLE, 15, State::Normal, &[]), Answer::Run);
        assert_eq!(ask(&mut a, 11, GRADLE, 15, State::Normal, &[]), Answer::Run);
    }

    #[test]
    fn late_request_does_not_break_the_clock() {
        let mut a = Admissions::default();
        ask(&mut a, 5, GRADLE, 15, State::Normal, &[]);
        assert_ne!(ask(&mut a, 4, GRADLE, 15, State::Normal, &[]), Answer::Run);
    }
}
