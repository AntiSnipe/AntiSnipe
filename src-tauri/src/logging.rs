use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write as IoWrite;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const MAX_RING_ENTRIES: usize = 500;

pub struct LogRing {
    pub entries: VecDeque<String>,
}

impl LogRing {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(MAX_RING_ENTRIES + 1),
        }
    }

    pub fn push(&mut self, entry: String) {
        if self.entries.len() >= MAX_RING_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    pub fn last_n(&self, n: usize) -> Vec<String> {
        let skip = self.entries.len().saturating_sub(n);
        self.entries.iter().skip(skip).cloned().collect()
    }
}

pub struct Logger {
    pub ring: Arc<Mutex<LogRing>>,
    pub log_file: Mutex<Option<File>>,
}

impl Logger {
    pub fn new(log_path: Option<PathBuf>) -> Arc<Self> {
        let log_file = log_path.and_then(|p| {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .ok()
        });

        Arc::new(Self {
            ring: Arc::new(Mutex::new(LogRing::new())),
            log_file: Mutex::new(log_file),
        })
    }

    pub fn log(&self, level: &str, msg: &str) {
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ");
        let entry = format!("[{}] [{}] {}", now, level, msg);
        eprintln!("{}", entry);

        if let Ok(mut ring) = self.ring.lock() {
            ring.push(entry.clone());
        }

        if let Ok(mut file_guard) = self.log_file.lock() {
            if let Some(ref mut f) = *file_guard {
                let _ = writeln!(f, "{}", entry);
            }
        }
    }

    pub fn info(&self, msg: &str) {
        self.log("INFO", msg);
    }

    pub fn warn(&self, msg: &str) {
        self.log("WARN", msg);
    }

    pub fn error(&self, msg: &str) {
        self.log("ERROR", msg);
    }

    pub fn net(&self, msg: &str) {
        self.log("NET", msg);
    }

    pub fn last_n(&self, n: usize) -> Vec<String> {
        self.ring
            .lock()
            .map(|r| r.last_n(n))
            .unwrap_or_default()
    }
}
