use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

const MAX_IN_MEMORY_LOGS: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogLevel {
    Info,
    Transfer,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Transfer => "TRANSFER",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub timestamp: DateTime<Local>,
    pub level: LogLevel,
    pub category: String,
    pub message: String,
}

impl LogEntry {
    pub fn format_line(&self) -> String {
        format!(
            "[{}] [{:<8}] [{}] {}",
            self.timestamp.format("%Y-%m-%d %H:%M:%S"),
            self.level.as_str(),
            self.category,
            self.message
        )
    }
}

/// Persistent + real-time broadcast logger.
/// Writes every log entry to a daily rotating log file and broadcasts it to the UI.
#[derive(Clone)]
pub struct AppLogger {
    log_dir: PathBuf,
    history: Arc<Mutex<VecDeque<LogEntry>>>,
    file_lock: Arc<Mutex<()>>,
    tx: broadcast::Sender<LogEntry>,
}

impl AppLogger {
    pub fn new(log_dir: PathBuf) -> std::io::Result<Self> {
        fs::create_dir_all(&log_dir)?;
        let (tx, _) = broadcast::channel(512);
        Ok(Self {
            log_dir,
            history: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_IN_MEMORY_LOGS))),
            file_lock: Arc::new(Mutex::new(())),
            tx,
        })
    }

    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    pub fn current_log_file(&self) -> PathBuf {
        let date = Local::now().format("%Y-%m-%d");
        self.log_dir.join(format!("mintdrive-{date}.log"))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<LogEntry> {
        self.tx.subscribe()
    }

    pub fn recent_entries(&self) -> Vec<LogEntry> {
        self.history
            .lock()
            .map(|h| h.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn log(&self, level: LogLevel, category: impl Into<String>, message: impl Into<String>) {
        let entry = LogEntry {
            timestamp: Local::now(),
            level,
            category: category.into(),
            message: message.into(),
        };

        let line = entry.format_line();

        // Append to daily log file
        if let Ok(_guard) = self.file_lock.lock() {
            let path = self.current_log_file();
            if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
                let _ = writeln!(file, "{line}");
            }
        }

        // Store in memory ring buffer
        if let Ok(mut hist) = self.history.lock() {
            if hist.len() >= MAX_IN_MEMORY_LOGS {
                hist.pop_front();
            }
            hist.push_back(entry.clone());
        }

        // Broadcast to live UI listeners
        let _ = self.tx.send(entry);
    }

    pub fn info(&self, category: &str, message: impl Into<String>) {
        self.log(LogLevel::Info, category, message);
    }

    pub fn transfer(&self, category: &str, message: impl Into<String>) {
        self.log(LogLevel::Transfer, category, message);
    }

    pub fn warn(&self, category: &str, message: impl Into<String>) {
        self.log(LogLevel::Warn, category, message);
    }

    pub fn error(&self, category: &str, message: impl Into<String>) {
        self.log(LogLevel::Error, category, message);
    }
}
