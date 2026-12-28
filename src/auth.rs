use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use url::Url;

use crate::config::AppConfig;
use crate::logging::AppLogger;

const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
const DRIVE_SCOPES: &str =
    "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile";

const KEYRING_SERVICE: &str = "com.mintdrive.google-oauth";
const KEYRING_USER: &str = "default-account";

/// Google Cloud Console Desktop OAuth client_secret.json format.
#[derive(Debug, Clone, Deserialize)]
struct GoogleClientSecretFile {
    installed: Option<OAuthClientCredentials>,
    web: Option<OAuthClientCredentials>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthClientCredentials {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: DateTime<Utc>,
    pub account_email: String,
    pub account_name: Option<String>,
}

impl StoredTokens {
    pub fn is_expired_or_near(&self) -> bool {
        Utc::now() + Duration::seconds(120) >= self.expires_at
    }
}

#[derive(Debug, Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    expires_in: i64,
    refresh_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UserInfoResponse {
    email: String,
    name: Option<String>,
}

/// Manages Google OAuth 2.0 login (via default browser such as Vivaldi on Linux),
/// permanent credential storage (Linux Mint GNOME Keyring + 0600 fallback), and auto-refresh.
#[derive(Clone)]
pub struct AuthManager {
    http: reqwest::Client,
    tokens: Arc<Mutex<Option<StoredTokens>>>,
    client_creds: Arc<Mutex<Option<OAuthClientCredentials>>>,
    fallback_token_path: PathBuf,
    logger: AppLogger,
}

impl AuthManager {
    pub fn new(logger: AppLogger) -> Result<Self> {
        let fallback_token_path = AppConfig::config_dir()?.join("tokens.json");
        let http = reqwest::Client::builder()
            .user_agent("MintDrive/0.1 (Linux Mint GTK4)")
            .build()?;

        let mgr = Self {
            http,
            tokens: Arc::new(Mutex::new(None)),
            client_creds: Arc::new(Mutex::new(None)),
            fallback_token_path,
            logger,
        };

        Ok(mgr)
    }

    /// Loads OAuth client credentials (`client_secret.json`) and any previously saved tokens.
    pub async fn initialize(&self, client_secret_path: Option<&Path>) -> Result<Option<StoredTokens>> {
        if let Some(path) = client_secret_path {
            if path.exists() {
                if let Err(e) = self.load_client_secret_file(path).await {
                    self.logger.warn("Auth", format!("Could not load client_secret.json: {e}"));
                }
            }
        } else if let Ok(default_path) = AppConfig::default_client_secret_path() {
            if default_path.exists() {
                let _ = self.load_client_secret_file(&default_path).await;
            }
        }

        if let Some(saved) = self.load_persisted_tokens()? {
            self.logger.info(
                "Auth",
                format!("Restored saved Google account session: {}", saved.account_email),
            );
            *self.tokens.lock().await = Some(saved.clone());
            return Ok(Some(saved));
        }

        Ok(None)
    }

    /// Imports and validates a Google Cloud OAuth Desktop `client_secret.json` file,
    /// copying it securely (mode 0600) into `~/.config/mintdrive/client_secret.json`.
    pub async fn import_client_secret_file(&self, source_path: &Path) -> Result<PathBuf> {
        let raw = fs::read_to_string(source_path)
            .with_context(|| format!("Failed to read {}", source_path.display()))?;
        let creds = Self::parse_client_secret_json(&raw)?;
        let dest = AppConfig::default_client_secret_path()?;
        fs::write(&dest, &raw)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o600));
        }
        *self.client_creds.lock().await = Some(creds);
        self.logger.info(
            "Auth",
            format!("Imported Google OAuth client configuration to {}", dest.display()),
        );
        Ok(dest)
    }

    pub async fn load_client_secret_file(&self, path: &Path) -> Result<()> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        let creds = Self::parse_client_secret_json(&raw)?;
        *self.client_creds.lock().await = Some(creds);
        Ok(())
    }

    pub fn parse_client_secret_json(raw: &str) -> Result<OAuthClientCredentials> {
        let parsed: GoogleClientSecretFile = serde_json::from_str(raw)
            .context("Invalid client_secret.json — expected Google Cloud OAuth Desktop credentials JSON")?;
        if let Some(installed) = parsed.installed {
            return Ok(installed);
        }
        if let Some(web) = parsed.web {
            return Ok(web);
        }
        bail!("client_secret.json does not contain an 'installed' or 'web' OAuth client object");
    }

    pub async fn has_client_credentials(&self) -> bool {
        self.client_creds.lock().await.is_some()
    }

    pub async fn current_account(&self) -> Option<StoredTokens> {
        self.tokens.lock().await.clone()
    }

    /// Launches the interactive "Sign in with Google" OAuth 2.0 + PKCE flow.
    /// Binds a temporary local loopback listener on `127.0.0.1:<random_port>` (UFW & AdGuard-cli safe)
    /// and opens the user's default browser (e.g. Vivaldi on Linux Mint) via `xdg-open`.
    pub async fn sign_in_with_browser(&self) -> Result<StoredTokens> {
        let creds = self
            .client_creds
            .lock()
            .await
            .clone()
            .ok_or_else(|| {
                anyhow!(
                    "No Google OAuth client_secret.json configured. Open Settings to import your Google Cloud Desktop OAuth JSON first."
                )
            })?;

        // Bind ephemeral loopback port (127.0.0.1:0) — no inbound UFW rule required.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("Failed to bind local OAuth loopback callback server on 127.0.0.1")?;
        let port = listener.local_addr()?.port();
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");

        // PKCE S256 verifier + challenge and CSRF state
        let code_verifier = Self::random_urlsafe(48);
        let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));
        let expected_state = Self::random_urlsafe(24);

        let mut auth_url = Url::parse(GOOGLE_AUTH_URL)?;
        auth_url
            .query_pairs_mut()
            .append_pair("client_id", &creds.client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", DRIVE_SCOPES)
            .append_pair("access_type", "offline")
            .append_pair("prompt", "select_account consent")
            .append_pair("code_challenge", &code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &expected_state);

        self.logger.info(
            "Auth",
            format!("Opening default browser (Vivaldi/xdg-open) for Google Sign-In on loopback port {port}..."),
        );

        open::that(auth_url.as_str())
            .context("Failed to open default browser for Google Sign-In")?;

        // Wait up to 3 minutes for the browser OAuth callback
        let auth_code = tokio::time::timeout(
            std::time::Duration::from_secs(180),
            Self::wait_for_oauth_callback(listener, &expected_state),
        )
        .await
        .context("Timed out waiting for Google Sign-In callback in browser")??;

        self.logger.info("Auth", "Received authorization code; exchanging for permanent tokens...");

        let resp = self
            .http
            .post(GOOGLE_TOKEN_URL)
            .form(&[
                ("code", auth_code.as_str()),
                ("client_id", creds.client_id.as_str()),
                ("client_secret", creds.client_secret.as_str()),
                ("redirect_uri", redirect_uri.as_str()),
                ("grant_type", "authorization_code"),
                ("code_verifier", code_verifier.as_str()),
            ])
            .send()
            .await
            .context("Failed to contact Google OAuth token endpoint")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Google token exchange failed ({status}): {body}");
        }

        let token_resp: TokenEndpointResponse = resp.json().await?;
        let refresh_token = token_resp
            .refresh_token
            .ok_or_else(|| anyhow!("Google did not return a refresh_token; please retry with consent"))?;

        // Fetch account email & name
        let userinfo: UserInfoResponse = self
            .http
            .get(GOOGLE_USERINFO_URL)
            .bearer_auth(&token_resp.access_token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let stored = StoredTokens {
            access_token: token_resp.access_token,
            refresh_token,
            expires_at: Utc::now() + Duration::seconds(token_resp.expires_in),
            account_email: userinfo.email.clone(),
            account_name: userinfo.name,
        };

        self.persist_tokens(&stored)?;
        *self.tokens.lock().await = Some(stored.clone());
        self.logger.info(
            "Auth",
            format!("Signed in permanently as {} (credentials saved securely)", stored.account_email),
        );

        Ok(stored)
    }

    /// Returns a valid OAuth2 access token, automatically refreshing it via the saved refresh_token if needed.
    pub async fn get_valid_access_token(&self) -> Result<String> {
        let current = self.tokens.lock().await.clone();
        let Some(mut tokens) = current else {
            bail!("Not signed in to Google Drive. Click 'Sign in with Google' first.");
        };

        if !tokens.is_expired_or_near() {
            return Ok(tokens.access_token);
        }

        let creds = self
            .client_creds
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow!("Missing Google OAuth client credentials for token refresh"))?;

        self.logger.info("Auth", "Refreshing Google OAuth access token...");

        let resp = self
            .http
            .post(GOOGLE_TOKEN_URL)
            .form(&[
                ("client_id", creds.client_id.as_str()),
                ("client_secret", creds.client_secret.as_str()),
                ("refresh_token", tokens.refresh_token.as_str()),
                ("grant_type", "refresh_token"),
            ])
            .send()
            .await
            .context("Failed to refresh Google access token")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Token refresh failed ({status}): {body}");
        }

        let refreshed: TokenEndpointResponse = resp.json().await?;
        tokens.access_token = refreshed.access_token;
        tokens.expires_at = Utc::now() + Duration::seconds(refreshed.expires_in);
        if let Some(new_rt) = refreshed.refresh_token {
            tokens.refresh_token = new_rt;
        }

        self.persist_tokens(&tokens)?;
        *self.tokens.lock().await = Some(tokens.clone());
        Ok(tokens.access_token)
    }

    /// Signs out and removes saved credentials from both the Linux Mint keyring and fallback file.
    pub async fn sign_out(&self) -> Result<()> {
        *self.tokens.lock().await = None;
        if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER) {
            let _ = entry.delete_credential();
        }
        if self.fallback_token_path.exists() {
            let _ = fs::remove_file(&self.fallback_token_path);
        }
        self.logger.info("Auth", "Signed out and removed saved Google Drive credentials.");
        Ok(())
    }

    fn persist_tokens(&self, tokens: &StoredTokens) -> Result<()> {
        let json = serde_json::to_string(tokens)?;
        // Try Linux Mint system keyring (GNOME Keyring / Secret Service) first
        if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER) {
            if entry.set_password(&json).is_ok() {
                // Remove fallback file if keyring succeeded
                let _ = fs::remove_file(&self.fallback_token_path);
                return Ok(());
            }
        }
        // Fallback to 0600-protected local file if keyring daemon is unavailable
        if let Some(parent) = self.fallback_token_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&self.fallback_token_path, &json)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.fallback_token_path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    fn load_persisted_tokens(&self) -> Result<Option<StoredTokens>> {
        if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER) {
            if let Ok(secret) = entry.get_password() {
                if let Ok(parsed) = serde_json::from_str::<StoredTokens>(&secret) {
                    return Ok(Some(parsed));
                }
            }
        }
        if self.fallback_token_path.exists() {
            let raw = fs::read_to_string(&self.fallback_token_path)?;
            if let Ok(parsed) = serde_json::from_str::<StoredTokens>(&raw) {
                return Ok(Some(parsed));
            }
        }
        Ok(None)
    }

    async fn wait_for_oauth_callback(
        listener: TcpListener,
        expected_state: &str,
    ) -> Result<String> {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut buf = [0u8; 4096];
            let n = socket.read(&mut buf).await?;
            if n == 0 {
                continue;
            }
            let req_text = String::from_utf8_lossy(&buf[..n]);
            let first_line = req_text.lines().next().unwrap_or("");
            let path = first_line.split_whitespace().nth(1).unwrap_or("/");

            if !path.starts_with("/callback") {
                let _ = socket
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                    .await;
                continue;
            }

            let full_url = Url::parse(&format!("http://127.0.0.1{path}"))?;
            let mut code = None;
            let mut state = None;
            let mut err = None;

            for (k, v) in full_url.query_pairs() {
                match k.as_ref() {
                    "code" => code = Some(v.into_owned()),
                    "state" => state = Some(v.into_owned()),
                    "error" => err = Some(v.into_owned()),
                    _ => {}
                }
            }

            if let Some(e) = err {
                let html = format!(
                    "<html><body style='font-family:sans-serif;padding:40px'><h2>Sign-In Cancelled</h2><p>Google returned: {e}</p><p>You can close this tab.</p></body></html>"
                );
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                bail!("Google OAuth error: {e}");
            }

            if state.as_deref() != Some(expected_state) {
                let html = "<html><body style='font-family:sans-serif;padding:40px'><h2>Security Verification Failed</h2><p>OAuth state mismatch. Please retry from MintDrive.</p></body></html>";
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                bail!("OAuth state mismatch");
            }

            if let Some(c) = code {
                let html = "<html><body style='font-family:sans-serif;padding:40px;background:#1e1e2e;color:#cdd6f4'><h2>&#10004; MintDrive Connected!</h2><p>Your Google account is now permanently linked. You may close this Vivaldi tab and return to MintDrive.</p></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                return Ok(c);
            }
        }
    }

    fn random_urlsafe(num_bytes: usize) -> String {
        let mut bytes = vec![0u8; num_bytes];
        rand::thread_rng().fill_bytes(&mut bytes);
        URL_SAFE_NO_PAD.encode(bytes)
    }
}
