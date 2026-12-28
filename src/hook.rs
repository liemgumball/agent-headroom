use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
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

/// Runs `work` in a thread and gives up on it after `limit`.
pub fn with_deadline<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new().spawn(move || sender.send(work()))?;
    receiver
        .recv_timeout(limit)
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
}

pub fn request(socket: &Path, body: &Value) -> io::Result<Value> {
    let (socket, body) = (socket.to_path_buf(), body.to_string());
    // connecting to a Unix socket has no timeout of its own
    with_deadline(2 * TIMEOUT, move || {
        let mut stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        writeln!(stream, "{body}")?;
        let mut line = String::new();
        BufReader::new(stream.take(MAX_ANSWER)).read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    })
}

/// Returns the refusal for Claude Code, or `None` to let the command run.
/// Every problem with the input or the service lets the command run.
/// `limit` is used when the service does not say how long to wait.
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
        let limit = answer["max_wait_s"]
            .as_u64()
            .map_or(limit, Duration::from_secs);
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
