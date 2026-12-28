use anyhow::{Context, Result};
use md5::{Digest, Md5};
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

const HASH_BUF_SIZE: usize = 64 * 1024;
pub const PART_EXTENSION: &str = ".mintdrive.part";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFingerprint {
    pub size: u64,
    pub md5_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntegrityStatus {
    /// File exists and matches both size and MD5 checksum (when provided).
    VerifiedMatch,
    /// File does not exist at target path.
    Missing,
    /// File exists, but byte size differs.
    SizeMismatch { actual: u64, expected: u64 },
    /// File exists and size matches, but MD5 checksum differs.
    HashMismatch { actual: String, expected: String },
}

/// Computes the streaming MD5 hex digest and file size of a local file without loading it into RAM.
pub fn compute_file_fingerprint(path: &Path) -> Result<FileFingerprint> {
    let file = File::open(path)
        .with_context(|| format!("Failed to open file for hashing: {}", path.display()))?;
    let metadata = file.metadata()?;
    let size = metadata.len();

    let mut reader = BufReader::with_capacity(HASH_BUF_SIZE, file);
    let mut hasher = Md5::new();
    let mut buf = [0u8; HASH_BUF_SIZE];

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }

    let digest = hasher.finalize();
    let md5_hex = format!("{:x}", digest);
    Ok(FileFingerprint { size, md5_hex })
}

/// Computes MD5 hex digest of an in-memory byte slice.
pub fn compute_bytes_md5(data: &[u8]) -> String {
    let mut hasher = Md5::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

/// Verifies a local file against expected size and optional expected MD5 checksum.
pub fn verify_local_file(
    path: &Path,
    expected_size: Option<u64>,
    expected_md5: Option<&str>,
) -> Result<IntegrityStatus> {
    if !path.exists() {
        return Ok(IntegrityStatus::Missing);
    }

    let meta = fs::metadata(path)?;
    let actual_size = meta.len();

    if let Some(exp_size) = expected_size {
        if actual_size != exp_size {
            return Ok(IntegrityStatus::SizeMismatch {
                actual: actual_size,
                expected: exp_size,
            });
        }
    }

    if let Some(exp_md5) = expected_md5 {
        let fp = compute_file_fingerprint(path)?;
        if !fp.md5_hex.eq_ignore_ascii_case(exp_md5) {
            return Ok(IntegrityStatus::HashMismatch {
                actual: fp.md5_hex,
                expected: exp_md5.to_lowercase(),
            });
        }
    }

    Ok(IntegrityStatus::VerifiedMatch)
}

/// Returns the temporary `.mintdrive.part` path used for atomic failsafe downloads.
pub fn part_file_path(final_path: &Path) -> PathBuf {
    let mut os = final_path.as_os_str().to_os_string();
    os.push(PART_EXTENSION);
    PathBuf::from(os)
}

/// Deletes a broken or partial `.mintdrive.part` file if it exists.
pub fn cleanup_part_file(part_path: &Path) -> Result<bool> {
    if part_path.exists() {
        fs::remove_file(part_path)
            .with_context(|| format!("Failed to remove broken part file {}", part_path.display()))?;
        return Ok(true);
    }
    Ok(false)
}

/// Verifies a completed `.part` file against expected size & MD5, then atomically renames it
/// to `final_path`. If verification fails, deletes the broken `.part` file and returns the mismatch.
pub fn verify_and_finalize_download(
    part_path: &Path,
    final_path: &Path,
    expected_size: Option<u64>,
    expected_md5: Option<&str>,
) -> Result<IntegrityStatus> {
    let status = verify_local_file(part_path, expected_size, expected_md5)?;
    match status {
        IntegrityStatus::VerifiedMatch => {
            if let Some(parent) = final_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(part_path, final_path).with_context(|| {
                format!(
                    "Failed to atomically rename {} -> {}",
                    part_path.display(),
                    final_path.display()
                )
            })?;
            Ok(IntegrityStatus::VerifiedMatch)
        }
        other => {
            // Broken/corrupt download — delete the partial file so no corrupted file remains
            let _ = cleanup_part_file(part_path);
            Ok(other)
        }
    }
}

/// Generates a conflict-safe copy filename (e.g., `report (conflict 2026-12-28).pdf`).
pub fn conflict_copy_path(original: &Path) -> PathBuf {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let stem = original
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let new_name = match original.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!("{stem} (conflict {stamp}).{ext}"),
        None => format!("{stem} (conflict {stamp})"),
    };
    original.with_file_name(new_name)
}
