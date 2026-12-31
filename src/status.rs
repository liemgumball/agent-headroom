use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::core::config::{Config, StateRules};
use crate::core::state::{Reading, State, skipped_rules, when_matches};
use crate::daemon::load_config;

const EVENTS_SHOWN: usize = 10;

const BOLD: &str = "1";
const RED: &str = "31";
const GREEN: &str = "32";
const YELLOW: &str = "33";
const GREY: &str = "90";

fn paint(text: &str, code: &str, color: bool) -> String {
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn event_color(event: &Value) -> &'static str {
    match event["event"].as_str().unwrap_or("") {
        _ if event["error"].is_string() => RED,
        "refused" | "stop" | "kill" | "oom_kill" | "claude_ended" => RED,
        "hold" | "pause" | "release" => YELLOW,
        "resume" => GREEN,
        _ => GREY,
    }
}

fn gb(mb: &Value) -> String {
    format!("{:.1}", mb.as_f64().unwrap_or(0.0) / 1024.0)
}

/// Local "Mon 28 Dec|17:24:05" for each time. The standard library knows no time zones.
fn local_times(times: &[u64]) -> io::Result<Vec<String>> {
    let mut date = Command::new("date")
        .args(["-f", "-", "+%a %-d %b %Y|%H:%M:%S"])
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let input: String = times.iter().map(|t| format!("@{t}\n")).collect();
    if let Some(mut stdin) = date.stdin.take() {
        // shortcut: written in one go, so keep it under the 64 KB of a pipe (about 5000 times)
        stdin.write_all(input.as_bytes())?;
    }
    let out = String::from_utf8_lossy(&date.wait_with_output()?.stdout).into_owned();
    Ok(out.lines().map(str::to_string).collect())
}

/// "node /long/path/vitest.mjs" becomes "node vitest.mjs".
fn short_job(job: &Value) -> String {
    let words = job.as_str().unwrap_or("").split(' ');
    let short = words.map(|word| match word.rsplit_once('/') {
        Some((_, name)) if word.starts_with('/') && !name.is_empty() => name,
        _ => word,
    });
    short.collect::<Vec<_>>().join(" ")
}

/// What happened, and the details.
fn describe(event: &Value) -> (String, String) {
    let name = event["event"].as_str().unwrap_or("");
    let dry = event["dry_run"] == true;
    let action = |done: &str, plan: &str| if dry { plan } else { done }.to_string();
    let free = || format!("{} GB free", gb(&event["machine"]["available_mb"]));
    let reason = || {
        let reason = event["reason"].as_str().unwrap_or("");
        reason.split(". ").next().unwrap_or("").to_string()
    };
    let (what, mut details) = match name {
        "cap" => {
            let limit = action("limited to", "would limit to");
            (
                "job found".into(),
                format!("{limit} {} GB", gb(&event["cap_mb"])),
            )
        }
        "cap_failed" => ("limit failed".into(), String::new()),
        "job_end" => (
            "job ended".into(),
            format!("used up to {} GB", gb(&event["peak_mb"])),
        ),
        "hold" => (action("command waited", "command would wait"), reason()),
        "refused" => ("command refused".into(), reason()),
        "pause" => (action("paused", "would pause"), free()),
        "resume" => (action("continued", "would continue"), free()),
        "stop" => (action("stopped", "would stop"), free()),
        "kill" => (action("force-stopped", "would force-stop"), free()),
        "oom_kill" => (
            "over its limit".into(),
            format!("Linux killed a process, limit {} GB", gb(&event["cap_mb"])),
        ),
        "release" => ("limit removed".into(), "Claude runs inside this job".into()),
        "claude_ended" => ("Claude ended".into(), free()),
        "config_changed" => ("config changed".into(), String::new()),
        "config_error" => ("config invalid".into(), String::new()),
        other => (other.to_string(), String::new()),
    };
    if let Some(error) = event["error"].as_str() {
        let separator = if details.is_empty() { "" } else { ", " };
        details += &format!("{separator}failed: {error}");
    }
    (what, details)
}

/// The last events in plain words, with a heading for each day.
pub fn log(events: &str, max: usize, color: bool) -> Vec<String> {
    let mut events: Vec<Value> = events
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str(line).ok())
        .take(max)
        .collect();
    events.reverse();
    if events.is_empty() {
        return Vec::new();
    }
    let seconds: Vec<u64> = events
        .iter()
        .map(|e| e["time"].as_u64().unwrap_or(0))
        .collect();
    let times = local_times(&seconds).unwrap_or_default();
    let rows: Vec<(String, String, String)> = events
        .iter()
        .map(|event| {
            let (what, details) = describe(event);
            (what, short_job(&event["job"]), details)
        })
        .collect();
    let what_width = rows.iter().map(|r| r.0.chars().count()).max().unwrap_or(0);
    let job_width = rows
        .iter()
        .map(|r| r.1.chars().count().min(32))
        .max()
        .unwrap_or(0);
    let (mut out, mut last_day) = (Vec::new(), "");
    for (i, (what, job, details)) in rows.iter().enumerate() {
        let (day, clock) = times
            .get(i)
            .and_then(|t| t.split_once('|'))
            .unwrap_or(("", "?"));
        if day != last_day {
            out.push(paint(day, BOLD, color));
            last_day = day;
        }
        let what = paint(
            &format!("{what:what_width$}"),
            event_color(&events[i]),
            color,
        );
        let line = format!("  {clock}  {what}  {job:job_width$}  {details}");
        out.push(line.trim_end().to_string());
    }
    out
}

/// The text of `agent-headroom status`. `events` is the content of the event log.
pub fn render(status: &Value, events: &str, color: bool) -> String {
    let text = |value: &Value| value.as_str().unwrap_or("").to_string();
    let mut out = Vec::new();
    if status["dry_run"] == true {
        out.push(paint(
            "DRY RUN: nothing is capped, paused or stopped",
            YELLOW,
            color,
        ));
    }
    if let Some(error) = status["config_error"].as_str() {
        out.push(paint(
            &format!("invalid config file, not used: {error}"),
            RED,
            color,
        ));
    }
    let machine = &status["machine"];
    let value = |value: &Value, unit: &str| {
        value
            .as_f64()
            .map_or_else(|| "unknown".to_string(), |v| format!("{v:.0}{unit}"))
    };
    let state = text(&status["state"]);
    let state_color = match state.as_str() {
        "Normal" => GREEN,
        "Hold" => YELLOW,
        _ => RED,
    };
    out.push(format!(
        "state: {} (profile {})",
        paint(&state, state_color, color),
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

    out.push(paint("\njobs:", BOLD, color));
    let jobs = status["jobs"].as_array().map_or(&[][..], Vec::as_slice);
    for job in jobs {
        let state = if job["frozen"] == true {
            paint("paused", YELLOW, color)
        } else {
            "running".to_string()
        };
        out.push(format!(
            "  {}  {}  {} of {} GB  {state}",
            short_job(&job["job"]),
            text(&job["class"]),
            gb(&job["used_mb"]),
            gb(&job["cap_mb"])
        ));
    }
    if jobs.is_empty() {
        out.push("  none".to_string());
    }

    out.push(paint("\nlast events:", BOLD, color));
    out.extend(log(events, EVENTS_SHOWN, color));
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

/// The text of `agent-headroom config check`, or the reason why the file is invalid.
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
        let text = render(&status(true), "", false);
        assert!(text.starts_with("DRY RUN: nothing is capped, paused or stopped\n"));
        assert!(!render(&status(false), "", false).contains("DRY RUN"));
    }

    #[test]
    fn status_shows_machine_jobs_and_events() {
        let events = "{\"time\":880,\"event\":\"cap\",\"job\":\"java x\"}\nbroken\n\
                      {\"time\":940,\"event\":\"hold\",\"job\":\"tsc -p\",\"reason\":\"low\"}\n";
        let text = render(&status(false), events, false);
        for part in [
            "Hold",
            "5.0 GB",
            "98%",
            "java GradleDaemon",
            "3.0 of 10.0 GB",
            "paused",
            "job found",
            "command waited",
        ] {
            assert!(text.contains(part), "{part} not in\n{text}");
        }
    }

    #[test]
    fn log_uses_plain_words() {
        let path = "/home/me/repo/node_modules/vitest/vitest.mjs";
        let events = [
            json!({"time": 1, "event": "cap", "job": format!("node {path}"), "cap_mb": 4096, "dry_run": true}),
            json!({"time": 2, "event": "job_end", "job": "node x", "peak_mb": 1536}),
            json!({"time": 3, "event": "hold", "job": "tsc", "dry_run": true,
                "reason": "4.5 GB free, this job needs about 2.0 GB. Retry later."}),
            json!({"time": 4, "event": "pause", "job": "java", "dry_run": true, "machine": {"available_mb": 3072}}),
            json!({"time": 5, "event": "pause", "job": "java", "error": "gone", "machine": {"available_mb": 3072}}),
            json!({"time": 6, "event": "claude_ended", "group": "a.scope", "machine": {"available_mb": 512}}),
            json!({"time": 7, "event": "brand_new", "job": "x"}),
        ];
        let text = events.map(|e| e.to_string()).join("\n");
        let lines = log(&text, 100, false);
        let words: Vec<String> = lines[1..]
            .iter()
            .map(|l| l.split_whitespace().skip(1).collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(
            words,
            [
                "job found node vitest.mjs would limit to 4.0 GB",
                "job ended node x used up to 1.5 GB",
                "command would wait tsc 4.5 GB free, this job needs about 2.0 GB",
                "would pause java 3.0 GB free",
                "paused java 3.0 GB free, failed: gone",
                "Claude ended 0.5 GB free",
                "brand_new x",
            ]
        );
        assert_eq!(
            log(&text, 2, false).len(),
            3,
            "one day and the last two events"
        );
    }

    #[test]
    fn log_has_one_heading_per_day_and_clock_times() {
        let day = 86_400;
        let events = [day * 10, day * 10 + 60, day * 12]
            .map(|t| json!({"time": t, "event": "config_changed"}).to_string());
        let lines = log(&events.join("\n"), 100, false);
        assert_eq!(lines.iter().filter(|l| l.ends_with("Jan 1970")).count(), 2);
        let clock = lines[1].split_whitespace().next().unwrap();
        assert_eq!((clock.len(), clock.matches(':').count()), (8, 2), "{clock}");
        assert!(log("", 10, false).is_empty());
    }

    #[test]
    fn colors_mark_problems_and_keep_the_text() {
        let events = ["cap", "hold", "stop", "resume"]
            .map(|e| json!({"time": 1, "event": e, "job": "x"}).to_string())
            .join("\n");
        let colored = log(&events, 10, true);
        let codes = ["\x1b[1m", "\x1b[90m", "\x1b[33m", "\x1b[31m", "\x1b[32m"];
        for (line, code) in colored.iter().zip(codes) {
            assert!(line.contains(code), "{code:?} not in {line:?}");
        }
        let plain = |text: &str| {
            let parts = text.split("\x1b[").enumerate();
            let parts = parts.map(|(i, p)| {
                if i == 0 {
                    p
                } else {
                    p.split_once('m').unwrap().1
                }
            });
            parts.collect::<String>()
        };
        assert_eq!(
            plain(&colored.join("\n")),
            log(&events, 10, false).join("\n")
        );
        let text = render(&status(true), &events, true);
        assert!(text.contains("\x1b[33mHold\x1b[0m"), "{text:?}");
        assert_eq!(plain(&text), render(&status(true), &events, false));
    }

    #[test]
    fn status_lists_skipped_rules_and_config_error() {
        let mut value = status(false);
        value["config_error"] = "unknown profile".into();
        let text = render(&value, "", false);
        assert!(text.contains("skipped rule: hold: no CPU temperature"));
        assert!(text.contains("invalid config file, not used: unknown profile"));
    }

    #[test]
    fn check_reports_invalid_file_and_prints_final_rules() {
        let path =
            std::env::temp_dir().join(format!("agent-headroom-check-{}.toml", std::process::id()));
        let reading = Reading {
            available_mb: 5000,
            swap_used_percent: Some(10.0),
            temp_c: Some(50.0),
        };
        std::fs::write(&path, "profile = \"fast\"").unwrap();
        assert!(check(&path, &reading).unwrap_err().contains("fast"));
        std::fs::write(
            &path,
            "profile = \"strict\"\n[states.stop]\nenabled = false\n\
             [[states.pause.when]]\navailable_below_gb = 6\n\
             [[states.hold.when]]\nswap_over_percent = 60\navailable_below_gb = 14\n\
             [[states.hold.when]]\ntemp_over_c = 85\nfor_seconds = 30",
        )
        .unwrap();
        let text = check(&path, &reading).unwrap();
        std::fs::remove_file(&path).unwrap();
        for part in [
            "profile: strict",
            "dry run: yes",
            "under 6.0 GB",
            "swap over 60% and under 14.0 GB",
            "CPU over 85°C for 30 s",
            "stop: off",
            "wait up to 5 min",
            "state now: Pause",
        ] {
            assert!(text.contains(part), "{part} not in\n{text}");
        }
    }
}
