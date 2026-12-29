use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use uuid::Uuid;
use walkdir::WalkDir;

use crate::config::{ConflictPolicy, DateFilter, TransferMode};
use crate::drive::{DriveBackend, DriveFile};
use crate::integrity::{
    cleanup_part_file, compute_file_fingerprint, conflict_copy_path, part_file_path,
    verify_and_finalize_download, verify_local_file, IntegrityStatus,
};
use crate::logging::AppLogger;
use crate::state::{ItemStatus, StateStore, TransferDirection, TransferItemRecord};

#[derive(Debug, Clone)]
pub struct TransferProgressSnapshot {
    pub active_job_id: Option<String>,
    pub active_file: Option<String>,
    pub active_direction: Option<TransferDirection>,
    pub total_files: u64,
    pub completed_files: u64,
    pub skipped_files: u64,
    pub failed_files: u64,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub speed_bytes_per_sec: f64,
    pub eta_seconds: Option<u64>,
    pub is_running: bool,
    pub is_paused: bool,
    pub is_connected: bool,
    pub status_message: String,
}

impl Default for TransferProgressSnapshot {
    fn default() -> Self {
        Self {
            active_job_id: None,
            active_file: None,
            active_direction: None,
            total_files: 0,
            completed_files: 0,
            skipped_files: 0,
            failed_files: 0,
            total_bytes: 0,
            transferred_bytes: 0,
            speed_bytes_per_sec: 0.0,
            eta_seconds: None,
            is_running: false,
            is_paused: false,
            is_connected: true,
            status_message: "Idle".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobSummary {
    pub job_id: String,
    pub completed: u64,
    pub skipped: u64,
    pub failed: u64,
    pub paused: u64,
}

#[derive(Clone)]
pub struct EngineSettings {
    pub chunk_size_bytes: usize,
    pub max_retries: u32,
    pub retry_base_delay_ms: u64,
    pub conflict_policy: ConflictPolicy,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            chunk_size_bytes: 8 * 1024 * 1024,
            max_retries: 5,
            retry_base_delay_ms: 800,
            conflict_policy: ConflictPolicy::OverwriteIfHashDiffers,
        }
    }
}

/// Core failsafe transfer & sync engine.
/// Handles recursive folder upload/download, selected files, 1-way & 2-way sync,
/// resumable chunked uploads/downloads, MD5 & size verification, broken file cleanup,
/// and instant pause / master disconnect control.
pub struct TransferEngine<B: DriveBackend> {
    backend: Arc<B>,
    store: StateStore,
    logger: AppLogger,
    settings: Arc<Mutex<EngineSettings>>,
    master_connected: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    progress: Arc<Mutex<TransferProgressSnapshot>>,
    progress_tx: broadcast::Sender<TransferProgressSnapshot>,
}

impl<B: DriveBackend> Clone for TransferEngine<B> {
    fn clone(&self) -> Self {
        Self {
            backend: Arc::clone(&self.backend),
            store: self.store.clone(),
            logger: self.logger.clone(),
            settings: Arc::clone(&self.settings),
            master_connected: Arc::clone(&self.master_connected),
            paused: Arc::clone(&self.paused),
            progress: Arc::clone(&self.progress),
            progress_tx: self.progress_tx.clone(),
        }
    }
}

impl<B: DriveBackend> TransferEngine<B> {
    pub fn new(
        backend: Arc<B>,
        store: StateStore,
        logger: AppLogger,
        settings: EngineSettings,
    ) -> Self {
        let (progress_tx, _) = broadcast::channel(256);
        Self {
            backend,
            store,
            logger,
            settings: Arc::new(Mutex::new(settings)),
            master_connected: Arc::new(AtomicBool::new(true)),
            paused: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(Mutex::new(TransferProgressSnapshot::default())),
            progress_tx,
        }
    }

    pub fn backend(&self) -> &Arc<B> {
        &self.backend
    }

    pub fn store(&self) -> &StateStore {
        &self.store
    }

    pub fn subscribe_progress(&self) -> broadcast::Receiver<TransferProgressSnapshot> {
        self.progress_tx.subscribe()
    }

    pub fn current_progress(&self) -> TransferProgressSnapshot {
        self.progress.lock().unwrap().clone()
    }

    pub fn update_settings(&self, new_settings: EngineSettings) {
        *self.settings.lock().unwrap() = new_settings;
    }

    /// Master switch: when set to `false`, completely disconnects syncing and halts all transfers.
    pub fn set_master_connected(&self, connected: bool) {
        self.master_connected.store(connected, Ordering::SeqCst);
        if connected {
            self.logger.info("Engine", "Master switch ON — Drive connectivity enabled.");
        } else {
            self.logger.warn(
                "Engine",
                "Master switch OFF — Disconnected from Drive. All transfers & sync paused safely.",
            );
        }
        self.update_progress(|p| {
            p.is_connected = connected;
            if !connected {
                p.is_running = false;
                p.speed_bytes_per_sec = 0.0;
                p.eta_seconds = None;
                p.status_message = "Disconnected (Offline)".to_string();
            } else if !p.is_running {
                p.status_message = "Connected — Idle".to_string();
            }
        });
    }

    pub fn is_master_connected(&self) -> bool {
        self.master_connected.load(Ordering::SeqCst)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        if paused {
            self.logger.info("Engine", "Transfers paused by user.");
        } else {
            self.logger.info("Engine", "Transfers resumed by user.");
        }
        self.update_progress(|p| {
            p.is_paused = paused;
            if paused {
                p.speed_bytes_per_sec = 0.0;
                p.eta_seconds = None;
                p.status_message = "Paused".to_string();
            }
        });
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    fn should_halt(&self) -> bool {
        self.is_paused() || !self.is_master_connected()
    }

    fn update_progress(&self, f: impl FnOnce(&mut TransferProgressSnapshot)) {
        let snap = {
            let mut guard = self.progress.lock().unwrap();
            f(&mut guard);
            guard.clone()
        };
        let _ = self.progress_tx.send(snap);
    }

    /// Recursively uploads a local folder and ALL of its subfolders to a remote Drive folder.
    pub async fn upload_folder_recursive(
        &self,
        local_dir: &Path,
        remote_parent_id: &str,
        remote_folder_name: &str,
    ) -> Result<JobSummary> {
        self.upload_folder_recursive_filtered(local_dir, remote_parent_id, remote_folder_name, None)
            .await
    }

    /// Recursively uploads multiple selected local folders (each with all its subfolders)
    /// into `remote_parent_id`, optionally ignoring files older than `date_filter`.
    pub async fn upload_multiple_folders_recursive(
        &self,
        local_dirs: &[PathBuf],
        remote_parent_id: &str,
        date_filter: Option<&DateFilter>,
    ) -> Result<JobSummary> {
        if !self.is_master_connected() {
            bail!("Cannot start upload while disconnected. Enable the Connect switch first.");
        }
        let mut agg = JobSummary {
            job_id: "multi-folder-upload".to_string(),
            completed: 0,
            skipped: 0,
            failed: 0,
            paused: 0,
        };
        for dir in local_dirs {
            if self.should_halt() {
                break;
            }
            if !dir.is_dir() {
                continue;
            }
            let folder_name = dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Uploaded Folder");
            let sum = self
                .upload_folder_recursive_filtered(dir, remote_parent_id, folder_name, date_filter)
                .await?;
            agg.job_id = sum.job_id;
            agg.completed += sum.completed;
            agg.skipped += sum.skipped;
            agg.failed += sum.failed;
            agg.paused += sum.paused;
        }
        Ok(agg)
    }

    /// Recursively uploads a local folder and ALL of its subfolders, optionally ignoring files
    /// whose modified/created timestamp is strictly before `date_filter.cutoff_utc`.
    pub async fn upload_folder_recursive_filtered(
        &self,
        local_dir: &Path,
        remote_parent_id: &str,
        remote_folder_name: &str,
        date_filter: Option<&DateFilter>,
    ) -> Result<JobSummary> {
        if !self.is_master_connected() {
            bail!("Cannot start upload while disconnected. Enable the Connect switch first.");
        }
        if !local_dir.is_dir() {
            bail!("Local path is not a directory: {}", local_dir.display());
        }

        let job = self.store.create_job(
            TransferMode::UploadFolder,
            local_dir,
            remote_parent_id,
            remote_folder_name,
        )?;
        self.logger.info(
            "Upload",
            format!(
                "Starting recursive folder upload: {} -> Drive folder '{}' ({}){}",
                local_dir.display(),
                remote_folder_name,
                remote_parent_id,
                date_filter
                    .map(|df| format!(" [ignoring files before {}]", df.cutoff_utc.format("%Y-%m-%d")))
                    .unwrap_or_default()
            ),
        );

        // Ensure top-level remote folder exists
        let root_remote = self
            .ensure_remote_folder(remote_parent_id, remote_folder_name)
            .await?;

        let mut dir_id_map: HashMap<PathBuf, String> = HashMap::new();
        dir_id_map.insert(local_dir.to_path_buf(), root_remote.id.clone());

        let mut queued_items = Vec::new();
        let mut total_bytes = 0u64;
        let mut filtered_out = 0u64;

        for entry in WalkDir::new(local_dir).into_iter().filter_map(|e| e.ok()) {
            let path = entry.path();
            if path == local_dir {
                continue;
            }
            let rel = path.strip_prefix(local_dir).unwrap_or(path);
            let rel_str = rel.to_string_lossy().to_string();

            // Skip temporary mintdrive part files
            if rel_str.ends_with(crate::integrity::PART_EXTENSION) {
                continue;
            }

            if entry.file_type().is_dir() {
                let parent_local = path.parent().unwrap_or(local_dir);
                let parent_remote_id = dir_id_map
                    .get(parent_local)
                    .cloned()
                    .unwrap_or_else(|| root_remote.id.clone());
                let folder_name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("folder");
                let remote_sub = self
                    .ensure_remote_folder(&parent_remote_id, folder_name)
                    .await?;
                dir_id_map.insert(path.to_path_buf(), remote_sub.id);
            } else if entry.file_type().is_file() {
                if let Some(df) = date_filter {
                    if !df.includes_local_file(path) {
                        filtered_out += 1;
                        self.logger.transfer(
                            "Filter",
                            format!(
                                "IGNORED '{}' — older than cutoff {}",
                                rel_str,
                                df.cutoff_utc.format("%Y-%m-%d")
                            ),
                        );
                        continue;
                    }
                }
                let parent_local = path.parent().unwrap_or(local_dir);
                let parent_remote_id = dir_id_map
                    .get(parent_local)
                    .cloned()
                    .unwrap_or_else(|| root_remote.id.clone());
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                total_bytes += size;

                let item = TransferItemRecord {
                    id: Uuid::new_v4().to_string(),
                    job_id: job.id.clone(),
                    direction: TransferDirection::Upload,
                    local_path: path.to_path_buf(),
                    remote_id: None,
                    remote_parent_id: Some(parent_remote_id),
                    relative_path: rel_str,
                    file_size: size,
                    local_md5: None,
                    remote_md5: None,
                    bytes_transferred: 0,
                    resumable_uri: None,
                    status: ItemStatus::Pending,
                    error_message: None,
                    attempts: 0,
                    updated_at: Utc::now().to_rfc3339(),
                };
                self.store.insert_item(&item)?;
                queued_items.push(item);
            }
        }

        self.store.update_job_totals(
            &job.id,
            "running",
            queued_items.len() as u64,
            0,
            total_bytes,
            0,
        )?;

        let mut summary = self.execute_items(&job.id, queued_items, total_bytes).await?;
        summary.skipped += filtered_out;
        Ok(summary)
    }

    /// Uploads a specific list of selected local files to a remote Drive folder.
    pub async fn upload_selected_files(
        &self,
        local_files: &[PathBuf],
        remote_folder_id: &str,
        remote_folder_name: &str,
    ) -> Result<JobSummary> {
        self.upload_selected_files_filtered(local_files, remote_folder_id, remote_folder_name, None)
            .await
    }

    /// Uploads a specific list of selected local files, optionally ignoring files older than `date_filter`.
    pub async fn upload_selected_files_filtered(
        &self,
        local_files: &[PathBuf],
        remote_folder_id: &str,
        remote_folder_name: &str,
        date_filter: Option<&DateFilter>,
    ) -> Result<JobSummary> {
        if !self.is_master_connected() {
            bail!("Cannot start upload while disconnected. Enable the Connect switch first.");
        }
        let base_path = local_files
            .first()
            .and_then(|p| p.parent())
            .unwrap_or_else(|| Path::new("."));
        let job = self.store.create_job(
            TransferMode::UploadFiles,
            base_path,
            remote_folder_id,
            remote_folder_name,
        )?;
        self.logger.info(
            "Upload",
            format!(
                "Uploading {} selected file(s) -> Drive folder '{}'{}",
                local_files.len(),
                remote_folder_name,
                date_filter
                    .map(|df| format!(" [ignoring files before {}]", df.cutoff_utc.format("%Y-%m-%d")))
                    .unwrap_or_default()
            ),
        );

        let mut queued_items = Vec::new();
        let mut total_bytes = 0u64;
        let mut filtered_out = 0u64;

        for file_path in local_files {
            if !file_path.is_file() {
                continue;
            }
            if let Some(df) = date_filter {
                if !df.includes_local_file(file_path) {
                    filtered_out += 1;
                    self.logger.transfer(
                        "Filter",
                        format!(
                            "IGNORED '{}' — older than cutoff {}",
                            file_path.display(),
                            df.cutoff_utc.format("%Y-%m-%d")
                        ),
                    );
                    continue;
                }
            }
            let size = fs::metadata(file_path)?.len();
            total_bytes += size;
            let rel = file_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let item = TransferItemRecord {
                id: Uuid::new_v4().to_string(),
                job_id: job.id.clone(),
                direction: TransferDirection::Upload,
                local_path: file_path.clone(),
                remote_id: None,
                remote_parent_id: Some(remote_folder_id.to_string()),
                relative_path: rel,
                file_size: size,
                local_md5: None,
                remote_md5: None,
                bytes_transferred: 0,
                resumable_uri: None,
                status: ItemStatus::Pending,
                error_message: None,
                attempts: 0,
                updated_at: Utc::now().to_rfc3339(),
            };
            self.store.insert_item(&item)?;
            queued_items.push(item);
        }

        self.store.update_job_totals(
            &job.id,
            "running",
            queued_items.len() as u64,
            0,
            total_bytes,
            0,
        )?;

        let mut summary = self.execute_items(&job.id, queued_items, total_bytes).await?;
        summary.skipped += filtered_out;
        Ok(summary)
    }

    /// Recursively downloads a remote Drive folder and ALL of its subfolders to a local directory.
    pub async fn download_folder_recursive(
        &self,
        remote_folder_id: &str,
        remote_folder_name: &str,
        local_dest_dir: &Path,
    ) -> Result<JobSummary> {
        if !self.is_master_connected() {
            bail!("Cannot start download while disconnected. Enable the Connect switch first.");
        }
        fs::create_dir_all(local_dest_dir)?;

        let job = self.store.create_job(
            TransferMode::DownloadFolder,
            local_dest_dir,
            remote_folder_id,
            remote_folder_name,
        )?;
        self.logger.info(
            "Download",
            format!(
                "Starting recursive folder download: Drive '{}' ({}) -> {}",
                remote_folder_name,
                remote_folder_id,
                local_dest_dir.display()
            ),
        );

        let mut queued_items = Vec::new();
        let mut total_bytes = 0u64;

        // Iterative BFS over remote folder tree so arbitrarily deep subfolders work without stack overflow
        let mut stack: Vec<(String, PathBuf, String)> = vec![(
            remote_folder_id.to_string(),
            local_dest_dir.to_path_buf(),
            String::new(),
        )];

        while let Some((folder_id, local_dir, rel_prefix)) = stack.pop() {
            fs::create_dir_all(&local_dir)?;
            let children = self.backend.list_children(&folder_id).await?;
            for child in children {
                if child.trashed {
                    continue;
                }
                let child_rel = if rel_prefix.is_empty() {
                    child.name.clone()
                } else {
                    format!("{rel_prefix}/{}", child.name)
                };
                let child_local = local_dir.join(&child.name);

                if child.is_folder() {
                    fs::create_dir_all(&child_local)?;
                    stack.push((child.id.clone(), child_local, child_rel));
                } else if child.is_google_workspace_doc() {
                    self.logger.warn(
                        "Download",
                        format!(
                            "Skipping native Google Workspace doc '{}' ({}) — binary files only for hash-verified sync",
                            child_rel, child.mime_type
                        ),
                    );
                } else {
                    let size = child.size.unwrap_or(0);
                    total_bytes += size;
                    let item = TransferItemRecord {
                        id: Uuid::new_v4().to_string(),
                        job_id: job.id.clone(),
                        direction: TransferDirection::Download,
                        local_path: child_local,
                        remote_id: Some(child.id),
                        remote_parent_id: Some(folder_id.clone()),
                        relative_path: child_rel,
                        file_size: size,
                        local_md5: None,
                        remote_md5: child.md5_checksum,
                        bytes_transferred: 0,
                        resumable_uri: None,
                        status: ItemStatus::Pending,
                        error_message: None,
                        attempts: 0,
                        updated_at: Utc::now().to_rfc3339(),
                    };
                    self.store.insert_item(&item)?;
                    queued_items.push(item);
                }
            }
        }

        self.store.update_job_totals(
            &job.id,
            "running",
            queued_items.len() as u64,
            0,
            total_bytes,
            0,
        )?;

        self.execute_items(&job.id, queued_items, total_bytes).await
    }

    /// Downloads specific selected Drive files into a local directory.
    pub async fn download_selected_files(
        &self,
        remote_files: &[DriveFile],
        local_dest_dir: &Path,
    ) -> Result<JobSummary> {
        if !self.is_master_connected() {
            bail!("Cannot start download while disconnected. Enable the Connect switch first.");
        }
        fs::create_dir_all(local_dest_dir)?;

        let job = self.store.create_job(
            TransferMode::DownloadFiles,
            local_dest_dir,
            "selected",
            "Selected Files",
        )?;
        self.logger.info(
            "Download",
            format!(
                "Downloading {} selected file(s) -> {}",
                remote_files.len(),
                local_dest_dir.display()
            ),
        );

        let mut queued_items = Vec::new();
        let mut total_bytes = 0u64;

        for rf in remote_files {
            if rf.is_folder() || rf.is_google_workspace_doc() {
                continue;
            }
            let size = rf.size.unwrap_or(0);
            total_bytes += size;
            let item = TransferItemRecord {
                id: Uuid::new_v4().to_string(),
                job_id: job.id.clone(),
                direction: TransferDirection::Download,
                local_path: local_dest_dir.join(&rf.name),
                remote_id: Some(rf.id.clone()),
                remote_parent_id: rf.parents.first().cloned(),
                relative_path: rf.name.clone(),
                file_size: size,
                local_md5: None,
                remote_md5: rf.md5_checksum.clone(),
                bytes_transferred: 0,
                resumable_uri: None,
                status: ItemStatus::Pending,
                error_message: None,
                attempts: 0,
                updated_at: Utc::now().to_rfc3339(),
            };
            self.store.insert_item(&item)?;
            queued_items.push(item);
        }

        self.store.update_job_totals(
            &job.id,
            "running",
            queued_items.len() as u64,
            0,
            total_bytes,
            0,
        )?;

        self.execute_items(&job.id, queued_items, total_bytes).await
    }

    /// Downloads a mixed selection of Drive files AND/OR multiple Drive folders (recursively with
    /// all subfolders) into `local_dest_dir`.
    pub async fn download_selected_items(
        &self,
        remote_items: &[DriveFile],
        local_dest_dir: &Path,
    ) -> Result<JobSummary> {
        if !self.is_master_connected() {
            bail!("Cannot start download while disconnected. Enable the Connect switch first.");
        }
        fs::create_dir_all(local_dest_dir)?;

        let mut agg = JobSummary {
            job_id: "selected-items".to_string(),
            completed: 0,
            skipped: 0,
            failed: 0,
            paused: 0,
        };

        let mut files = Vec::new();
        let mut folders = Vec::new();
        for item in remote_items {
            if item.is_folder() {
                folders.push(item.clone());
            } else if !item.is_google_workspace_doc() {
                files.push(item.clone());
            }
        }

        if !files.is_empty() {
            let sum = self.download_selected_files(&files, local_dest_dir).await?;
            agg.job_id = sum.job_id;
            agg.completed += sum.completed;
            agg.skipped += sum.skipped;
            agg.failed += sum.failed;
            agg.paused += sum.paused;
        }

        for folder in folders {
            if self.should_halt() {
                break;
            }
            let folder_dest = local_dest_dir.join(&folder.name);
            let sum = self
                .download_folder_recursive(&folder.id, &folder.name, &folder_dest)
                .await?;
            agg.job_id = sum.job_id;
            agg.completed += sum.completed;
            agg.skipped += sum.skipped;
            agg.failed += sum.failed;
            agg.paused += sum.paused;
        }

        Ok(agg)
    }

    /// Synchronizes a local folder and a remote Drive folder recursively according to `mode`
    /// (`SyncOneWayUp`, `SyncOneWayDown`, or `SyncBidirectional`).
    pub async fn sync_folders(
        &self,
        local_dir: &Path,
        remote_folder_id: &str,
        remote_folder_name: &str,
        mode: TransferMode,
    ) -> Result<JobSummary> {
        self.sync_folders_filtered(local_dir, remote_folder_id, remote_folder_name, mode, None)
            .await
    }

    /// Synchronizes a local folder and a remote Drive folder recursively, optionally ignoring
    /// files older than `date_filter.cutoff_utc`.
    pub async fn sync_folders_filtered(
        &self,
        local_dir: &Path,
        remote_folder_id: &str,
        remote_folder_name: &str,
        mode: TransferMode,
        date_filter: Option<&DateFilter>,
    ) -> Result<JobSummary> {
        if !self.is_master_connected() {
            bail!("Cannot run sync while disconnected. Enable the Connect switch first.");
        }
        fs::create_dir_all(local_dir)?;

        match mode {
            TransferMode::SyncOneWayUp | TransferMode::UploadFolder => {
                // Upload missing or MD5-changed files recursively directly into remote_folder_id
                let job = self.store.create_job(
                    mode,
                    local_dir,
                    remote_folder_id,
                    remote_folder_name,
                )?;
                let mut dir_id_map: HashMap<PathBuf, String> = HashMap::new();
                dir_id_map.insert(local_dir.to_path_buf(), remote_folder_id.to_string());
                let mut items = Vec::new();
                let mut total_bytes = 0u64;
                let mut filtered_out = 0u64;

                for entry in WalkDir::new(local_dir).into_iter().filter_map(|e| e.ok()) {
                    let path = entry.path();
                    if path == local_dir {
                        continue;
                    }
                    let rel = path.strip_prefix(local_dir).unwrap_or(path);
                    let rel_str = rel.to_string_lossy().to_string();
                    if rel_str.ends_with(crate::integrity::PART_EXTENSION) {
                        continue;
                    }
                    if entry.file_type().is_dir() {
                        let parent_local = path.parent().unwrap_or(local_dir);
                        let parent_remote = dir_id_map
                            .get(parent_local)
                            .cloned()
                            .unwrap_or_else(|| remote_folder_id.to_string());
                        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("folder");
                        let sub = self.ensure_remote_folder(&parent_remote, name).await?;
                        dir_id_map.insert(path.to_path_buf(), sub.id);
                    } else if entry.file_type().is_file() {
                        if let Some(df) = date_filter {
                            if !df.includes_local_file(path) {
                                filtered_out += 1;
                                self.logger.transfer(
                                    "Filter",
                                    format!(
                                        "IGNORED '{}' — older than cutoff {}",
                                        rel_str,
                                        df.cutoff_utc.format("%Y-%m-%d")
                                    ),
                                );
                                continue;
                            }
                        }
                        let parent_local = path.parent().unwrap_or(local_dir);
                        let parent_remote = dir_id_map
                            .get(parent_local)
                            .cloned()
                            .unwrap_or_else(|| remote_folder_id.to_string());
                        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        total_bytes += size;
                        let item = TransferItemRecord {
                            id: Uuid::new_v4().to_string(),
                            job_id: job.id.clone(),
                            direction: TransferDirection::Upload,
                            local_path: path.to_path_buf(),
                            remote_id: None,
                            remote_parent_id: Some(parent_remote),
                            relative_path: rel_str,
                            file_size: size,
                            local_md5: None,
                            remote_md5: None,
                            bytes_transferred: 0,
                            resumable_uri: None,
                            status: ItemStatus::Pending,
                            error_message: None,
                            attempts: 0,
                            updated_at: Utc::now().to_rfc3339(),
                        };
                        self.store.insert_item(&item)?;
                        items.push(item);
                    }
                }
                self.store.update_job_totals(
                    &job.id,
                    "running",
                    items.len() as u64,
                    0,
                    total_bytes,
                    0,
                )?;
                let mut sum = self.execute_items(&job.id, items, total_bytes).await?;
                sum.skipped += filtered_out;
                Ok(sum)
            }
            TransferMode::SyncOneWayDown | TransferMode::DownloadFolder => {
                self.download_folder_recursive(remote_folder_id, remote_folder_name, local_dir)
                    .await
            }
            TransferMode::SyncBidirectional => {
                self.sync_bidirectional(local_dir, remote_folder_id, remote_folder_name, date_filter)
                    .await
            }
            _ => bail!("Unsupported sync mode: {:?}", mode),
        }
    }

    async fn sync_bidirectional(
        &self,
        local_dir: &Path,
        remote_folder_id: &str,
        remote_folder_name: &str,
        date_filter: Option<&DateFilter>,
    ) -> Result<JobSummary> {
        let job = self.store.create_job(
            TransferMode::SyncBidirectional,
            local_dir,
            remote_folder_id,
            remote_folder_name,
        )?;
        self.logger.info(
            "Sync",
            format!(
                "Starting bidirectional sync: {} <-> Drive '{}' ({}){}",
                local_dir.display(),
                remote_folder_name,
                remote_folder_id,
                date_filter
                    .map(|df| format!(" [ignoring files before {}]", df.cutoff_utc.format("%Y-%m-%d")))
                    .unwrap_or_default()
            ),
        );

        let policy = self.settings.lock().unwrap().conflict_policy;

        // 1. Index remote tree: relative_path -> (DriveFile, parent_folder_id)
        let mut remote_files: HashMap<String, (DriveFile, String)> = HashMap::new();
        let mut remote_folders: HashMap<String, String> = HashMap::new();
        remote_folders.insert(String::new(), remote_folder_id.to_string());

        let mut stack: Vec<(String, String)> = vec![(remote_folder_id.to_string(), String::new())];
        while let Some((fid, prefix)) = stack.pop() {
            let children = self.backend.list_children(&fid).await?;
            for child in children {
                if child.trashed {
                    continue;
                }
                let rel = if prefix.is_empty() {
                    child.name.clone()
                } else {
                    format!("{prefix}/{}", child.name)
                };
                if child.is_folder() {
                    remote_folders.insert(rel.clone(), child.id.clone());
                    stack.push((child.id, rel));
                } else if !child.is_google_workspace_doc() {
                    if let Some(df) = date_filter {
                        if !df.includes_remote_time(child.modified_time) {
                            continue;
                        }
                    }
                    remote_files.insert(rel, (child, fid.clone()));
                }
            }
        }

        // 2. Index local tree
        let mut local_files: HashMap<String, PathBuf> = HashMap::new();
        let mut filtered_out = 0u64;
        for entry in WalkDir::new(local_dir).into_iter().filter_map(|e| e.ok()) {
            let path = entry.path();
            if path == local_dir {
                continue;
            }
            let rel = path.strip_prefix(local_dir).unwrap_or(path);
            let rel_str = rel.to_string_lossy().to_string();
            if rel_str.ends_with(crate::integrity::PART_EXTENSION) {
                continue;
            }
            if entry.file_type().is_file() {
                if let Some(df) = date_filter {
                    if !df.includes_local_file(path) {
                        filtered_out += 1;
                        self.logger.transfer(
                            "Filter",
                            format!(
                                "IGNORED '{}' — older than cutoff {}",
                                rel_str,
                                df.cutoff_utc.format("%Y-%m-%d")
                            ),
                        );
                        continue;
                    }
                }
                local_files.insert(rel_str, path.to_path_buf());
            }
        }
        let _ = filtered_out;

        let mut queued = Vec::new();
        let mut total_bytes = 0u64;

        // 3. Reconcile files present locally
        for (rel, lpath) in &local_files {
            let fp = compute_file_fingerprint(lpath)?;
            if let Some((rfile, rparent)) = remote_files.get(rel) {
                // Both exist — check integrity match first
                let same_size = rfile.size == Some(fp.size);
                let same_md5 = rfile
                    .md5_checksum
                    .as_deref()
                    .map(|m| m.eq_ignore_ascii_case(&fp.md5_hex))
                    .unwrap_or(false);
                if same_size && same_md5 {
                    continue; // Already identical!
                }

                // Differing content — resolve using ConflictPolicy
                let local_mtime: DateTime<Utc> = fs::metadata(lpath)?
                    .modified()
                    .map(DateTime::<Utc>::from)
                    .unwrap_or_else(|_| Utc::now());
                let remote_mtime = rfile.modified_time.unwrap_or_else(Utc::now);

                match policy {
                    ConflictPolicy::KeepBoth => {
                        // Download remote as conflict copy, and upload local
                        let copy_dest = conflict_copy_path(lpath);
                        let rsize = rfile.size.unwrap_or(0);
                        total_bytes += rsize + fp.size;
                        let dl = TransferItemRecord {
                            id: Uuid::new_v4().to_string(),
                            job_id: job.id.clone(),
                            direction: TransferDirection::Download,
                            local_path: copy_dest,
                            remote_id: Some(rfile.id.clone()),
                            remote_parent_id: Some(rparent.clone()),
                            relative_path: format!("{rel} (conflict copy)"),
                            file_size: rsize,
                            local_md5: None,
                            remote_md5: rfile.md5_checksum.clone(),
                            bytes_transferred: 0,
                            resumable_uri: None,
                            status: ItemStatus::Pending,
                            error_message: None,
                            attempts: 0,
                            updated_at: Utc::now().to_rfc3339(),
                        };
                        self.store.insert_item(&dl)?;
                        queued.push(dl);

                        let ul = TransferItemRecord {
                            id: Uuid::new_v4().to_string(),
                            job_id: job.id.clone(),
                            direction: TransferDirection::Upload,
                            local_path: lpath.clone(),
                            remote_id: Some(rfile.id.clone()),
                            remote_parent_id: Some(rparent.clone()),
                            relative_path: rel.clone(),
                            file_size: fp.size,
                            local_md5: Some(fp.md5_hex),
                            remote_md5: rfile.md5_checksum.clone(),
                            bytes_transferred: 0,
                            resumable_uri: None,
                            status: ItemStatus::Pending,
                            error_message: None,
                            attempts: 0,
                            updated_at: Utc::now().to_rfc3339(),
                        };
                        self.store.insert_item(&ul)?;
                        queued.push(ul);
                    }
                    ConflictPolicy::OverwriteIfHashDiffers | ConflictPolicy::KeepNewest => {
                        if local_mtime >= remote_mtime {
                            total_bytes += fp.size;
                            let ul = TransferItemRecord {
                                id: Uuid::new_v4().to_string(),
                                job_id: job.id.clone(),
                                direction: TransferDirection::Upload,
                                local_path: lpath.clone(),
                                remote_id: Some(rfile.id.clone()),
                                remote_parent_id: Some(rparent.clone()),
                                relative_path: rel.clone(),
                                file_size: fp.size,
                                local_md5: Some(fp.md5_hex),
                                remote_md5: rfile.md5_checksum.clone(),
                                bytes_transferred: 0,
                                resumable_uri: None,
                                status: ItemStatus::Pending,
                                error_message: None,
                                attempts: 0,
                                updated_at: Utc::now().to_rfc3339(),
                            };
                            self.store.insert_item(&ul)?;
                            queued.push(ul);
                        } else {
                            let rsize = rfile.size.unwrap_or(0);
                            total_bytes += rsize;
                            let dl = TransferItemRecord {
                                id: Uuid::new_v4().to_string(),
                                job_id: job.id.clone(),
                                direction: TransferDirection::Download,
                                local_path: lpath.clone(),
                                remote_id: Some(rfile.id.clone()),
                                remote_parent_id: Some(rparent.clone()),
                                relative_path: rel.clone(),
                                file_size: rsize,
                                local_md5: Some(fp.md5_hex),
                                remote_md5: rfile.md5_checksum.clone(),
                                bytes_transferred: 0,
                                resumable_uri: None,
                                status: ItemStatus::Pending,
                                error_message: None,
                                attempts: 0,
                                updated_at: Utc::now().to_rfc3339(),
                            };
                            self.store.insert_item(&dl)?;
                            queued.push(dl);
                        }
                    }
                }
            } else {
                // Only local -> ensure parent folder path exists on Drive, then upload
                let parent_rel = Path::new(rel)
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let parent_remote_id = self
                    .ensure_remote_path(remote_folder_id, &parent_rel, &mut remote_folders)
                    .await?;
                total_bytes += fp.size;
                let ul = TransferItemRecord {
                    id: Uuid::new_v4().to_string(),
                    job_id: job.id.clone(),
                    direction: TransferDirection::Upload,
                    local_path: lpath.clone(),
                    remote_id: None,
                    remote_parent_id: Some(parent_remote_id),
                    relative_path: rel.clone(),
                    file_size: fp.size,
                    local_md5: Some(fp.md5_hex),
                    remote_md5: None,
                    bytes_transferred: 0,
                    resumable_uri: None,
                    status: ItemStatus::Pending,
                    error_message: None,
                    attempts: 0,
                    updated_at: Utc::now().to_rfc3339(),
                };
                self.store.insert_item(&ul)?;
                queued.push(ul);
            }
        }

        // 4. Reconcile files only on remote -> download
        for (rel, (rfile, rparent)) in &remote_files {
            if !local_files.contains_key(rel) {
                let dest = local_dir.join(rel);
                if let Some(p) = dest.parent() {
                    fs::create_dir_all(p)?;
                }
                let rsize = rfile.size.unwrap_or(0);
                total_bytes += rsize;
                let dl = TransferItemRecord {
                    id: Uuid::new_v4().to_string(),
                    job_id: job.id.clone(),
                    direction: TransferDirection::Download,
                    local_path: dest,
                    remote_id: Some(rfile.id.clone()),
                    remote_parent_id: Some(rparent.clone()),
                    relative_path: rel.clone(),
                    file_size: rsize,
                    local_md5: None,
                    remote_md5: rfile.md5_checksum.clone(),
                    bytes_transferred: 0,
                    resumable_uri: None,
                    status: ItemStatus::Pending,
                    error_message: None,
                    attempts: 0,
                    updated_at: Utc::now().to_rfc3339(),
                };
                self.store.insert_item(&dl)?;
                queued.push(dl);
            }
        }

        self.store.update_job_totals(
            &job.id,
            "running",
            queued.len() as u64,
            0,
            total_bytes,
            0,
        )?;

        self.execute_items(&job.id, queued, total_bytes).await
    }

    /// Resumes any previously paused, interrupted, or failed items persisted in SQLite,
    /// running integrity checks before continuing each file.
    pub async fn resume_pending_items(&self) -> Result<JobSummary> {
        if !self.is_master_connected() {
            bail!("Cannot resume while disconnected. Enable the Connect switch first.");
        }
        self.set_paused(false);
        let items = self.store.list_resumable_items()?;
        if items.is_empty() {
            self.logger.info("Engine", "No paused or failed items to resume.");
            return Ok(JobSummary {
                job_id: "resume".to_string(),
                completed: 0,
                skipped: 0,
                failed: 0,
                paused: 0,
            });
        }

        let job_id = items[0].job_id.clone();
        let total_bytes: u64 = items.iter().map(|i| i.file_size).sum();
        self.logger.info(
            "Engine",
            format!(
                "Resuming {} interrupted/paused item(s) with integrity verification...",
                items.len()
            ),
        );
        self.execute_items(&job_id, items, total_bytes).await
    }

    async fn execute_items(
        &self,
        job_id: &str,
        items: Vec<TransferItemRecord>,
        total_bytes: u64,
    ) -> Result<JobSummary> {
        let total_files = items.len() as u64;
        let start_time = Instant::now();
        let mut completed = 0u64;
        let mut skipped = 0u64;
        let mut failed = 0u64;
        let mut paused_count = 0u64;
        let mut cumulative_bytes = 0u64;

        self.update_progress(|p| {
            p.active_job_id = Some(job_id.to_string());
            p.total_files = total_files;
            p.completed_files = 0;
            p.skipped_files = 0;
            p.failed_files = 0;
            p.total_bytes = total_bytes;
            p.transferred_bytes = 0;
            p.is_running = true;
            p.status_message = format!("Transferring 0/{total_files} files...");
        });

        for mut item in items {
            if self.should_halt() {
                let _ = self.store.update_item_progress(
                    &item.id,
                    ItemStatus::Paused,
                    item.bytes_transferred,
                    item.resumable_uri.as_deref(),
                    item.remote_id.as_deref(),
                    None,
                    item.attempts,
                );
                paused_count += 1;
                continue;
            }

            let base_bytes = cumulative_bytes;
            let outcome = match item.direction {
                TransferDirection::Upload => {
                    self.transfer_single_upload(&mut item, base_bytes, total_bytes, start_time)
                        .await
                }
                TransferDirection::Download => {
                    self.transfer_single_download(&mut item, base_bytes, total_bytes, start_time)
                        .await
                }
            };

            match outcome {
                Ok(ItemStatus::Completed) => {
                    completed += 1;
                    cumulative_bytes += item.file_size;
                }
                Ok(ItemStatus::Skipped) => {
                    skipped += 1;
                    cumulative_bytes += item.file_size;
                }
                Ok(ItemStatus::Paused) => {
                    paused_count += 1;
                }
                Ok(_) => {
                    failed += 1;
                }
                Err(e) => {
                    failed += 1;
                    self.logger.error(
                        "Transfer",
                        format!("Failed '{}' permanently after retries: {e}", item.relative_path),
                    );
                    let _ = self.store.update_item_progress(
                        &item.id,
                        ItemStatus::Failed,
                        item.bytes_transferred,
                        item.resumable_uri.as_deref(),
                        item.remote_id.as_deref(),
                        Some(&e.to_string()),
                        item.attempts,
                    );
                }
            }

            self.update_progress(|p| {
                p.completed_files = completed;
                p.skipped_files = skipped;
                p.failed_files = failed;
                p.transferred_bytes = cumulative_bytes;
                p.status_message = format!(
                    "Processed {}/{total_files} (done: {completed}, skipped: {skipped}, failed: {failed})",
                    completed + skipped + failed
                );
            });
        }

        let final_status = if paused_count > 0 {
            "paused"
        } else if failed > 0 {
            "completed_with_errors"
        } else {
            "completed"
        };

        let _ = self.store.update_job_totals(
            job_id,
            final_status,
            total_files,
            completed + skipped,
            total_bytes,
            cumulative_bytes,
        );

        self.update_progress(|p| {
            p.is_running = false;
            p.active_file = None;
            p.speed_bytes_per_sec = 0.0;
            p.eta_seconds = None;
            p.status_message = if paused_count > 0 {
                format!("Paused ({paused_count} remaining — ready to resume with integrity check)")
            } else if failed > 0 {
                format!("Finished with {failed} error(s) — {completed} transferred, {skipped} skipped")
            } else {
                format!("Completed — {completed} transferred, {skipped} already up-to-date")
            };
        });

        self.logger.info(
            "Job",
            format!(
                "Job {job_id} finished: status={final_status}, completed={completed}, skipped={skipped}, failed={failed}, paused={paused_count}"
            ),
        );

        Ok(JobSummary {
            job_id: job_id.to_string(),
            completed,
            skipped,
            failed,
            paused: paused_count,
        })
    }

    /// Failsafe resumable upload with pre-check, chunk resume on disconnect,
    /// post-upload MD5 verification, and automatic deletion/re-upload of corrupted remote files.
    async fn transfer_single_upload(
        &self,
        item: &mut TransferItemRecord,
        base_bytes: u64,
        total_job_bytes: u64,
        job_start: Instant,
    ) -> Result<ItemStatus> {
        let settings = self.settings.lock().unwrap().clone();
        let fp = compute_file_fingerprint(&item.local_path)?;
        item.file_size = fp.size;
        item.local_md5 = Some(fp.md5_hex.clone());

        let parent_id = item
            .remote_parent_id
            .clone()
            .ok_or_else(|| anyhow!("Missing remote_parent_id for upload item"))?;
        let file_name = item
            .local_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();

        self.update_progress(|p| {
            p.active_file = Some(item.relative_path.clone());
            p.active_direction = Some(TransferDirection::Upload);
        });

        // Pre-flight check: if remote file already exists with exact same size & MD5, skip!
        if let Some(existing) = self.backend.find_child_by_name(&parent_id, &file_name).await? {
            if !existing.is_folder() {
                let same_size = existing.size == Some(fp.size);
                let same_md5 = existing
                    .md5_checksum
                    .as_deref()
                    .map(|m| m.eq_ignore_ascii_case(&fp.md5_hex))
                    .unwrap_or(false);
                if same_size && same_md5 {
                    self.logger.transfer(
                        "Upload",
                        format!(
                            "SKIP '{}' — remote file already identical (size={} B, MD5={})",
                            item.relative_path, fp.size, fp.md5_hex
                        ),
                    );
                    self.store.update_item_progress(
                        &item.id,
                        ItemStatus::Skipped,
                        fp.size,
                        None,
                        Some(&existing.id),
                        None,
                        item.attempts,
                    )?;
                    return Ok(ItemStatus::Skipped);
                } else {
                    // Existing remote file has different size or hash -> overwrite it
                    item.remote_id = Some(existing.id);
                    self.logger.transfer(
                        "Upload",
                        format!(
                            "Remote '{}' differs (size/MD5 mismatch) — will re-upload and overwrite",
                            item.relative_path
                        ),
                    );
                }
            }
        }

        let mime_type = mime_guess::from_path(&item.local_path)
            .first_or_octet_stream()
            .to_string();

        let mut last_error: Option<anyhow::Error> = None;

        for attempt in 1..=settings.max_retries {
            item.attempts = attempt;
            if self.should_halt() {
                self.store.update_item_progress(
                    &item.id,
                    ItemStatus::Paused,
                    item.bytes_transferred,
                    item.resumable_uri.as_deref(),
                    item.remote_id.as_deref(),
                    None,
                    item.attempts,
                )?;
                return Ok(ItemStatus::Paused);
            }

            let step_result = self
                .attempt_resumable_upload(
                    item,
                    &parent_id,
                    &file_name,
                    &mime_type,
                    &fp.md5_hex,
                    settings.chunk_size_bytes,
                    base_bytes,
                    total_job_bytes,
                    job_start,
                )
                .await;

            match step_result {
                Ok(ItemStatus::Completed) => return Ok(ItemStatus::Completed),
                Ok(ItemStatus::Paused) => return Ok(ItemStatus::Paused),
                Ok(other) => return Ok(other),
                Err(e) => {
                    self.logger.warn(
                        "Upload",
                        format!(
                            "Attempt {attempt}/{} failed for '{}': {e}",
                            settings.max_retries, item.relative_path
                        ),
                    );
                    last_error = Some(e);
                    if attempt < settings.max_retries {
                        let delay_ms = settings.retry_base_delay_ms * (1u64 << (attempt - 1).min(4));
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow!("Upload failed after max retries")))
    }

    #[allow(clippy::too_many_arguments)]
    async fn attempt_resumable_upload(
        &self,
        item: &mut TransferItemRecord,
        parent_id: &str,
        file_name: &str,
        mime_type: &str,
        expected_md5: &str,
        chunk_size: usize,
        base_bytes: u64,
        total_job_bytes: u64,
        job_start: Instant,
    ) -> Result<ItemStatus> {
        let total_size = item.file_size;

        // 1. Determine resumable URI and starting offset
        let mut offset: u64 = 0;
        let mut completed_file: Option<DriveFile> = None;

        if let Some(ref uri) = item.resumable_uri.clone() {
            match self.backend.query_upload_status(uri, total_size).await? {
                crate::drive::UploadSessionStatus::Active { next_offset } => {
                    offset = next_offset;
                    self.logger.transfer(
                        "Upload",
                        format!(
                            "Resuming '{}' from byte {offset}/{total_size}",
                            item.relative_path
                        ),
                    );
                }
                crate::drive::UploadSessionStatus::Completed(file) => {
                    completed_file = Some(file);
                }
                crate::drive::UploadSessionStatus::Expired => {
                    self.logger.warn(
                        "Upload",
                        format!(
                            "Resumable session expired for '{}'; starting fresh session",
                            item.relative_path
                        ),
                    );
                    item.resumable_uri = None;
                }
            }
        }

        if completed_file.is_none() && item.resumable_uri.is_none() {
            let uri = self
                .backend
                .initiate_resumable_upload(
                    parent_id,
                    file_name,
                    item.remote_id.as_deref(),
                    total_size,
                    mime_type,
                )
                .await?;
            item.resumable_uri = Some(uri);
            offset = 0;
            self.store.update_item_progress(
                &item.id,
                ItemStatus::Transferring,
                0,
                item.resumable_uri.as_deref(),
                item.remote_id.as_deref(),
                None,
                item.attempts,
            )?;
        }

        // 2. Upload file chunks
        if completed_file.is_none() {
            let uri = item.resumable_uri.clone().unwrap();
            let mut file = fs::File::open(&item.local_path)?;
            file.seek(SeekFrom::Start(offset))?;

            if total_size == 0 {
                // Empty file: send single 0-byte finalization request
                match self
                    .backend
                    .upload_chunk(&uri, 0, 0, Bytes::new())
                    .await?
                {
                    crate::drive::UploadChunkOutcome::Completed(f) => completed_file = Some(f),
                    crate::drive::UploadChunkOutcome::Continue { .. } => {
                        bail!("Server did not finalize 0-byte upload");
                    }
                }
            } else {
                let mut buf = vec![0u8; chunk_size];
                while offset < total_size {
                    if self.should_halt() {
                        item.bytes_transferred = offset;
                        self.store.update_item_progress(
                            &item.id,
                            ItemStatus::Paused,
                            offset,
                            Some(&uri),
                            item.remote_id.as_deref(),
                            None,
                            item.attempts,
                        )?;
                        return Ok(ItemStatus::Paused);
                    }

                    let remaining = (total_size - offset) as usize;
                    let to_read = remaining.min(chunk_size);
                    file.read_exact(&mut buf[..to_read])?;
                    let chunk = Bytes::copy_from_slice(&buf[..to_read]);

                    match self
                        .backend
                        .upload_chunk(&uri, offset, total_size, chunk)
                        .await?
                    {
                        crate::drive::UploadChunkOutcome::Continue { next_offset } => {
                            offset = next_offset;
                            item.bytes_transferred = offset;
                            self.store.update_item_progress(
                                &item.id,
                                ItemStatus::Transferring,
                                offset,
                                Some(&uri),
                                item.remote_id.as_deref(),
                                None,
                                item.attempts,
                            )?;
                            self.emit_live_speed(base_bytes + offset, total_job_bytes, job_start);
                        }
                        crate::drive::UploadChunkOutcome::Completed(f) => {
                            offset = total_size;
                            item.bytes_transferred = total_size;
                            completed_file = Some(f);
                            self.emit_live_speed(base_bytes + offset, total_job_bytes, job_start);
                            break;
                        }
                    }
                }
            }
        }

        // 3. Post-upload integrity verification (size + MD5)
        let uploaded = completed_file
            .ok_or_else(|| anyhow!("Upload loop exited without Drive file confirmation"))?;

        self.store.update_item_progress(
            &item.id,
            ItemStatus::Verifying,
            total_size,
            None,
            Some(&uploaded.id),
            None,
            item.attempts,
        )?;

        let size_ok = uploaded.size.map(|s| s == total_size).unwrap_or(true);
        let md5_ok = uploaded
            .md5_checksum
            .as_deref()
            .map(|m| m.eq_ignore_ascii_case(expected_md5))
            .unwrap_or(true);

        if !size_ok || !md5_ok {
            self.logger.error(
                "Integrity",
                format!(
                    "CORRUPT UPLOAD detected for '{}': expected size={total_size} MD5={expected_md5}, got size={:?} MD5={:?}. Deleting broken remote file {} and retrying!",
                    item.relative_path, uploaded.size, uploaded.md5_checksum, uploaded.id
                ),
            );
            self.store.update_item_progress(
                &item.id,
                ItemStatus::CleaningUp,
                0,
                None,
                Some(&uploaded.id),
                Some("Post-upload MD5/size mismatch; cleaning up broken remote file"),
                item.attempts,
            )?;

            // Delete the broken remote file so no corrupted data remains on Drive
            let _ = self.backend.delete_file(&uploaded.id).await;
            item.resumable_uri = None;
            item.remote_id = None;
            item.bytes_transferred = 0;
            bail!("Post-upload integrity check failed (broken remote file deleted)");
        }

        item.resumable_uri = None;
        item.remote_id = Some(uploaded.id.clone());
        item.bytes_transferred = total_size;
        self.store.update_item_progress(
            &item.id,
            ItemStatus::Completed,
            total_size,
            None,
            Some(&uploaded.id),
            None,
            item.attempts,
        )?;
        self.logger.transfer(
            "Upload",
            format!(
                "DONE '{}' ({total_size} B, MD5 verified: {expected_md5})",
                item.relative_path
            ),
        );

        Ok(ItemStatus::Completed)
    }

    /// Failsafe resumable download using `.mintdrive.part` temp files, HTTP Range resume,
    /// MD5 + size verification, broken `.part` cleanup, and atomic rename on success.
    async fn transfer_single_download(
        &self,
        item: &mut TransferItemRecord,
        base_bytes: u64,
        total_job_bytes: u64,
        job_start: Instant,
    ) -> Result<ItemStatus> {
        let settings = self.settings.lock().unwrap().clone();
        let remote_id = item
            .remote_id
            .clone()
            .ok_or_else(|| anyhow!("Missing remote_id for download item"))?;

        self.update_progress(|p| {
            p.active_file = Some(item.relative_path.clone());
            p.active_direction = Some(TransferDirection::Download);
        });

        // Pre-flight check: if final local file already exists & matches size + MD5, skip!
        if let IntegrityStatus::VerifiedMatch = verify_local_file(
            &item.local_path,
            Some(item.file_size),
            item.remote_md5.as_deref(),
        )? {
            self.logger.transfer(
                "Download",
                format!(
                    "SKIP '{}' — local file already verified (size={} B, MD5={:?})",
                    item.relative_path, item.file_size, item.remote_md5
                ),
            );
            let _ = cleanup_part_file(&part_file_path(&item.local_path));
            self.store.update_item_progress(
                &item.id,
                ItemStatus::Skipped,
                item.file_size,
                None,
                Some(&remote_id),
                None,
                item.attempts,
            )?;
            return Ok(ItemStatus::Skipped);
        }

        let part_path = part_file_path(&item.local_path);
        if let Some(parent) = item.local_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut last_error: Option<anyhow::Error> = None;

        for attempt in 1..=settings.max_retries {
            item.attempts = attempt;
            if self.should_halt() {
                self.store.update_item_progress(
                    &item.id,
                    ItemStatus::Paused,
                    item.bytes_transferred,
                    None,
                    Some(&remote_id),
                    None,
                    item.attempts,
                )?;
                return Ok(ItemStatus::Paused);
            }

            let step_result = self
                .attempt_resumable_download(
                    item,
                    &remote_id,
                    &part_path,
                    settings.chunk_size_bytes,
                    base_bytes,
                    total_job_bytes,
                    job_start,
                )
                .await;

            match step_result {
                Ok(ItemStatus::Completed) => return Ok(ItemStatus::Completed),
                Ok(ItemStatus::Paused) => return Ok(ItemStatus::Paused),
                Ok(other) => return Ok(other),
                Err(e) => {
                    self.logger.warn(
                        "Download",
                        format!(
                            "Attempt {attempt}/{} failed for '{}': {e}",
                            settings.max_retries, item.relative_path
                        ),
                    );
                    last_error = Some(e);
                    if attempt < settings.max_retries {
                        let delay_ms = settings.retry_base_delay_ms * (1u64 << (attempt - 1).min(4));
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow!("Download failed after max retries")))
    }

    #[allow(clippy::too_many_arguments)]
    async fn attempt_resumable_download(
        &self,
        item: &mut TransferItemRecord,
        remote_id: &str,
        part_path: &Path,
        chunk_size: usize,
        base_bytes: u64,
        total_job_bytes: u64,
        job_start: Instant,
    ) -> Result<ItemStatus> {
        let total_size = item.file_size;

        // Inspect existing .part file to decide whether to resume or clean up
        let mut offset: u64 = if part_path.exists() {
            let len = fs::metadata(part_path)?.len();
            if len > total_size {
                self.logger.warn(
                    "Integrity",
                    format!(
                        "Oversized/broken .part file for '{}' ({len} > {total_size} B) — deleting and restarting",
                        item.relative_path
                    ),
                );
                cleanup_part_file(part_path)?;
                0
            } else {
                if len > 0 && len < total_size {
                    self.logger.transfer(
                        "Download",
                        format!(
                            "Resuming '{}' from byte {len}/{total_size}",
                            item.relative_path
                        ),
                    );
                }
                len
            }
        } else {
            0
        };

        if total_size == 0 {
            // Create empty .part file
            fs::File::create(part_path)?;
        } else if offset < total_size {
            let mut part_file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(part_path)
                .with_context(|| format!("Failed to open part file {}", part_path.display()))?;

            while offset < total_size {
                if self.should_halt() {
                    part_file.flush()?;
                    item.bytes_transferred = offset;
                    self.store.update_item_progress(
                        &item.id,
                        ItemStatus::Paused,
                        offset,
                        None,
                        Some(remote_id),
                        None,
                        item.attempts,
                    )?;
                    return Ok(ItemStatus::Paused);
                }

                let end_inclusive = (offset + chunk_size as u64 - 1).min(total_size - 1);
                let chunk = self
                    .backend
                    .download_chunk(remote_id, offset, end_inclusive)
                    .await?;
                if chunk.is_empty() {
                    bail!("Received empty chunk while downloading '{}'", item.relative_path);
                }

                part_file.write_all(&chunk)?;
                part_file.flush()?;
                offset += chunk.len() as u64;
                item.bytes_transferred = offset;

                self.store.update_item_progress(
                    &item.id,
                    ItemStatus::Transferring,
                    offset,
                    None,
                    Some(remote_id),
                    None,
                    item.attempts,
                )?;
                self.emit_live_speed(base_bytes + offset, total_job_bytes, job_start);
            }
        }

        // Post-download integrity verification & atomic rename
        self.store.update_item_progress(
            &item.id,
            ItemStatus::Verifying,
            total_size,
            None,
            Some(remote_id),
            None,
            item.attempts,
        )?;

        match verify_and_finalize_download(
            part_path,
            &item.local_path,
            Some(total_size),
            item.remote_md5.as_deref(),
        )? {
            IntegrityStatus::VerifiedMatch => {
                self.store.update_item_progress(
                    &item.id,
                    ItemStatus::Completed,
                    total_size,
                    None,
                    Some(remote_id),
                    None,
                    item.attempts,
                )?;
                self.logger.transfer(
                    "Download",
                    format!(
                        "DONE '{}' ({total_size} B, MD5 verified & atomically finalized)",
                        item.relative_path
                    ),
                );
                Ok(ItemStatus::Completed)
            }
            mismatch => {
                self.logger.error(
                    "Integrity",
                    format!(
                        "CORRUPT DOWNLOAD for '{}': {:?}. Deleted broken .part file and will re-download cleanly!",
                        item.relative_path, mismatch
                    ),
                );
                item.bytes_transferred = 0;
                self.store.update_item_progress(
                    &item.id,
                    ItemStatus::CleaningUp,
                    0,
                    None,
                    Some(remote_id),
                    Some(&format!("Integrity mismatch: {:?}", mismatch)),
                    item.attempts,
                )?;
                bail!("Download integrity verification failed ({:?})", mismatch);
            }
        }
    }

    async fn ensure_remote_folder(&self, parent_id: &str, name: &str) -> Result<DriveFile> {
        if let Some(existing) = self.backend.find_child_by_name(parent_id, name).await? {
            if existing.is_folder() {
                return Ok(existing);
            }
        }
        self.logger.info(
            "Drive",
            format!("Creating remote subfolder '{name}' under {parent_id}"),
        );
        self.backend.create_folder(parent_id, name).await
    }

    async fn ensure_remote_path(
        &self,
        root_id: &str,
        rel_dir: &str,
        cache: &mut HashMap<String, String>,
    ) -> Result<String> {
        if rel_dir.is_empty() {
            return Ok(root_id.to_string());
        }
        if let Some(id) = cache.get(rel_dir) {
            return Ok(id.clone());
        }
        let mut current_id = root_id.to_string();
        let mut current_rel = String::new();
        for comp in Path::new(rel_dir).components() {
            let name = comp.as_os_str().to_string_lossy().to_string();
            current_rel = if current_rel.is_empty() {
                name.clone()
            } else {
                format!("{current_rel}/{name}")
            };
            if let Some(id) = cache.get(&current_rel) {
                current_id = id.clone();
            } else {
                let folder = self.ensure_remote_folder(&current_id, &name).await?;
                current_id = folder.id.clone();
                cache.insert(current_rel.clone(), current_id.clone());
            }
        }
        Ok(current_id)
    }

    fn emit_live_speed(&self, transferred_total: u64, total_job_bytes: u64, start: Instant) {
        let elapsed = start.elapsed().as_secs_f64().max(0.001);
        let speed = transferred_total as f64 / elapsed;
        let eta = if speed > 1.0 && total_job_bytes > transferred_total {
            Some(((total_job_bytes - transferred_total) as f64 / speed) as u64)
        } else {
            Some(0)
        };
        self.update_progress(|p| {
            p.transferred_bytes = transferred_total;
            p.speed_bytes_per_sec = speed;
            p.eta_seconds = eta;
        });
    }
}
