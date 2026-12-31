use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

const MAX_BYTES: u64 = 5 << 20;

pub struct EventLog {
    path: PathBuf,
    file: File,
}

impl EventLog {
    pub fn open(path: &Path) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        Ok(EventLog {
            path: path.to_path_buf(),
            file: Self::append(path)?,
        })
    }

    fn append(path: &Path) -> io::Result<File> {
        OpenOptions::new().create(true).append(true).open(path)
    }

    /// Adds one line. A full disk must not stop the service, so errors only go to stderr.
    pub fn write(&mut self, event: &str, mut fields: Value) {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        fields["time"] = time.into();
        fields["event"] = event.into();
        if let Err(error) = self.try_write(&fields) {
            eprintln!("cannot write {}: {error}", self.path.display());
        }
    }

    fn try_write(&mut self, line: &Value) -> io::Result<()> {
        if self.file.metadata()?.len() > MAX_BYTES {
            fs::rename(&self.path, self.path.with_extension("jsonl.1"))?;
            self.file = Self::append(&self.path)?;
        }
        writeln!(self.file, "{line}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn log_rotates_above_5_mb() {
        let dir = std::env::temp_dir().join(format!("agent-headroom-log-{}", std::process::id()));
        let path = dir.join("state/events.jsonl");
        let mut log = EventLog::open(&path).unwrap();
        log.write("cap", json!({"job": "java x"}));
        let line: Value = serde_json::from_str(fs::read_to_string(&path).unwrap().trim()).unwrap();
        assert_eq!(
            (line["event"].as_str(), line["job"].as_str()),
            (Some("cap"), Some("java x"))
        );
        assert!(line["time"].as_u64().unwrap() > 1_700_000_000);

        log.write("big", json!({"x": "y".repeat(6 << 20)}));
        log.write("after", json!({}));
        assert!(fs::metadata(&path).unwrap().len() < 1000);
        assert!(
            fs::metadata(dir.join("state/events.jsonl.1"))
                .unwrap()
                .len()
                > 5 << 20
        );

        let mut again = EventLog::open(&path).unwrap();
        again.write("next", json!({}));
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }
}
