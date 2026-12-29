# MintDrive — Workspace State Snapshot

**Saved:** 2026-12-29
**Version:** `0.2.0`
**Workspace Path:** `/home/antigravity/mintdrive`
**GitHub Repository:** `https://github.com/kedisavingsco/GoogledriveforLinux` (PUBLIC, 17 SEO topics)
**Target Platform:** Linux Mint 22.2 (Cinnamon, Ubuntu 24.04 base), latest kernel, Vivaldi default browser, UFW + AdGuard-cli active.

## User Requirements & Preferences
- **Stack Chosen:** Rust + GTK4 / Libadwaita (single native binary, lowest RAM, Cinnamon-native).
- **Backward Compatibility:** Every update MUST preserve `~/.config/mintdrive/` (`client_secret.json`, `config.json`, `tokens.json`), Linux Mint GNOME Keyring credentials, and `~/.local/share/mintdrive/` (`state.db`, `logs/`) so Vivaldi auth keeps working seamlessly.
- **Auth:** "Sign in with Google" button opening default browser (Vivaldi) via `xdg-open` + `127.0.0.1` OAuth 2.0 PKCE loopback, permanent token storage in Linux Mint keyring (`secret-service`) with `0600` fallback + baked-in first-open 2-minute setup tutorial.
- **Firewall/DNS:** Must work cleanly with UFW and AdGuard-cli (no inbound ports; outbound HTTPS 443 + loopback only).
- **Transfer Modes:** Always recursive for folders (with all subfolders) — Multi-Folder Upload, Multi-Folder & Mixed File+Folder Download, Selected Files Upload/Download, One-Way Sync (Up/Down), Bidirectional Sync.
- **Date Filter:** Optional pre-transfer modal dialog (`gtk4::Calendar` + `Modified` / `CreatedOrModified` basis) to ignore files older than a chosen date when uploading or syncing (toggleable in Settings).
- **Themes:** System Default, Light, Dark, and **Powder Sparkle Pink ✨** (instant live switching).
- **Desktop Integration & Updates:** Custom SVG logo (`assets/mintdrive.svg`), Cinnamon Start Menu `.desktop` entry (`assets/mintdrive.desktop`), and idempotent `install.sh` supporting both fresh installs and incremental updates via one-liner.

## Current Project Files
- `Cargo.toml` — `mintdrive v0.2.0` (GTK 4.14 / Libadwaita 1.5, tokio, reqwest, rusqlite, keyring, ksni, md-5, sha2, walkdir).
- `install.sh` — Idempotent installer & incremental updater (`~/.local/bin/mintdrive`, icon, `.desktop` launcher; preserves all user data).
- `assets/mintdrive.svg`, `assets/mintdrive.desktop` — Custom vector logo and FreeDesktop Start Menu launcher.
- `src/config.rs` — Persistent `AppConfig` (`onboarding_completed`, `AppTheme`, `prompt_date_filter`), `DateFilter`, `DateFilterBasis`, `TransferMode`, `ConflictPolicy`, `SyncProfile`.
- `src/logging.rs` — Daily rotating persistent log files (`~/.local/share/mintdrive/logs/`) + real-time broadcast channel.
- `src/integrity.rs` — Streaming MD5 + size verification, `.mintdrive.part` cleanup, atomic download finalization, conflict-safe naming.
- `src/state.rs` — SQLite WAL state store (`~/.local/share/mintdrive/state.db`) with job/item tracking and crash recovery.
- `src/auth.rs` — Google OAuth 2.0 + PKCE loopback flow (opens Vivaldi), permanent keyring storage, transparent token refresh.
- `src/drive.rs` — `DriveBackend` trait + Google Drive REST API v3 client (resumable uploads, offset probing, HTTP Range downloads, folder ops, delete).
- `src/transfer.rs` — `TransferEngine` with multi-folder recursive upload, mixed file+folder recursive download, date-filtered uploads/syncs, MD5 skip/verify, broken-file cleanup, pause/master-disconnect.
- `src/tray.rs` — Cinnamon-compatible system tray (`ksni`).
- `src/ui.rs` — Full GTK4 + Libadwaita 5-tab UI (`Transfers`, `Drive`, `Sync`, `Logs`, `Settings`), first-open 2-minute OAuth tutorial, optional Date Filter calendar dialog, folder checkboxes in Drive Browser, and live Theme Switcher.
- `tests/failsafe_engine_tests.rs` — 12 automated integration tests (including multi-folder upload/download, date filtering, and v0.1.0 config backward compatibility).
- `docs/screenshots/` — Live screenshots (Dark Theme, Powder Sparkle Pink ✨ Theme, First-Open Tutorial).
- `README.md`, `LICENSE` — SEO-friendly documentation with one-line install/update command, screenshots, and MIT license.

## Verified Status
- `cargo test`: **12 / 12 passed** (0 warnings).
- `cargo build`: **Succeeded** (0 warnings).
- `bash -n install.sh`: **Passed**.
- Headless GUI launch (`HEADLESS_V02_GUI_OK`): **Passed** (0 GTK/Pango/CSS warnings).
