use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::AuthManager;

pub const DRIVE_FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
const DRIVE_UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";
const FILE_FIELDS: &str = "id,name,mimeType,size,md5Checksum,modifiedTime,parents,trashed";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveFile {
    pub id: String,
    pub name: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    pub size: Option<u64>,
    #[serde(rename = "md5Checksum")]
    pub md5_checksum: Option<String>,
    #[serde(rename = "modifiedTime")]
    pub modified_time: Option<DateTime<Utc>>,
    #[serde(default)]
    pub parents: Vec<String>,
    #[serde(default)]
    pub trashed: bool,
}

impl DriveFile {
    pub fn is_folder(&self) -> bool {
        self.mime_type == DRIVE_FOLDER_MIME
    }

    pub fn is_google_workspace_doc(&self) -> bool {
        self.mime_type.starts_with("application/vnd.google-apps.") && !self.is_folder()
    }
}

fn deserialize_opt_u64<'de, D>(deserializer: D) -> std::result::Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<serde_json::Value>::deserialize(deserializer)?;
    match opt {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => Ok(n.as_u64()),
        Some(serde_json::Value::String(s)) => Ok(s.parse::<u64>().ok()),
        _ => Ok(None),
    }
}

#[derive(Debug, Clone)]
pub enum UploadChunkOutcome {
    /// Server acknowledged bytes up to `next_offset` (HTTP 308 Resume Incomplete).
    Continue { next_offset: u64 },
    /// Upload finalized and Drive returned the created/updated file metadata (HTTP 200/201).
    Completed(DriveFile),
}

#[derive(Debug, Clone)]
pub enum UploadSessionStatus {
    /// Session is active; resume from `next_offset`.
    Active { next_offset: u64 },
    /// Session already completed on the server.
    Completed(DriveFile),
    /// Session expired or not found (404/410) — caller must initiate a new session.
    Expired,
}

/// Abstraction over Google Drive operations so both the real REST v3 client and
/// fault-injecting mock backends (for failsafe integration tests) share the exact same engine.
#[async_trait]
pub trait DriveBackend: Send + Sync {
    async fn list_children(&self, folder_id: &str) -> Result<Vec<DriveFile>>;
    async fn find_child_by_name(&self, parent_id: &str, name: &str) -> Result<Option<DriveFile>>;
    async fn create_folder(&self, parent_id: &str, name: &str) -> Result<DriveFile>;
    async fn get_file_metadata(&self, file_id: &str) -> Result<DriveFile>;
    async fn delete_file(&self, file_id: &str) -> Result<()>;

    /// Initiates a Google Drive resumable upload session (create new or overwrite `existing_file_id`).
    async fn initiate_resumable_upload(
        &self,
        parent_id: &str,
        name: &str,
        existing_file_id: Option<&str>,
        total_size: u64,
        mime_type: &str,
    ) -> Result<String>;

    /// Queries Google Drive for the exact byte offset committed so far on a resumable upload URI.
    async fn query_upload_status(
        &self,
        resumable_uri: &str,
        total_size: u64,
    ) -> Result<UploadSessionStatus>;

    /// Uploads a single chunk `[offset .. offset + chunk.len())` to a resumable upload URI.
    async fn upload_chunk(
        &self,
        resumable_uri: &str,
        offset: u64,
        total_size: u64,
        chunk: Bytes,
    ) -> Result<UploadChunkOutcome>;

    /// Downloads a byte range `[start_offset .. start_offset + max_len)` from a Drive file.
    async fn download_chunk(
        &self,
        file_id: &str,
        start_offset: u64,
        end_inclusive: u64,
    ) -> Result<Bytes>;
}

#[derive(Deserialize)]
struct FileListResponse {
    files: Vec<DriveFile>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

/// Real Google Drive REST API v3 client using `reqwest` + `AuthManager`.
#[derive(Clone)]
pub struct GoogleDriveClient {
    http: reqwest::Client,
    auth: AuthManager,
}

impl GoogleDriveClient {
    pub fn new(auth: AuthManager) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent("MintDrive/0.1 (Linux Mint GTK4)")
            .connect_timeout(std::time::Duration::from_secs(20))
            .timeout(std::time::Duration::from_secs(300))
            .build()?;
        Ok(Self { http, auth })
    }

    async fn bearer(&self) -> Result<String> {
        self.auth.get_valid_access_token().await
    }

    fn escape_query(s: &str) -> String {
        s.replace('\\', "\\\\").replace('\'', "\\'")
    }
}

#[async_trait]
impl DriveBackend for GoogleDriveClient {
    async fn list_children(&self, folder_id: &str) -> Result<Vec<DriveFile>> {
        let token = self.bearer().await?;
        let mut all = Vec::new();
        let mut page_token: Option<String> = None;

        loop {
            let query = format!(
                "'{}' in parents and trashed = false",
                Self::escape_query(folder_id)
            );
            let mut req = self
                .http
                .get(format!("{DRIVE_API_BASE}/files"))
                .bearer_auth(&token)
                .query(&[
                    ("q", query.as_str()),
                    ("fields", &format!("nextPageToken,files({FILE_FIELDS})")),
                    ("pageSize", "1000"),
                    ("orderBy", "folder,name"),
                ]);

            if let Some(ref pt) = page_token {
                req = req.query(&[("pageToken", pt.as_str())]);
            }

            let resp = req.send().await.context("Drive list_children request failed")?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                bail!("Drive list_children failed ({status}): {text}");
            }

            let parsed: FileListResponse = resp.json().await?;
            all.extend(parsed.files);
            page_token = parsed.next_page_token;
            if page_token.is_none() {
                break;
            }
        }

        Ok(all)
    }

    async fn find_child_by_name(&self, parent_id: &str, name: &str) -> Result<Option<DriveFile>> {
        let token = self.bearer().await?;
        let query = format!(
            "'{}' in parents and name = '{}' and trashed = false",
            Self::escape_query(parent_id),
            Self::escape_query(name)
        );
        let resp = self
            .http
            .get(format!("{DRIVE_API_BASE}/files"))
            .bearer_auth(&token)
            .query(&[
                ("q", query.as_str()),
                ("fields", &format!("files({FILE_FIELDS})")),
                ("pageSize", "10"),
            ])
            .send()
            .await
            .context("Drive find_child_by_name failed")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Drive find_child_by_name failed ({status}): {text}");
        }

        let parsed: FileListResponse = resp.json().await?;
        Ok(parsed.files.into_iter().next())
    }

    async fn create_folder(&self, parent_id: &str, name: &str) -> Result<DriveFile> {
        let token = self.bearer().await?;
        let body = json!({
            "name": name,
            "mimeType": DRIVE_FOLDER_MIME,
            "parents": [parent_id],
        });
        let resp = self
            .http
            .post(format!("{DRIVE_API_BASE}/files"))
            .bearer_auth(&token)
            .query(&[("fields", FILE_FIELDS)])
            .json(&body)
            .send()
            .await
            .context("Drive create_folder failed")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Drive create_folder failed ({status}): {text}");
        }

        Ok(resp.json().await?)
    }

    async fn get_file_metadata(&self, file_id: &str) -> Result<DriveFile> {
        let token = self.bearer().await?;
        let resp = self
            .http
            .get(format!("{DRIVE_API_BASE}/files/{file_id}"))
            .bearer_auth(&token)
            .query(&[("fields", FILE_FIELDS)])
            .send()
            .await
            .context("Drive get_file_metadata failed")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Drive get_file_metadata failed ({status}): {text}");
        }

        Ok(resp.json().await?)
    }

    async fn delete_file(&self, file_id: &str) -> Result<()> {
        let token = self.bearer().await?;
        let resp = self
            .http
            .delete(format!("{DRIVE_API_BASE}/files/{file_id}"))
            .bearer_auth(&token)
            .send()
            .await
            .context("Drive delete_file failed")?;

        if !resp.status().is_success() && resp.status().as_u16() != 404 {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Drive delete_file failed ({status}): {text}");
        }
        Ok(())
    }

    async fn initiate_resumable_upload(
        &self,
        parent_id: &str,
        name: &str,
        existing_file_id: Option<&str>,
        total_size: u64,
        mime_type: &str,
    ) -> Result<String> {
        let token = self.bearer().await?;

        let (req, metadata) = if let Some(file_id) = existing_file_id {
            let url = format!("{DRIVE_UPLOAD_BASE}/files/{file_id}");
            (
                self.http.patch(url),
                json!({ "name": name }),
            )
        } else {
            let url = format!("{DRIVE_UPLOAD_BASE}/files");
            (
                self.http.post(url),
                json!({
                    "name": name,
                    "parents": [parent_id],
                }),
            )
        };

        let resp = req
            .bearer_auth(&token)
            .query(&[("uploadType", "resumable"), ("fields", FILE_FIELDS)])
            .header("X-Upload-Content-Type", mime_type)
            .header("X-Upload-Content-Length", total_size.to_string())
            .json(&metadata)
            .send()
            .await
            .context("Drive initiate_resumable_upload failed")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Drive initiate_resumable_upload failed ({status}): {text}");
        }

        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow!("Google Drive did not return a resumable upload Location header"))?;

        Ok(location)
    }

    async fn query_upload_status(
        &self,
        resumable_uri: &str,
        total_size: u64,
    ) -> Result<UploadSessionStatus> {
        let resp = self
            .http
            .put(resumable_uri)
            .header("Content-Length", "0")
            .header("Content-Range", format!("bytes */{total_size}"))
            .send()
            .await
            .context("Drive query_upload_status failed")?;

        let code = resp.status().as_u16();
        match code {
            200 | 201 => {
                let file: DriveFile = resp.json().await?;
                Ok(UploadSessionStatus::Completed(file))
            }
            308 => {
                let next_offset = resp
                    .headers()
                    .get("range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_range_end)
                    .map(|end| end + 1)
                    .unwrap_or(0);
                Ok(UploadSessionStatus::Active { next_offset })
            }
            404 | 410 => Ok(UploadSessionStatus::Expired),
            _ => {
                let text = resp.text().await.unwrap_or_default();
                bail!("Unexpected status {code} from resumable upload probe: {text}");
            }
        }
    }

    async fn upload_chunk(
        &self,
        resumable_uri: &str,
        offset: u64,
        total_size: u64,
        chunk: Bytes,
    ) -> Result<UploadChunkOutcome> {
        let len = chunk.len() as u64;
        let mut req = self
            .http
            .put(resumable_uri)
            .header("Content-Length", len.to_string());

        if total_size > 0 && len > 0 {
            let end = offset + len - 1;
            req = req.header(
                "Content-Range",
                format!("bytes {offset}-{end}/{total_size}"),
            );
        }

        let resp = req
            .body(chunk)
            .send()
            .await
            .context("Drive upload_chunk failed")?;

        let code = resp.status().as_u16();
        match code {
            200 | 201 => {
                let file: DriveFile = resp.json().await?;
                Ok(UploadChunkOutcome::Completed(file))
            }
            308 => {
                let next_offset = resp
                    .headers()
                    .get("range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_range_end)
                    .map(|end| end + 1)
                    .unwrap_or(offset + len);
                Ok(UploadChunkOutcome::Continue { next_offset })
            }
            _ => {
                let text = resp.text().await.unwrap_or_default();
                bail!("Drive upload_chunk failed ({code}): {text}");
            }
        }
    }

    async fn download_chunk(
        &self,
        file_id: &str,
        start_offset: u64,
        end_inclusive: u64,
    ) -> Result<Bytes> {
        let token = self.bearer().await?;
        let mut req = self
            .http
            .get(format!("{DRIVE_API_BASE}/files/{file_id}"))
            .bearer_auth(&token)
            .query(&[("alt", "media")]);

        if end_inclusive >= start_offset {
            req = req.header("Range", format!("bytes={start_offset}-{end_inclusive}"));
        }

        let resp = req.send().await.context("Drive download_chunk failed")?;
        let code = resp.status().as_u16();
        if code != 200 && code != 206 {
            let text = resp.text().await.unwrap_or_default();
            bail!("Drive download_chunk failed ({code}): {text}");
        }

        let bytes = resp.bytes().await?;
        Ok(bytes)
    }
}

/// Parses `bytes=0-1048575` -> `Some(1048575)`.
fn parse_range_end(header: &str) -> Option<u64> {
    let stripped = header.strip_prefix("bytes=").unwrap_or(header);
    let (_, end) = stripped.split_once('-')?;
    end.trim().parse::<u64>().ok()
}
