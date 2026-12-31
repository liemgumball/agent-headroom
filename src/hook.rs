use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::core::jobs::is_claude_name;
use crate::linux::proc::read_stat;

const TIMEOUT: Duration = Duration::from_secs(1);
const MAX_ANSWER: u64 = 1 << 20;
const FAILED_EVENT: &str = "PostToolUseFailure";
const NOTICE_LIMIT: Duration = Duration::from_secs(5);
const NOTICE_RETRY: Duration = Duration::from_millis(200);

pub fn socket_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("AGENT_HEADROOM_SOCKET") {
        return Some(path.into());
    }
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("agent-headroom.sock"))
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

/// The Claude process that runs this hook.
fn agent_pid() -> Option<u32> {
    let mut pid = std::os::unix::process::parent_id();
    loop {
        let (parent, _, name) = read_stat(&PathBuf::from(format!("/proc/{pid}")))?;
        if is_claude_name(&name) {
            return Some(pid);
        }
        pid = parent;
    }
}

/// Tells the agent why an earlier job was killed or stopped. After a failed command it waits
/// for the service to look at a new kill.
fn notice(event: &str, socket: &Path) -> Option<String> {
    let failed = event == FAILED_EVENT;
    let ask = json!({"op": "notices", "agent_pid": agent_pid(), "failed": failed});
    let start = Instant::now();
    loop {
        let answer = request(socket, &ask).ok()?;
        if answer["answer"] == "wait" && start.elapsed() < NOTICE_LIMIT {
            sleep(NOTICE_RETRY);
            continue;
        }
        let output = json!({"hookSpecificOutput": {
            "hookEventName": event,
            "additionalContext": answer["text"].as_str()?,
        }});
        return Some(output.to_string());
    }
}

fn refusal(waited_s: u64, reason: &str) -> String {
    format!(
        "agent-headroom, the memory guard on this machine, did not run this command after waiting {waited_s} s: {reason}
This is an automatic check, not a decision by the user. Best fix: stop dev servers or builds that you started, or run a smaller command, then try again.
If that does not help, you may let this command through. Add a rule to ~/.config/agent-headroom/config.toml, before any other [[commands]] rule and after the top settings:
```
[[commands]]
match = \"<start of the command>*\"
class = \"light\"
```
It is used within 2 seconds, for all sessions. Check it with `agent-headroom config check`, run the command again, and tell the user what you changed. More details: `agent-headroom status` and `agent-headroom log`."
    )
}

/// Returns the refusal or a message for Claude Code, or `None` to let the command run.
/// Every problem with the input or the service lets the command run.
/// `limit` is used when the service does not say how long to wait.
pub fn run(input: &str, socket: &Path, limit: Duration, retry: Duration) -> Option<String> {
    let input: Value = serde_json::from_str(input).ok()?;
    if input["tool_name"] != "Bash" {
        return None;
    }
    if input["hook_event_name"] == FAILED_EVENT {
        return notice(FAILED_EVENT, socket);
    }
    let command = input["tool_input"]["command"].as_str()?;
    let start = Instant::now();
    for attempt in 0.. {
        let ask = json!({"op": "ask", "command": command, "attempt": attempt});
        let answer = request(socket, &ask).ok()?;
        if answer["answer"] != "wait" {
            return notice("PreToolUse", socket);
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
            "permissionDecisionReason": refusal(start.elapsed().as_secs(), reason),
        }});
        return Some(output.to_string());
    }
    None
}
