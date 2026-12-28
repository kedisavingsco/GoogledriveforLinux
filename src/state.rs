use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

use crate::config::TransferMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferDirection {
    Upload,
    Download,
}

impl TransferDirection {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::Download => "download",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "download" => Self::Download,
            _ => Self::Upload,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemStatus {
    Pending,
    Verifying,
    Transferring,
    Paused,
    Completed,
    Skipped,
    Failed,
    CleaningUp,
}

impl ItemStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Verifying => "verifying",
            Self::Transferring => "transferring",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
            Self::CleaningUp => "cleaning_up",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "pending" => Self::Pending,
            "verifying" => Self::Verifying,
            "transferring" => Self::Transferring,
            "paused" => Self::Paused,
            "completed" => Self::Completed,
            "skipped" => Self::Skipped,
            "failed" => Self::Failed,
            "cleaning_up" => Self::CleaningUp,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub id: String,
    pub mode: TransferMode,
    pub local_path: PathBuf,
    pub remote_folder_id: String,
    pub remote_folder_name: String,
    pub status: String,
    pub total_files: u64,
    pub completed_files: u64,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferItemRecord {
    pub id: String,
    pub job_id: String,
    pub direction: TransferDirection,
    pub local_path: PathBuf,
    pub remote_id: Option<String>,
    pub remote_parent_id: Option<String>,
    pub relative_path: String,
    pub file_size: u64,
    pub local_md5: Option<String>,
    pub remote_md5: Option<String>,
    pub bytes_transferred: u64,
    pub resumable_uri: Option<String>,
    pub status: ItemStatus,
    pub error_message: Option<String>,
    pub attempts: u32,
    pub updated_at: String,
}

/// Persistent SQLite state store for jobs, per-file resumable transfer state, and crash recovery.
#[derive(Clone)]
pub struct StateStore {
    conn: Arc<Mutex<Connection>>,
}

impl StateStore {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)
            .with_context(|| format!("Failed to open SQLite state DB at {}", db_path.display()))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        store.init_schema()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY,
                mode TEXT NOT NULL,
                local_path TEXT NOT NULL,
                remote_folder_id TEXT NOT NULL,
                remote_folder_name TEXT NOT NULL,
                status TEXT NOT NULL,
                total_files INTEGER NOT NULL DEFAULT 0,
                completed_files INTEGER NOT NULL DEFAULT 0,
                total_bytes INTEGER NOT NULL DEFAULT 0,
                transferred_bytes INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS transfer_items (
                id TEXT PRIMARY KEY,
                job_id TEXT NOT NULL,
                direction TEXT NOT NULL,
                local_path TEXT NOT NULL,
                remote_id TEXT,
                remote_parent_id TEXT,
                relative_path TEXT NOT NULL,
                file_size INTEGER NOT NULL DEFAULT 0,
                local_md5 TEXT,
                remote_md5 TEXT,
                bytes_transferred INTEGER NOT NULL DEFAULT 0,
                resumable_uri TEXT,
                status TEXT NOT NULL,
                error_message TEXT,
                attempts INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL,
                FOREIGN KEY(job_id) REFERENCES jobs(id)
            );

            CREATE INDEX IF NOT EXISTS idx_items_job_status
                ON transfer_items(job_id, status);
            ",
        )?;
        Ok(())
    }

    pub fn create_job(
        &self,
        mode: TransferMode,
        local_path: &Path,
        remote_folder_id: &str,
        remote_folder_name: &str,
    ) -> Result<JobRecord> {
        let now = Utc::now().to_rfc3339();
        let job = JobRecord {
            id: Uuid::new_v4().to_string(),
            mode,
            local_path: local_path.to_path_buf(),
            remote_folder_id: remote_folder_id.to_string(),
            remote_folder_name: remote_folder_name.to_string(),
            status: "running".to_string(),
            total_files: 0,
            completed_files: 0,
            total_bytes: 0,
            transferred_bytes: 0,
            created_at: now.clone(),
            updated_at: now,
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO jobs (id, mode, local_path, remote_folder_id, remote_folder_name, status,
             total_files, completed_files, total_bytes, transferred_bytes, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 0, 0, ?7, ?8)",
            params![
                job.id,
                job.mode.as_str(),
                job.local_path.to_string_lossy(),
                job.remote_folder_id,
                job.remote_folder_name,
                job.status,
                job.created_at,
                job.updated_at,
            ],
        )?;
        Ok(job)
    }

    pub fn update_job_totals(
        &self,
        job_id: &str,
        status: &str,
        total_files: u64,
        completed_files: u64,
        total_bytes: u64,
        transferred_bytes: u64,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE jobs SET status=?2, total_files=?3, completed_files=?4,
             total_bytes=?5, transferred_bytes=?6, updated_at=?7 WHERE id=?1",
            params![
                job_id,
                status,
                total_files as i64,
                completed_files as i64,
                total_bytes as i64,
                transferred_bytes as i64,
                now,
            ],
        )?;
        Ok(())
    }

    pub fn insert_item(&self, item: &TransferItemRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO transfer_items (
                id, job_id, direction, local_path, remote_id, remote_parent_id,
                relative_path, file_size, local_md5, remote_md5, bytes_transferred,
                resumable_uri, status, error_message, attempts, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            params![
                item.id,
                item.job_id,
                item.direction.as_str(),
                item.local_path.to_string_lossy(),
                item.remote_id,
                item.remote_parent_id,
                item.relative_path,
                item.file_size as i64,
                item.local_md5,
                item.remote_md5,
                item.bytes_transferred as i64,
                item.resumable_uri,
                item.status.as_str(),
                item.error_message,
                item.attempts as i64,
                item.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn update_item_progress(
        &self,
        item_id: &str,
        status: ItemStatus,
        bytes_transferred: u64,
        resumable_uri: Option<&str>,
        remote_id: Option<&str>,
        error_message: Option<&str>,
        attempts: u32,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE transfer_items
             SET status=?2, bytes_transferred=?3, resumable_uri=?4,
                 remote_id=COALESCE(?5, remote_id), error_message=?6,
                 attempts=?7, updated_at=?8
             WHERE id=?1",
            params![
                item_id,
                status.as_str(),
                bytes_transferred as i64,
                resumable_uri,
                remote_id,
                error_message,
                attempts as i64,
                now,
            ],
        )?;
        Ok(())
    }

    /// On startup after an unexpected crash or disconnect, reset in-flight items back to
    /// `Paused` while preserving their `resumable_uri` and `bytes_transferred` so the
    /// integrity engine can resume them safely.
    pub fn recover_interrupted_items(&self) -> Result<usize> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let count = conn.execute(
            "UPDATE transfer_items
             SET status = 'paused', updated_at = ?1
             WHERE status IN ('transferring', 'verifying', 'cleaning_up')",
            params![now],
        )?;
        Ok(count)
    }

    pub fn list_items_for_job(&self, job_id: &str) -> Result<Vec<TransferItemRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, job_id, direction, local_path, remote_id, remote_parent_id,
                    relative_path, file_size, local_md5, remote_md5, bytes_transferred,
                    resumable_uri, status, error_message, attempts, updated_at
             FROM transfer_items WHERE job_id = ?1 ORDER BY rowid ASC",
        )?;
        let rows = stmt.query_map(params![job_id], Self::map_item_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_resumable_items(&self) -> Result<Vec<TransferItemRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, job_id, direction, local_path, remote_id, remote_parent_id,
                    relative_path, file_size, local_md5, remote_md5, bytes_transferred,
                    resumable_uri, status, error_message, attempts, updated_at
             FROM transfer_items
             WHERE status IN ('pending', 'paused', 'failed')
             ORDER BY rowid ASC",
        )?;
        let rows = stmt.query_map([], Self::map_item_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_recent_items(&self, limit: usize) -> Result<Vec<TransferItemRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, job_id, direction, local_path, remote_id, remote_parent_id,
                    relative_path, file_size, local_md5, remote_md5, bytes_transferred,
                    resumable_uri, status, error_message, attempts, updated_at
             FROM transfer_items
             ORDER BY rowid DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], Self::map_item_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    fn map_item_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TransferItemRecord> {
        Ok(TransferItemRecord {
            id: row.get(0)?,
            job_id: row.get(1)?,
            direction: TransferDirection::from_str_lossy(&row.get::<_, String>(2)?),
            local_path: PathBuf::from(row.get::<_, String>(3)?),
            remote_id: row.get(4)?,
            remote_parent_id: row.get(5)?,
            relative_path: row.get(6)?,
            file_size: row.get::<_, i64>(7)? as u64,
            local_md5: row.get(8)?,
            remote_md5: row.get(9)?,
            bytes_transferred: row.get::<_, i64>(10)? as u64,
            resumable_uri: row.get(11)?,
            status: ItemStatus::from_str_lossy(&row.get::<_, String>(12)?),
            error_message: row.get(13)?,
            attempts: row.get::<_, i64>(14)? as u32,
            updated_at: row.get(15)?,
        })
    }
}
