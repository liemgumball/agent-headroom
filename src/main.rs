use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;
use std::{env, fs};

use agent_headroom::daemon::{self, Settings};
use agent_headroom::linux::proc::Machine;
use agent_headroom::{hook, status};
use serde_json::json;

const USAGE: &str = "usage: agent-headroom daemon | hook | status | log | config check";
const EVENTS_SHOWN: usize = 1000;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["daemon"] => daemon::run(false).map_err(|e| e.to_string()),
        ["daemon", "--thaw-all"] => daemon::run(true).map_err(|e| e.to_string()),
        ["hook"] => {
            run_hook();
            Ok(())
        }
        ["status"] => show_status(),
        ["log"] => {
            show_log();
            Ok(())
        }
        ["config", "check"] => check_config(),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run_hook() {
    let mut input = Vec::new();
    let _ = io::stdin().read_to_end(&mut input);
    let input = String::from_utf8_lossy(&input);
    if let Some(socket) = hook::socket_path()
        && let Some(refusal) = hook::run(
            &input,
            &socket,
            Duration::from_secs(300),
            Duration::from_secs(5),
        )
    {
        println!("{refusal}");
    }
}

fn show_status() -> Result<(), String> {
    let socket = hook::socket_path().ok_or("XDG_RUNTIME_DIR is not set")?;
    let answer = hook::request(&socket, &json!({"op": "status"}))
        .map_err(|e| format!("agent-headroom is not running: {e}"))?;
    println!("{}", status::render(&answer, &read_events(), use_color()));
    Ok(())
}

fn use_color() -> bool {
    io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

/// The older half of the log first, if there is one.
fn read_events() -> String {
    let path = Settings::from_env().log;
    let read = |path: &Path| fs::read_to_string(path).unwrap_or_default();
    read(&path.with_extension("jsonl.1")) + &read(&path)
}

fn show_log() {
    let lines = status::log(&read_events(), EVENTS_SHOWN, use_color());
    let text = if lines.is_empty() {
        "no events yet".to_string()
    } else {
        lines.join("\n")
    };
    // `agent-headroom log | head` closes the pipe early
    let _ = writeln!(io::stdout(), "{text}");
}

fn check_config() -> Result<(), String> {
    let reading = Machine::new(Path::new("/proc"), Path::new("/sys"))
        .read()
        .map_err(|e| e.to_string())?;
    let path = Settings::from_env().config;
    let text = status::check(&path, &reading).map_err(|e| format!("{}: {e}", path.display()))?;
    println!("{text}");
    Ok(())
}
