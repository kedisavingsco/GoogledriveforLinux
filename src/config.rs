use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictPolicy {
    /// Overwrite target if size or MD5 checksum differs.
    OverwriteIfHashDiffers,
    /// Keep whichever file has the newer modification timestamp.
    KeepNewest,
    /// Keep both files by renaming the incoming file with a conflict suffix.
    KeepBoth,
}

impl Default for ConflictPolicy {
    fn default() -> Self {
        Self::OverwriteIfHashDiffers
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferMode {
    /// Upload a local folder and all of its subfolders to a remote Drive folder.
    UploadFolder,
    /// Download a remote Drive folder and all of its subfolders to a local folder.
    DownloadFolder,
    /// Upload specific selected local files to a remote Drive folder.
    UploadFiles,
    /// Download specific selected remote Drive files to a local folder.
    DownloadFiles,
    /// One-way sync: Local -> Drive (recursive).
    SyncOneWayUp,
    /// One-way sync: Drive -> Local (recursive).
    SyncOneWayDown,
    /// Two-way sync: Local <-> Drive (recursive).
    SyncBidirectional,
}

impl TransferMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::UploadFolder => "Upload Folder (Recursive)",
            Self::DownloadFolder => "Download Folder (Recursive)",
            Self::UploadFiles => "Upload Selected Files",
            Self::DownloadFiles => "Download Selected Files",
            Self::SyncOneWayUp => "Sync: Local → Drive",
            Self::SyncOneWayDown => "Sync: Drive → Local",
            Self::SyncBidirectional => "Sync: Bidirectional",
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UploadFolder => "upload_folder",
            Self::DownloadFolder => "download_folder",
            Self::UploadFiles => "upload_files",
            Self::DownloadFiles => "download_files",
            Self::SyncOneWayUp => "sync_up",
            Self::SyncOneWayDown => "sync_down",
            Self::SyncBidirectional => "sync_bidirectional",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "upload_folder" => Self::UploadFolder,
            "download_folder" => Self::DownloadFolder,
            "upload_files" => Self::UploadFiles,
            "download_files" => Self::DownloadFiles,
            "sync_up" => Self::SyncOneWayUp,
            "sync_down" => Self::SyncOneWayDown,
            "sync_bidirectional" => Self::SyncBidirectional,
            _ => Self::UploadFolder,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncProfile {
    pub id: String,
    pub name: String,
    pub local_path: PathBuf,
    pub remote_folder_id: String,
    pub remote_folder_name: String,
    pub mode: TransferMode,
    pub enabled: bool,
    pub interval_secs: u64,
}

impl SyncProfile {
    pub fn new(
        name: impl Into<String>,
        local_path: PathBuf,
        remote_folder_id: impl Into<String>,
        remote_folder_name: impl Into<String>,
        mode: TransferMode,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            local_path,
            remote_folder_id: remote_folder_id.into(),
            remote_folder_name: remote_folder_name.into(),
            mode,
            enabled: true,
            interval_secs: 60,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppTheme {
    System,
    Light,
    Dark,
    PowderSparklePink,
}

impl Default for AppTheme {
    fn default() -> Self {
        Self::System
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DateFilterBasis {
    /// Compare file's last-modified timestamp (mtime).
    Modified,
    /// Compare file's creation timestamp (btime), falling back to modified time if unavailable on Linux.
    CreatedOrModified,
}

impl Default for DateFilterBasis {
    fn default() -> Self {
        Self::Modified
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DateFilter {
    /// Files strictly older than `cutoff_utc` are ignored during upload/sync.
    pub cutoff_utc: chrono::DateTime<chrono::Utc>,
    pub basis: DateFilterBasis,
}

impl DateFilter {
    /// Returns `true` if the local file meets the date cutoff (should be included),
    /// or `false` if it is older than `cutoff_utc` and should be ignored.
    pub fn includes_local_file(&self, path: &Path) -> bool {
        let Ok(meta) = fs::metadata(path) else {
            return true;
        };
        let sys_time = match self.basis {
            DateFilterBasis::Modified => meta.modified().ok(),
            DateFilterBasis::CreatedOrModified => meta.created().ok().or_else(|| meta.modified().ok()),
        };
        match sys_time {
            Some(st) => {
                let dt: chrono::DateTime<chrono::Utc> = st.into();
                dt >= self.cutoff_utc
            }
            None => true,
        }
    }

    /// Returns `true` if a remote file timestamp meets the date cutoff.
    pub fn includes_remote_time(&self, remote_time: Option<chrono::DateTime<chrono::Utc>>) -> bool {
        match remote_time {
            Some(dt) => dt >= self.cutoff_utc,
            None => true,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Keep running in the Cinnamon system tray when the window is closed.
    pub background_mode: bool,
    /// Master switch: when false, completely disconnects syncing and halts all network transfers.
    pub master_connected: bool,
    /// Path to the user's Google Cloud OAuth Desktop client_secret.json.
    pub oauth_client_path: Option<PathBuf>,
    /// Chunk size in bytes for resumable uploads (must be a multiple of 256 KiB).
    pub chunk_size_bytes: usize,
    /// Maximum automatic retries per file on transient network failure.
    pub max_retries: u32,
    /// Conflict resolution policy.
    pub conflict_policy: ConflictPolicy,
    /// Saved folder sync / transfer profiles.
    pub sync_profiles: Vec<SyncProfile>,
    /// Whether the user has completed or dismissed the first-open Google OAuth setup tutorial.
    #[serde(default)]
    pub onboarding_completed: bool,
    /// Visual theme (System, Light, Dark, PowderSparklePink).
    #[serde(default)]
    pub theme: AppTheme,
    /// Whether to show the optional date-filter dialog before uploading or syncing.
    #[serde(default = "default_true")]
    pub prompt_date_filter: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            background_mode: true,
            master_connected: true,
            oauth_client_path: None,
            // 8 MiB — multiple of 256 KiB as required by Google Drive resumable upload API
            chunk_size_bytes: 8 * 1024 * 1024,
            max_retries: 5,
            conflict_policy: ConflictPolicy::OverwriteIfHashDiffers,
            sync_profiles: Vec::new(),
            onboarding_completed: false,
            theme: AppTheme::System,
            prompt_date_filter: true,
        }
    }
}

impl AppConfig {
    pub fn config_dir() -> Result<PathBuf> {
        let base = dirs::config_dir()
            .context("Could not determine XDG config directory")?;
        let dir = base.join("mintdrive");
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    pub fn data_dir() -> Result<PathBuf> {
        let base = dirs::data_local_dir()
            .context("Could not determine XDG data directory")?;
        let dir = base.join("mintdrive");
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    pub fn logs_dir() -> Result<PathBuf> {
        let dir = Self::data_dir()?.join("logs");
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    pub fn state_db_path() -> Result<PathBuf> {
        Ok(Self::data_dir()?.join("state.db"))
    }

    pub fn config_file_path() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("config.json"))
    }

    pub fn default_client_secret_path() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("client_secret.json"))
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_file_path()?;
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            let mut cfg = Self::default();
            if let Ok(default_secret) = Self::default_client_secret_path() {
                if default_secret.exists() {
                    cfg.oauth_client_path = Some(default_secret);
                }
            }
            return Ok(cfg);
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config from {}", path.display()))?;
        let mut cfg: AppConfig = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse config JSON at {}", path.display()))?;
        // Ensure chunk size is always a valid multiple of 256 KiB (minimum 256 KiB)
        let gran = 256 * 1024;
        if cfg.chunk_size_bytes < gran {
            cfg.chunk_size_bytes = gran;
        } else {
            cfg.chunk_size_bytes = (cfg.chunk_size_bytes / gran) * gran;
        }
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_file_path()?;
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        fs::write(path, json)?;
        Ok(())
    }
}
