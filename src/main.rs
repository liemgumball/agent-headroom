use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs};

use headroom::daemon::{self, Settings};
use headroom::linux::proc::Machine;
use headroom::{hook, status};
use serde_json::json;

const USAGE: &str = "usage: headroom daemon | hook | status | config check";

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
        .map_err(|e| format!("headroom is not running: {e}"))?;
    let events = fs::read_to_string(Settings::from_env().log).unwrap_or_default();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    println!("{}", status::render(&answer, &events, now));
    Ok(())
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
