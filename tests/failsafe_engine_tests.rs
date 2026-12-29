use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

use mintdrive::auth::AuthManager;
use mintdrive::config::{ConflictPolicy, TransferMode};
use mintdrive::drive::{
    DriveBackend, DriveFile, UploadChunkOutcome, UploadSessionStatus, DRIVE_FOLDER_MIME,
};
use mintdrive::integrity::{compute_bytes_md5, compute_file_fingerprint, part_file_path};
use mintdrive::logging::AppLogger;
use mintdrive::state::{ItemStatus, StateStore, TransferDirection, TransferItemRecord};
use mintdrive::transfer::{EngineSettings, TransferEngine};

#[derive(Clone)]
struct StoredNode {
    file: DriveFile,
    content: Vec<u8>,
}

struct UploadSession {
    parent_id: String,
    name: String,
    existing_file_id: Option<String>,
    mime_type: String,
    buffer: Vec<u8>,
}

/// In-memory fault-injecting Google Drive backend for deterministic failsafe testing.
struct MockDriveBackend {
    nodes: Mutex<HashMap<String, StoredNode>>,
    sessions: Mutex<HashMap<String, UploadSession>>,
    next_id: AtomicUsize,
    /// Number of upcoming `upload_chunk` calls that will fail with a simulated network drop.
    fail_next_upload_chunks: AtomicUsize,
    /// Number of upcoming `download_chunk` calls that will fail with a simulated network drop.
    fail_next_download_chunks: AtomicUsize,
    /// Number of upcoming completed uploads that will return a corrupted MD5 checksum.
    corrupt_next_upload_md5: AtomicUsize,
    /// Number of upcoming download chunks that will return corrupted bytes.
    corrupt_next_download_chunk: AtomicUsize,
    /// Record of deleted remote file IDs (proves broken remote files are cleaned up).
    deleted_ids: Mutex<Vec<String>>,
    /// Count of `query_upload_status` calls (proves resumable offset probing happened).
    resume_probes: AtomicUsize,
}

impl MockDriveBackend {
    fn new() -> Self {
        let mut nodes = HashMap::new();
        nodes.insert(
            "root".to_string(),
            StoredNode {
                file: DriveFile {
                    id: "root".to_string(),
                    name: "My Drive".to_string(),
                    mime_type: DRIVE_FOLDER_MIME.to_string(),
                    size: None,
                    md5_checksum: None,
                    modified_time: Some(Utc::now()),
                    parents: vec![],
                    trashed: false,
                },
                content: Vec::new(),
            },
        );
        Self {
            nodes: Mutex::new(nodes),
            sessions: Mutex::new(HashMap::new()),
            next_id: AtomicUsize::new(1),
            fail_next_upload_chunks: AtomicUsize::new(0),
            fail_next_download_chunks: AtomicUsize::new(0),
            corrupt_next_upload_md5: AtomicUsize::new(0),
            corrupt_next_download_chunk: AtomicUsize::new(0),
            deleted_ids: Mutex::new(Vec::new()),
            resume_probes: AtomicUsize::new(0),
        }
    }

    fn alloc_id(&self, prefix: &str) -> String {
        let n = self.next_id.fetch_add(1, Ordering::SeqCst);
        format!("{prefix}-{n}")
    }

    fn seed_folder(&self, parent_id: &str, name: &str) -> DriveFile {
        let id = self.alloc_id("folder");
        let file = DriveFile {
            id: id.clone(),
            name: name.to_string(),
            mime_type: DRIVE_FOLDER_MIME.to_string(),
            size: None,
            md5_checksum: None,
            modified_time: Some(Utc::now()),
            parents: vec![parent_id.to_string()],
            trashed: false,
        };
        self.nodes.lock().unwrap().insert(
            id,
            StoredNode {
                file: file.clone(),
                content: Vec::new(),
            },
        );
        file
    }

    fn seed_file(&self, parent_id: &str, name: &str, data: &[u8]) -> DriveFile {
        let id = self.alloc_id("file");
        let md5 = compute_bytes_md5(data);
        let file = DriveFile {
            id: id.clone(),
            name: name.to_string(),
            mime_type: "application/octet-stream".to_string(),
            size: Some(data.len() as u64),
            md5_checksum: Some(md5),
            modified_time: Some(Utc::now()),
            parents: vec![parent_id.to_string()],
            trashed: false,
        };
        self.nodes.lock().unwrap().insert(
            id,
            StoredNode {
                file: file.clone(),
                content: data.to_vec(),
            },
        );
        file
    }

    fn count_files(&self) -> usize {
        self.nodes
            .lock()
            .unwrap()
            .values()
            .filter(|n| !n.file.is_folder())
            .count()
    }
}

#[async_trait]
impl DriveBackend for MockDriveBackend {
    async fn list_children(&self, folder_id: &str) -> Result<Vec<DriveFile>> {
        let nodes = self.nodes.lock().unwrap();
        Ok(nodes
            .values()
            .filter(|n| n.file.parents.iter().any(|p| p == folder_id) && !n.file.trashed)
            .map(|n| n.file.clone())
            .collect())
    }

    async fn find_child_by_name(&self, parent_id: &str, name: &str) -> Result<Option<DriveFile>> {
        let nodes = self.nodes.lock().unwrap();
        Ok(nodes
            .values()
            .find(|n| {
                n.file.parents.iter().any(|p| p == parent_id)
                    && n.file.name == name
                    && !n.file.trashed
            })
            .map(|n| n.file.clone()))
    }

    async fn create_folder(&self, parent_id: &str, name: &str) -> Result<DriveFile> {
        Ok(self.seed_folder(parent_id, name))
    }

    async fn get_file_metadata(&self, file_id: &str) -> Result<DriveFile> {
        self.nodes
            .lock()
            .unwrap()
            .get(file_id)
            .map(|n| n.file.clone())
            .ok_or_else(|| anyhow!("File not found: {file_id}"))
    }

    async fn delete_file(&self, file_id: &str) -> Result<()> {
        self.nodes.lock().unwrap().remove(file_id);
        self.deleted_ids.lock().unwrap().push(file_id.to_string());
        Ok(())
    }

    async fn initiate_resumable_upload(
        &self,
        parent_id: &str,
        name: &str,
        existing_file_id: Option<&str>,
        _total_size: u64,
        mime_type: &str,
    ) -> Result<String> {
        let uri = format!("mock://upload/{}", self.alloc_id("sess"));
        self.sessions.lock().unwrap().insert(
            uri.clone(),
            UploadSession {
                parent_id: parent_id.to_string(),
                name: name.to_string(),
                existing_file_id: existing_file_id.map(|s| s.to_string()),
                mime_type: mime_type.to_string(),
                buffer: Vec::new(),
            },
        );
        Ok(uri)
    }

    async fn query_upload_status(
        &self,
        resumable_uri: &str,
        _total_size: u64,
    ) -> Result<UploadSessionStatus> {
        self.resume_probes.fetch_add(1, Ordering::SeqCst);
        let sessions = self.sessions.lock().unwrap();
        match sessions.get(resumable_uri) {
            Some(sess) => Ok(UploadSessionStatus::Active {
                next_offset: sess.buffer.len() as u64,
            }),
            None => Ok(UploadSessionStatus::Expired),
        }
    }

    async fn upload_chunk(
        &self,
        resumable_uri: &str,
        offset: u64,
        total_size: u64,
        chunk: Bytes,
    ) -> Result<UploadChunkOutcome> {
        if self.fail_next_upload_chunks.load(Ordering::SeqCst) > 0 {
            self.fail_next_upload_chunks.fetch_sub(1, Ordering::SeqCst);
            bail!("Simulated network connection reset during upload chunk");
        }

        let mut sessions = self.sessions.lock().unwrap();
        let sess = sessions
            .get_mut(resumable_uri)
            .ok_or_else(|| anyhow!("Upload session expired"))?;

        if offset != sess.buffer.len() as u64 {
            bail!(
                "Offset mismatch: expected {}, got {}",
                sess.buffer.len(),
                offset
            );
        }

        sess.buffer.extend_from_slice(&chunk);
        let new_len = sess.buffer.len() as u64;

        if new_len < total_size {
            return Ok(UploadChunkOutcome::Continue {
                next_offset: new_len,
            });
        }

        // Finalize file in mock Drive
        let finished = sessions.remove(resumable_uri).unwrap();
        let file_id = finished
            .existing_file_id
            .unwrap_or_else(|| self.alloc_id("file"));

        let md5 = if self.corrupt_next_upload_md5.load(Ordering::SeqCst) > 0 {
            self.corrupt_next_upload_md5.fetch_sub(1, Ordering::SeqCst);
            "0000000000000000000000000000dead".to_string()
        } else {
            compute_bytes_md5(&finished.buffer)
        };

        let drive_file = DriveFile {
            id: file_id.clone(),
            name: finished.name,
            mime_type: finished.mime_type,
            size: Some(finished.buffer.len() as u64),
            md5_checksum: Some(md5),
            modified_time: Some(Utc::now()),
            parents: vec![finished.parent_id],
            trashed: false,
        };

        self.nodes.lock().unwrap().insert(
            file_id,
            StoredNode {
                file: drive_file.clone(),
                content: finished.buffer,
            },
        );

        Ok(UploadChunkOutcome::Completed(drive_file))
    }

    async fn download_chunk(
        &self,
        file_id: &str,
        start_offset: u64,
        end_inclusive: u64,
    ) -> Result<Bytes> {
        if self.fail_next_download_chunks.load(Ordering::SeqCst) > 0 {
            self.fail_next_download_chunks.fetch_sub(1, Ordering::SeqCst);
            bail!("Simulated network connection drop during download chunk");
        }

        let nodes = self.nodes.lock().unwrap();
        let node = nodes
            .get(file_id)
            .ok_or_else(|| anyhow!("Remote file not found: {file_id}"))?;
        let start = start_offset as usize;
        let end = ((end_inclusive as usize) + 1).min(node.content.len());
        let mut slice = node.content[start..end].to_vec();

        if self.corrupt_next_download_chunk.load(Ordering::SeqCst) > 0 {
            self.corrupt_next_download_chunk.fetch_sub(1, Ordering::SeqCst);
            if !slice.is_empty() {
                slice[0] ^= 0xFF; // Flip bits to simulate wire corruption!
            }
        }

        Ok(Bytes::from(slice))
    }
}

fn build_test_engine(
    tmp: &TempDir,
    chunk_size: usize,
) -> (Arc<MockDriveBackend>, TransferEngine<MockDriveBackend>, AppLogger) {
    let backend = Arc::new(MockDriveBackend::new());
    let store = StateStore::open_in_memory().unwrap();
    let logger = AppLogger::new(tmp.path().join("logs")).unwrap();
    let settings = EngineSettings {
        chunk_size_bytes: chunk_size,
        max_retries: 4,
        retry_base_delay_ms: 10,
        conflict_policy: ConflictPolicy::OverwriteIfHashDiffers,
    };
    let engine = TransferEngine::new(Arc::clone(&backend), store, logger.clone(), settings);
    (backend, engine, logger)
}

#[tokio::test]
async fn test_recursive_folder_upload_and_md5_dedup_skip() {
    let tmp = TempDir::new().unwrap();
    let local_root = tmp.path().join("my_project");
    fs::create_dir_all(local_root.join("sub1/deep")).unwrap();
    fs::create_dir_all(local_root.join("sub2")).unwrap();

    fs::write(local_root.join("readme.txt"), b"hello linux mint").unwrap();
    fs::write(local_root.join("sub1/deep/data.bin"), vec![42u8; 5000]).unwrap();
    fs::write(local_root.join("sub2/notes.md"), b"# Notes").unwrap();

    let (backend, engine, logger) = build_test_engine(&tmp, 1024);

    // 1st run: uploads all 3 files across nested subfolders
    let sum1 = engine
        .upload_folder_recursive(&local_root, "root", "my_project")
        .await
        .unwrap();
    assert_eq!(sum1.completed, 3);
    assert_eq!(sum1.skipped, 0);
    assert_eq!(sum1.failed, 0);
    assert_eq!(backend.count_files(), 3);

    // 2nd run: identical files must be skipped via size + MD5 verification!
    let sum2 = engine
        .upload_folder_recursive(&local_root, "root", "my_project")
        .await
        .unwrap();
    assert_eq!(sum2.completed, 0);
    assert_eq!(sum2.skipped, 3);
    assert_eq!(sum2.failed, 0);

    // Verify persistent log file was written to disk
    let log_text = fs::read_to_string(logger.current_log_file()).unwrap();
    assert!(log_text.contains("MD5 verified"));
    assert!(log_text.contains("SKIP"));
}

#[tokio::test]
async fn test_recursive_folder_download_and_atomic_finalize() {
    let tmp = TempDir::new().unwrap();
    let (backend, engine, _) = build_test_engine(&tmp, 1024);

    let remote_root = backend.seed_folder("root", "Photos");
    let sub = backend.seed_folder(&remote_root.id, "2026");
    backend.seed_file(&remote_root.id, "index.txt", b"photo index");
    let big_bytes: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
    backend.seed_file(&sub.id, "trip.jpg", &big_bytes);

    let dest = tmp.path().join("downloaded_photos");
    let sum = engine
        .download_folder_recursive(&remote_root.id, "Photos", &dest)
        .await
        .unwrap();

    assert_eq!(sum.completed, 2);
    assert_eq!(sum.failed, 0);
    assert_eq!(fs::read(dest.join("index.txt")).unwrap(), b"photo index");
    assert_eq!(fs::read(dest.join("2026/trip.jpg")).unwrap(), big_bytes);

    // Ensure no .mintdrive.part files remain after atomic finalization
    assert!(!part_file_path(&dest.join("index.txt")).exists());
    assert!(!part_file_path(&dest.join("2026/trip.jpg")).exists());

    // Second run skips both because local MD5 matches remote MD5
    let sum2 = engine
        .download_folder_recursive(&remote_root.id, "Photos", &dest)
        .await
        .unwrap();
    assert_eq!(sum2.completed, 0);
    assert_eq!(sum2.skipped, 2);
}

#[tokio::test]
async fn test_upload_recovers_from_mid_transfer_network_drop() {
    let tmp = TempDir::new().unwrap();
    let file_path = tmp.path().join("large.bin");
    let data: Vec<u8> = (0..4096).map(|i| (i % 199) as u8).collect();
    fs::write(&file_path, &data).unwrap();

    let (backend, engine, _) = build_test_engine(&tmp, 1024);
    // Drop connection on the 1st chunk attempt; retry must probe & complete cleanly
    backend.fail_next_upload_chunks.store(1, Ordering::SeqCst);

    let sum = engine
        .upload_selected_files(&[file_path.clone()], "root", "My Drive")
        .await
        .unwrap();
    assert_eq!(sum.completed, 1);
    assert_eq!(sum.failed, 0);
    assert!(
        backend.resume_probes.load(Ordering::SeqCst) >= 1,
        "Expected engine to probe resumable upload offset after connection drop"
    );

    let remote = backend
        .find_child_by_name("root", "large.bin")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(remote.size, Some(4096));
    assert_eq!(
        remote.md5_checksum.as_deref(),
        Some(compute_bytes_md5(&data).as_str())
    );
}

#[tokio::test]
async fn test_corrupt_upload_deletes_broken_remote_file_and_reuploads() {
    let tmp = TempDir::new().unwrap();
    let file_path = tmp.path().join("critical.db");
    let data = b"super important backup payload 1234567890";
    fs::write(&file_path, data).unwrap();

    let (backend, engine, _) = build_test_engine(&tmp, 1024);
    // First upload completes with a corrupted remote MD5!
    backend.corrupt_next_upload_md5.store(1, Ordering::SeqCst);

    let sum = engine
        .upload_selected_files(&[file_path], "root", "My Drive")
        .await
        .unwrap();
    assert_eq!(sum.completed, 1);
    assert_eq!(sum.failed, 0);

    // Prove the broken remote file was deleted before re-uploading!
    let deleted = backend.deleted_ids.lock().unwrap().clone();
    assert_eq!(
        deleted.len(),
        1,
        "Broken remote file must be deleted on post-upload MD5 mismatch"
    );

    let final_remote = backend
        .find_child_by_name("root", "critical.db")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        final_remote.md5_checksum.as_deref(),
        Some(compute_bytes_md5(data).as_str())
    );
}

#[tokio::test]
async fn test_corrupt_download_and_oversized_part_cleanup_and_recovery() {
    let tmp = TempDir::new().unwrap();
    let (backend, engine, _) = build_test_engine(&tmp, 1024);

    let payload: Vec<u8> = (0..3000).map(|i| (i % 131) as u8).collect();
    let rf = backend.seed_file("root", "archive.tar", &payload);

    let dest_dir = tmp.path().join("dl");
    fs::create_dir_all(&dest_dir).unwrap();
    let final_path = dest_dir.join("archive.tar");

    // Pre-plant an oversized broken .part file to verify automatic cleanup
    let ppath = part_file_path(&final_path);
    fs::write(&ppath, vec![0xAAu8; 9999]).unwrap();

    // Also inject 1 wire-corrupted chunk AND 1 network drop!
    backend.corrupt_next_download_chunk.store(1, Ordering::SeqCst);
    backend.fail_next_download_chunks.store(1, Ordering::SeqCst);

    let sum = engine
        .download_selected_files(&[rf], &dest_dir)
        .await
        .unwrap();
    assert_eq!(sum.completed, 1);
    assert_eq!(sum.failed, 0);

    // Final file must exist with exact MD5 and no leftover .part file
    assert!(!ppath.exists());
    let fp = compute_file_fingerprint(&final_path).unwrap();
    assert_eq!(fp.size, 3000);
    assert_eq!(fp.md5_hex, compute_bytes_md5(&payload));
}

#[tokio::test]
async fn test_master_disconnect_and_pause_resume_integrity() {
    let tmp = TempDir::new().unwrap();
    let (backend, engine, _) = build_test_engine(&tmp, 1024);

    // When Master Switch is OFF, starting any transfer must be refused cleanly
    engine.set_master_connected(false);
    let err = engine
        .download_folder_recursive("root", "My Drive", tmp.path())
        .await;
    assert!(err.is_err());

    // Turn Master Switch back ON, pause mid-queue, then resume
    engine.set_master_connected(true);
    let rf = backend.seed_file("root", "doc.pdf", b"pdf content here");
    engine.set_paused(true);

    let dest = tmp.path().join("resumed");
    let sum_paused = engine
        .download_selected_files(&[rf], &dest)
        .await
        .unwrap();
    assert_eq!(sum_paused.paused, 1);
    assert_eq!(sum_paused.completed, 0);
    assert!(!dest.join("doc.pdf").exists());

    // Resume pending items -> verifies integrity & finishes download
    let sum_resumed = engine.resume_pending_items().await.unwrap();
    assert_eq!(sum_resumed.completed, 1);
    assert_eq!(fs::read(dest.join("doc.pdf")).unwrap(), b"pdf content here");
}

#[tokio::test]
async fn test_bidirectional_sync_reconciles_both_sides() {
    let tmp = TempDir::new().unwrap();
    let (backend, engine, _) = build_test_engine(&tmp, 1024);

    let local_dir = tmp.path().join("sync_dir");
    fs::create_dir_all(local_dir.join("nested")).unwrap();
    fs::write(local_dir.join("local_only.txt"), b"from linux mint").unwrap();
    fs::write(local_dir.join("shared.txt"), b"same content").unwrap();
    fs::write(local_dir.join("nested/deep.txt"), b"deep local").unwrap();

    let remote_sync = backend.seed_folder("root", "SyncFolder");
    backend.seed_file(&remote_sync.id, "remote_only.txt", b"from google drive");
    backend.seed_file(&remote_sync.id, "shared.txt", b"same content");

    let sum = engine
        .sync_folders(
            &local_dir,
            &remote_sync.id,
            "SyncFolder",
            TransferMode::SyncBidirectional,
        )
        .await
        .unwrap();

    // local_only.txt + nested/deep.txt uploaded, remote_only.txt downloaded, shared.txt skipped
    assert_eq!(sum.completed, 3);
    assert_eq!(sum.failed, 0);

    // Local now has remote_only.txt
    assert_eq!(
        fs::read(local_dir.join("remote_only.txt")).unwrap(),
        b"from google drive"
    );
    // Remote now has local_only.txt and nested/deep.txt
    assert!(backend
        .find_child_by_name(&remote_sync.id, "local_only.txt")
        .await
        .unwrap()
        .is_some());
    let nested_remote = backend
        .find_child_by_name(&remote_sync.id, "nested")
        .await
        .unwrap()
        .unwrap();
    assert!(backend
        .find_child_by_name(&nested_remote.id, "deep.txt")
        .await
        .unwrap()
        .is_some());
}

#[test]
fn test_crash_recovery_preserves_resumable_uri() {
    let store = StateStore::open_in_memory().unwrap();
    let job = store
        .create_job(
            TransferMode::UploadFolder,
            std::path::Path::new("/tmp/a"),
            "root",
            "My Drive",
        )
        .unwrap();
    let item = TransferItemRecord {
        id: "item-1".to_string(),
        job_id: job.id.clone(),
        direction: TransferDirection::Upload,
        local_path: "/tmp/a/video.mp4".into(),
        remote_id: None,
        remote_parent_id: Some("root".to_string()),
        relative_path: "video.mp4".to_string(),
        file_size: 10_000_000,
        local_md5: Some("abc".to_string()),
        remote_md5: None,
        bytes_transferred: 4_000_000,
        resumable_uri: Some("https://upload.googleapis.com/session/xyz".to_string()),
        status: ItemStatus::Transferring,
        error_message: None,
        attempts: 1,
        updated_at: Utc::now().to_rfc3339(),
    };
    store.insert_item(&item).unwrap();

    let recovered = store.recover_interrupted_items().unwrap();
    assert_eq!(recovered, 1);

    let resumable = store.list_resumable_items().unwrap();
    assert_eq!(resumable.len(), 1);
    assert_eq!(resumable[0].status, ItemStatus::Paused);
    assert_eq!(
        resumable[0].resumable_uri.as_deref(),
        Some("https://upload.googleapis.com/session/xyz")
    );
    assert_eq!(resumable[0].bytes_transferred, 4_000_000);
}

#[test]
fn test_parse_google_desktop_client_secret_json() {
    let sample = r#"{
        "installed": {
            "client_id": "12345.apps.googleusercontent.com",
            "client_secret": "GOCSPX-example-secret"
        }
    }"#;
    let creds = AuthManager::parse_client_secret_json(sample).unwrap();
    assert_eq!(creds.client_id, "12345.apps.googleusercontent.com");
    assert_eq!(creds.client_secret, "GOCSPX-example-secret");
}

#[tokio::test]
async fn test_multi_folder_upload_and_mixed_folder_download() {
    let tmp = TempDir::new().unwrap();
    let dir_a = tmp.path().join("FolderA");
    let dir_b = tmp.path().join("FolderB");
    fs::create_dir_all(dir_a.join("nested_a")).unwrap();
    fs::create_dir_all(dir_b.join("nested_b")).unwrap();
    fs::write(dir_a.join("a1.txt"), b"alpha 1").unwrap();
    fs::write(dir_a.join("nested_a/a2.txt"), b"alpha 2").unwrap();
    fs::write(dir_b.join("b1.txt"), b"beta 1").unwrap();
    fs::write(dir_b.join("nested_b/b2.txt"), b"beta 2").unwrap();

    let (backend, engine, _) = build_test_engine(&tmp, 1024);

    // 1. Upload both folders recursively in one call
    let sum_up = engine
        .upload_multiple_folders_recursive(&[dir_a.clone(), dir_b.clone()], "root", None)
        .await
        .unwrap();
    assert_eq!(sum_up.completed, 4);
    assert_eq!(sum_up.failed, 0);

    // Also seed a standalone file at root
    let standalone = backend.seed_file("root", "solo.txt", b"solo file");
    let remote_a = backend.find_child_by_name("root", "FolderA").await.unwrap().unwrap();
    let remote_b = backend.find_child_by_name("root", "FolderB").await.unwrap().unwrap();

    // 2. Download mixed selection (1 file + 2 folders recursively)
    let dl_dest = tmp.path().join("mixed_download");
    let sum_dl = engine
        .download_selected_items(&[standalone, remote_a, remote_b], &dl_dest)
        .await
        .unwrap();
    assert_eq!(sum_dl.completed, 5);
    assert_eq!(sum_dl.failed, 0);
    assert_eq!(fs::read(dl_dest.join("solo.txt")).unwrap(), b"solo file");
    assert_eq!(fs::read(dl_dest.join("FolderA/nested_a/a2.txt")).unwrap(), b"alpha 2");
    assert_eq!(fs::read(dl_dest.join("FolderB/nested_b/b2.txt")).unwrap(), b"beta 2");
}

#[tokio::test]
async fn test_date_filter_ignores_files_older_than_cutoff() {
    use chrono::Duration;
    use mintdrive::config::{DateFilter, DateFilterBasis};

    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("dated_folder");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("recent.txt"), b"brand new").unwrap();

    let (backend, engine, logger) = build_test_engine(&tmp, 1024);

    // Cutoff set to 1 day in the future -> every current file is strictly older -> must be ignored!
    let future_filter = DateFilter {
        cutoff_utc: Utc::now() + Duration::days(1),
        basis: DateFilterBasis::Modified,
    };
    let sum_ignored = engine
        .upload_folder_recursive_filtered(&src, "root", "dated_folder", Some(&future_filter))
        .await
        .unwrap();
    assert_eq!(sum_ignored.completed, 0);
    assert_eq!(sum_ignored.skipped, 1);
    assert_eq!(backend.count_files(), 0);

    let log_text = fs::read_to_string(logger.current_log_file()).unwrap();
    assert!(log_text.contains("IGNORED"));

    // Cutoff set to 1 day in the past -> file is newer -> must be uploaded!
    let past_filter = DateFilter {
        cutoff_utc: Utc::now() - Duration::days(1),
        basis: DateFilterBasis::CreatedOrModified,
    };
    let sum_included = engine
        .upload_folder_recursive_filtered(&src, "root", "dated_folder", Some(&past_filter))
        .await
        .unwrap();
    assert_eq!(sum_included.completed, 1);
    assert_eq!(backend.count_files(), 1);
}

#[test]
fn test_v01_config_json_backward_compatibility() {
    use mintdrive::config::{AppConfig, AppTheme};

    // Simulate an existing v0.1.0 user config.json with NO onboarding_completed, theme, or prompt_date_filter
    let legacy_json = r#"{
        "background_mode": true,
        "master_connected": true,
        "oauth_client_path": "/home/user/.config/mintdrive/client_secret.json",
        "chunk_size_bytes": 8388608,
        "max_retries": 5,
        "conflict_policy": "OverwriteIfHashDiffers",
        "sync_profiles": []
    }"#;
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("config.json");
    fs::write(&path, legacy_json).unwrap();

    let cfg = AppConfig::load_from(&path).unwrap();
    assert!(cfg.background_mode);
    assert!(cfg.master_connected);
    assert_eq!(
        cfg.oauth_client_path.as_deref(),
        Some(std::path::Path::new("/home/user/.config/mintdrive/client_secret.json"))
    );
    assert_eq!(cfg.theme, AppTheme::System);
    assert!(cfg.prompt_date_filter);
}

