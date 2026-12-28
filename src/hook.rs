use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(1);
const MAX_ANSWER: u64 = 1 << 20;

pub fn socket_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HEADROOM_SOCKET") {
        return Some(path.into());
    }
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("headroom.sock"))
}

pub fn request(socket: &Path, body: &Value) -> io::Result<Value> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    writeln!(stream, "{body}")?;
    let mut line = String::new();
    BufReader::new(stream.take(MAX_ANSWER)).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

/// Returns the refusal for Claude Code, or `None` to let the command run.
/// Every problem with the input or the service lets the command run.
pub fn run(input: &str, socket: &Path, limit: Duration, retry: Duration) -> Option<String> {
    let input: Value = serde_json::from_str(input).ok()?;
    if input["tool_name"] != "Bash" {
        return None;
    }
    let command = input["tool_input"]["command"].as_str()?;
    let start = Instant::now();
    for attempt in 0.. {
        let ask = json!({"op": "ask", "command": command, "attempt": attempt});
        let answer = request(socket, &ask).ok()?;
        if answer["answer"] != "wait" {
            return None;
        }
        if start.elapsed() + retry <= limit {
            sleep(retry);
            continue;
        }
        let reason = answer["reason"]
            .as_str()
            .unwrap_or("not enough free memory");
        let refused = json!({"op": "refused", "command": command, "reason": reason});
        let _ = request(socket, &refused);
        let output = json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": format!("headroom: {reason}"),
        }});
        return Some(output.to_string());
    }
    None
}
