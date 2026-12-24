//! Appends every engine event, with a timestamp, to
//! `~/Library/Logs/Feather Scan/events.log`, for diagnosing timing and errors.
//! A status identical to the previous one is skipped.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::engine::{Event, EventSink};

const MAX_BYTES: u64 = 2 << 20;

fn log_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Logs/Feather Scan/events.log"))
}

struct Log {
    path: PathBuf,
    file: Option<File>,
    max_bytes: u64,
    last_status: Option<String>,
}

impl Log {
    fn open(path: PathBuf, max_bytes: u64) -> Log {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        Log {
            file: open_append(&path),
            path,
            max_bytes,
            last_status: None,
        }
    }

    fn write(&mut self, e: &Event) {
        let json = serde_json::to_string(e).unwrap_or_default();
        if matches!(e, Event::Status { .. }) {
            if self.last_status.as_ref() == Some(&json) {
                return;
            }
            self.last_status = Some(json.clone());
        }
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let line = format!("{{\"t\":{ms},\"event\":{json}}}\n");
        self.rotate_if_full(line.len() as u64);
        if let Some(f) = self.file.as_mut() {
            let _ = f.write_all(line.as_bytes());
        }
    }

    /// Moves the log to `events.log.old` when `incoming` more bytes would pass the limit.
    fn rotate_if_full(&mut self, incoming: u64) {
        let len = std::fs::metadata(&self.path).map_or(0, |m| m.len());
        if len > 0 && len + incoming > self.max_bytes {
            let _ = std::fs::rename(&self.path, self.path.with_extension("log.old"));
            self.file = open_append(&self.path);
        }
    }
}

fn open_append(path: &Path) -> Option<File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// Wraps `sink` so each event is also written to the log file.
pub fn wrap(sink: EventSink) -> EventSink {
    let Some(path) = log_path() else { return sink };
    let log = Mutex::new(Log::open(path, MAX_BYTES));
    Arc::new(move |e: Event| {
        if let Ok(mut log) = log.lock() {
            log.write(&e);
        }
        sink(e);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::State;

    fn temp_log(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("feather-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("events.log")
    }

    fn status(state: State) -> Event {
        Event::Status {
            state,
            message: "m".into(),
            scanner: None,
        }
    }

    #[test]
    fn skips_only_repeated_statuses() {
        let path = temp_log("repeat");
        let mut log = Log::open(path.clone(), MAX_BYTES);
        for e in [
            status(State::Ready),
            status(State::Ready),
            Event::Page { sheets: 1 },
            Event::Page { sheets: 1 },
            status(State::Ready),
            status(State::Offline),
            status(State::Ready),
        ] {
            log.write(&e);
        }
        // Ready, both pages, Offline, Ready.
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 5);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn rotates_while_open() {
        let path = temp_log("rotate");
        let mut log = Log::open(path.clone(), 200);
        for sheets in 0..50 {
            log.write(&Event::Page { sheets });
        }
        let old = path.with_extension("log.old");
        assert!(std::fs::metadata(&path).unwrap().len() <= 200);
        assert!(std::fs::metadata(&old).unwrap().len() <= 200);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.lines().last().unwrap().contains("\"sheets\":49"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
