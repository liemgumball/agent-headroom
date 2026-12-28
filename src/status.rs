use std::path::Path;

use serde_json::Value;

use crate::core::config::{Config, StateRules};
use crate::core::state::{Reading, State, skipped_rules, when_matches};
use crate::daemon::load_config;

const EVENTS_SHOWN: usize = 10;

fn gb(mb: &Value) -> String {
    format!("{:.1}", mb.as_f64().unwrap_or(0.0) / 1024.0)
}

/// The text of `headroom status`. `events` is the content of the event log.
pub fn render(status: &Value, events: &str, now: u64) -> String {
    let text = |value: &Value| value.as_str().unwrap_or("").to_string();
    let mut out = Vec::new();
    if status["dry_run"] == true {
        out.push("DRY RUN: nothing is capped, paused or stopped".to_string());
    }
    if let Some(error) = status["config_error"].as_str() {
        out.push(format!("invalid config, using defaults: {error}"));
    }
    let machine = &status["machine"];
    let value = |value: &Value, unit: &str| {
        value
            .as_f64()
            .map_or_else(|| "unknown".to_string(), |v| format!("{v:.0}{unit}"))
    };
    out.push(format!(
        "state: {} (profile {})",
        text(&status["state"]),
        text(&status["profile"])
    ));
    out.push(format!(
        "memory: {} GB available, swap used: {}, CPU: {}",
        gb(&machine["available_mb"]),
        value(&machine["swap_used_percent"], "%"),
        value(&machine["temp_c"], "°C")
    ));
    for rule in status["skipped_rules"].as_array().into_iter().flatten() {
        out.push(format!("skipped rule: {}", text(rule)));
    }

    out.push("\njobs:".to_string());
    let jobs = status["jobs"].as_array().map_or(&[][..], Vec::as_slice);
    for job in jobs {
        let state = if job["frozen"] == true {
            "paused"
        } else {
            "running"
        };
        out.push(format!(
            "  {}  {}  {} of {} GB  {state}",
            text(&job["job"]),
            text(&job["class"]),
            gb(&job["used_mb"]),
            gb(&job["cap_mb"])
        ));
    }
    if jobs.is_empty() {
        out.push("  none".to_string());
    }

    out.push("\nlast events:".to_string());
    let events: Vec<Value> = events
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str(line).ok())
        .take(EVENTS_SHOWN)
        .collect();
    for event in events.iter().rev() {
        let minutes = now.saturating_sub(event["time"].as_u64().unwrap_or(now)) / 60;
        let details = ["event", "job", "reason", "error"].map(|key| text(&event[key]));
        let details: Vec<String> = details.into_iter().filter(|d| !d.is_empty()).collect();
        out.push(format!("  {minutes} min ago  {}", details.join("  ")));
    }
    out.join("\n")
}

fn rules_text(name: &str, rules: &StateRules) -> String {
    if !rules.enabled {
        return format!("{name}: off");
    }
    let blocks: Vec<String> = rules
        .when
        .iter()
        .map(|when| {
            let mut parts = Vec::new();
            if let Some(percent) = when.swap_over_percent {
                parts.push(format!("swap over {percent}%"));
            }
            if let Some(temp) = when.temp_over_c {
                parts.push(format!("CPU over {temp}°C"));
            }
            if let Some(mb) = when.available_below_mb {
                parts.push(format!("under {:.1} GB", mb as f64 / 1024.0));
            }
            let mut block = parts.join(" and ");
            if when.for_seconds > 0 {
                block += &format!(" for {} s", when.for_seconds);
            }
            block
        })
        .collect();
    format!("{name}: {}", blocks.join(", or "))
}

/// The text of `headroom config check`, or the reason why the file is invalid.
pub fn check(path: &Path, reading: &Reading) -> Result<String, String> {
    let cfg: Config = load_config(path)?;
    let states = &cfg.states;
    let now = [
        (State::Stop, &states.stop),
        (State::Pause, &states.pause),
        (State::Hold, &states.hold),
    ]
    .into_iter()
    .find(|(_, rules)| rules.enabled && rules.when.iter().any(|w| when_matches(w, reading)))
    .map_or(State::Normal, |(state, _)| state);
    let class = |name: &str, limits: crate::core::config::ClassLimits| {
        format!(
            "{name}: expects {:.1} GB, cap {:.1} GB",
            limits.expected_mb as f64 / 1024.0,
            limits.cap_mb as f64 / 1024.0
        )
    };
    let mut out = vec![
        format!("profile: {}", cfg.profile),
        format!("dry run: {}", if cfg.dry_run { "yes" } else { "no" }),
        rules_text("hold", &states.hold),
        rules_text("pause", &states.pause),
        rules_text("stop", &states.stop),
        format!(
            "wait up to {} min before a command is refused",
            states.max_wait_minutes
        ),
        format!("stop a job after {} min paused", states.max_frozen_minutes),
        class("medium", cfg.medium),
        class("heavy", cfg.heavy),
        format!(
            "all jobs together: cap {:.1} GB",
            cfg.total_cap_mb as f64 / 1024.0
        ),
        format!("own command rules: {}", cfg.commands.len()),
    ];
    for rule in skipped_rules(states, reading) {
        out.push(format!("skipped rule: {rule}"));
    }
    out.push(format!("state now: {now:?} (without waiting times)"));
    Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(dry_run: bool) -> Value {
        json!({
            "dry_run": dry_run, "profile": "balanced", "config_error": null, "state": "Hold",
            "machine": {"available_mb": 5120, "swap_used_percent": 98.4, "temp_c": null},
            "skipped_rules": ["hold: no CPU temperature on this machine"],
            "jobs": [{"job": "java GradleDaemon", "class": "Heavy", "used_mb": 3072, "cap_mb": 10240, "frozen": true}]
        })
    }

    #[test]
    fn status_shows_dry_run_first() {
        let text = render(&status(true), "", 0);
        assert!(text.starts_with("DRY RUN: nothing is capped, paused or stopped\n"));
        assert!(!render(&status(false), "", 0).contains("DRY RUN"));
    }

    #[test]
    fn status_shows_machine_jobs_and_events() {
        let events = "{\"time\":880,\"event\":\"cap\",\"job\":\"java x\"}\nbroken\n\
                      {\"time\":940,\"event\":\"hold\",\"job\":\"tsc -p\",\"reason\":\"low\"}\n";
        let text = render(&status(false), events, 1000);
        for part in [
            "Hold",
            "5.0 GB",
            "98%",
            "java GradleDaemon",
            "3.0 of 10.0 GB",
            "paused",
            "2 min ago  cap  java x",
            "1 min ago  hold  tsc -p  low",
        ] {
            assert!(text.contains(part), "{part} not in\n{text}");
        }
    }

    #[test]
    fn status_lists_skipped_rules_and_config_error() {
        let mut value = status(false);
        value["config_error"] = "unknown profile".into();
        let text = render(&value, "", 0);
        assert!(text.contains("skipped rule: hold: no CPU temperature"));
        assert!(text.contains("invalid config, using defaults: unknown profile"));
    }

    #[test]
    fn check_reports_invalid_file_and_prints_final_rules() {
        let path = std::env::temp_dir().join(format!("headroom-check-{}.toml", std::process::id()));
        let reading = Reading {
            available_mb: 5000,
            swap_used_percent: Some(10.0),
            temp_c: Some(50.0),
        };
        std::fs::write(&path, "profile = \"fast\"").unwrap();
        assert!(check(&path, &reading).unwrap_err().contains("fast"));
        std::fs::write(
            &path,
            "profile = \"strict\"\n[states.stop]\nenabled = false",
        )
        .unwrap();
        let text = check(&path, &reading).unwrap();
        std::fs::remove_file(&path).unwrap();
        for part in [
            "profile: strict",
            "dry run: yes",
            "under 6.0 GB",
            "swap over 70% and under 10.0 GB",
            "CPU over 85°C for 30 s",
            "stop: off",
            "wait up to 5 min",
            "state now: Pause",
        ] {
            assert!(text.contains(part), "{part} not in\n{text}");
        }
    }
}
