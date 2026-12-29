use std::collections::HashMap;

use super::config::{States, When};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    pub available_mb: u64,
    pub swap_used_percent: Option<f64>,
    pub temp_c: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum State {
    Normal,
    Hold,
    Pause,
    Stop,
}

/// Whether every condition in the block is true now, without its duration.
/// A value the machine cannot provide never matches.
pub fn when_matches(when: &When, reading: &Reading) -> bool {
    let over = |limit: Option<f64>, value: Option<f64>| {
        limit.is_none_or(|limit| value.is_some_and(|value| value >= limit))
    };
    when.available_below_mb
        .is_none_or(|limit| reading.available_mb < limit)
        && over(when.swap_over_percent, reading.swap_used_percent)
        && over(when.temp_over_c, reading.temp_c)
}

pub fn skipped_rules(states: &States, reading: &Reading) -> Vec<String> {
    let mut skipped = Vec::new();
    for (name, rules) in [
        ("hold", &states.hold),
        ("pause", &states.pause),
        ("stop", &states.stop),
    ] {
        for when in rules.when.iter().filter(|_| rules.enabled) {
            if when.temp_over_c.is_some() && reading.temp_c.is_none() {
                skipped.push(format!("{name}: no CPU temperature on this machine"));
            }
            if when.swap_over_percent.is_some() && reading.swap_used_percent.is_none() {
                skipped.push(format!("{name}: no swap on this machine"));
            }
        }
    }
    skipped
}

#[derive(Default)]
pub struct StateTracker {
    since: HashMap<(State, usize), u64>,
}

impl StateTracker {
    pub fn tick(&mut self, now_s: u64, states: &States, reading: &Reading) -> State {
        let mut current = State::Normal;
        for (state, rules) in [
            (State::Hold, &states.hold),
            (State::Pause, &states.pause),
            (State::Stop, &states.stop),
        ] {
            for (index, when) in rules.when.iter().enumerate() {
                if !rules.enabled || !when_matches(when, reading) {
                    self.since.remove(&(state, index));
                    continue;
                }
                let since = *self.since.entry((state, index)).or_insert(now_s);
                if now_s - since >= when.for_seconds {
                    current = state;
                }
            }
        }
        current
    }
}

#[cfg(test)]
mod tests {
    use super::super::config::Config;
    use super::*;

    fn reading(available_mb: u64) -> Reading {
        Reading {
            available_mb,
            swap_used_percent: None,
            temp_c: None,
        }
    }

    #[test]
    fn severest_state_wins() {
        let states = Config::default().states;
        let mut tracker = StateTracker::default();
        assert_eq!(tracker.tick(0, &states, &reading(1000)), State::Pause);
        assert_eq!(tracker.tick(29, &states, &reading(1000)), State::Pause);
        assert_eq!(tracker.tick(30, &states, &reading(1000)), State::Stop);
        assert_eq!(tracker.tick(31, &states, &reading(5000)), State::Hold);
        assert_eq!(tracker.tick(32, &states, &reading(9000)), State::Normal);
    }

    #[test]
    fn timer_restarts() {
        let states = Config::default().states;
        let mut tracker = StateTracker::default();
        tracker.tick(0, &states, &reading(1000));
        tracker.tick(20, &states, &reading(9000));
        assert_eq!(tracker.tick(31, &states, &reading(1000)), State::Pause);
    }

    #[test]
    fn full_swap_alone_is_normal() {
        let mut full = reading(17000);
        full.swap_used_percent = Some(98.0);
        let states = Config::default().states;
        assert_eq!(
            StateTracker::default().tick(0, &states, &full),
            State::Normal
        );
        full.available_mb = 8000;
        assert_eq!(StateTracker::default().tick(0, &states, &full), State::Hold);
        full.available_mb = 4000;
        assert_eq!(
            StateTracker::default().tick(0, &states, &full),
            State::Pause
        );
    }

    #[test]
    fn missing_temperature_is_skipped() {
        let states = Config::default().states;
        let mut tracker = StateTracker::default();
        tracker.tick(0, &states, &reading(17000));
        assert_eq!(tracker.tick(60, &states, &reading(17000)), State::Normal);
        let skipped = skipped_rules(&states, &reading(17000));
        assert!(
            skipped
                .iter()
                .any(|s| s.contains("hold") && s.contains("temperature")),
            "{skipped:?}"
        );
        let complete = Reading {
            available_mb: 1,
            swap_used_percent: Some(0.0),
            temp_c: Some(50.0),
        };
        assert!(skipped_rules(&states, &complete).is_empty());
    }

    #[test]
    fn hot_cpu_holds_and_disabled_state_is_ignored() {
        let mut states = Config::default().states;
        let hot = Reading {
            temp_c: Some(92.0),
            ..reading(17000)
        };
        let mut tracker = StateTracker::default();
        tracker.tick(0, &states, &hot);
        assert_eq!(tracker.tick(30, &states, &hot), State::Hold);
        states.hold.enabled = false;
        assert_eq!(tracker.tick(32, &states, &hot), State::Normal);
    }
}
