use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_headroom::core::config::Config;
use agent_headroom::hook;
use serde_json::{Value, json};

const BUILD: &str = r#"{"tool_name":"Bash","tool_input":{"command":"./gradlew build"}}"#;

fn socket(name: &str) -> PathBuf {
    let path =
        std::env::temp_dir().join(format!("agent-headroom-{}-{name}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

/// Answers with each line in turn and repeats the last one. Returns the requests it got.
fn serve(path: &Path, answers: Vec<&'static str>) -> Arc<Mutex<Vec<Value>>> {
    let listener = UnixListener::bind(path).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let requests = seen.clone();
    std::thread::spawn(move || {
        for (i, stream) in listener.incoming().enumerate() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            requests
                .lock()
                .unwrap()
                .push(serde_json::from_str(&line).unwrap());
            let _ = writeln!(stream, "{}", answers[i.min(answers.len() - 1)]);
        }
    });
    seen
}

fn run(input: &str, path: &Path) -> Option<String> {
    hook::run(
        input,
        path,
        Duration::from_millis(50),
        Duration::from_millis(10),
    )
}

#[test]
fn no_service_lets_command_run() {
    assert_eq!(run(BUILD, &socket("none")), None);
}

#[test]
fn silent_service_lets_command_run() {
    let path = socket("silent");
    let _listener = UnixListener::bind(&path).unwrap();
    let start = Instant::now();
    assert_eq!(run(BUILD, &path), None);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn broken_answer_lets_command_run() {
    for (name, answer) in [
        ("text", "what"),
        ("empty", ""),
        ("other", r#"{"answer":"maybe"}"#),
    ] {
        let path = socket(name);
        serve(&path, vec![answer]);
        assert_eq!(run(BUILD, &path), None, "{name}");
    }
}

#[test]
fn waits_then_runs() {
    let path = socket("waits");
    let seen = serve(
        &path,
        vec![r#"{"answer":"wait","reason":"low"}"#, r#"{"answer":"run"}"#],
    );
    assert_eq!(run(BUILD, &path), None);
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen[0],
        json!({"op": "ask", "command": "./gradlew build", "attempt": 0})
    );
    assert_eq!(seen[1]["attempt"], 1);
}

#[test]
fn denies_with_reason() {
    let path = socket("denies");
    let seen = serve(&path, vec![r#"{"answer":"wait","reason":"3 GB free"}"#]);
    let out: Value = serde_json::from_str(&run(BUILD, &path).unwrap()).unwrap();
    let out = &out["hookSpecificOutput"];
    assert_eq!(out["hookEventName"], "PreToolUse");
    assert_eq!(out["permissionDecision"], "deny");
    let text = out["permissionDecisionReason"].as_str().unwrap();
    assert!(text.contains("after waiting 0 s: 3 GB free\n"), "{text}");
    assert!(
        text.contains("~/.config/agent-headroom/config.toml"),
        "{text}"
    );
    // the example has to be a valid config
    let rule = text.split("```").nth(1).unwrap();
    assert_eq!(Config::parse(rule).unwrap().commands.len(), 1);
    assert_eq!(seen.lock().unwrap().last().unwrap()["op"], "refused");
}

const FAILED: &str = r#"{"hook_event_name":"PostToolUseFailure","tool_name":"Bash","tool_input":{"command":"./gradlew build"},"error":"Exit code 137"}"#;

fn context(out: Option<String>) -> Value {
    let out: Value = serde_json::from_str(&out.unwrap()).unwrap();
    out["hookSpecificOutput"].clone()
}

#[test]
fn failed_command_waits_for_the_kill_message() {
    let path = socket("failed");
    let seen = serve(
        &path,
        vec![r#"{"answer":"wait"}"#, r#"{"answer":"ok","text":"killed"}"#],
    );
    assert_eq!(
        context(run(FAILED, &path)),
        json!({"hookEventName": "PostToolUseFailure", "additionalContext": "killed"})
    );
    let seen = seen.lock().unwrap();
    assert_eq!(
        (&seen[0]["op"], &seen[0]["failed"]),
        (&json!("notices"), &json!(true))
    );
    assert_eq!(seen.len(), 2);
}

#[test]
fn failed_command_without_a_kill_says_nothing() {
    let path = socket("plain");
    let seen = serve(&path, vec![r#"{"answer":"ok"}"#]);
    assert_eq!(run(FAILED, &path), None);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn next_command_brings_the_kill_message_and_still_runs() {
    let path = socket("next");
    serve(
        &path,
        vec![r#"{"answer":"run"}"#, r#"{"answer":"ok","text":"killed"}"#],
    );
    // no permissionDecision: the normal permission check still applies
    assert_eq!(
        context(run(BUILD, &path)),
        json!({"hookEventName": "PreToolUse", "additionalContext": "killed"})
    );
}

#[test]
fn bad_input_lets_command_run() {
    let path = socket("bad");
    let seen = serve(&path, vec![r#"{"answer":"wait","reason":"low"}"#]);
    for input in [
        "",
        "not json",
        "{}",
        r#"{"tool_name":"Read","tool_input":{"command":"x"}}"#,
    ] {
        assert_eq!(run(input, &path), None);
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn stuck_request_ends_at_the_deadline() {
    let start = Instant::now();
    let stuck = hook::with_deadline(Duration::from_millis(50), || {
        std::thread::sleep(Duration::from_secs(5));
        Ok(1)
    });
    assert!(stuck.is_err());
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(
        hook::with_deadline(Duration::from_secs(1), || Ok(2)).unwrap(),
        2
    );
}

#[test]
fn service_sets_the_waiting_time() {
    let path = socket("limit");
    let seen = serve(
        &path,
        vec![r#"{"answer":"wait","reason":"low","max_wait_s":0}"#],
    );
    let start = Instant::now();
    let (long, retry) = (Duration::from_secs(5), Duration::from_millis(500));
    assert!(hook::run(BUILD, &path, long, retry).is_some());
    assert!(start.elapsed() < Duration::from_millis(400));
    assert_eq!(seen.lock().unwrap().len(), 2, "one ask and one refused");
}
