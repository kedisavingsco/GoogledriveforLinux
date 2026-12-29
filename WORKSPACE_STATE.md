# MintDrive — Workspace State Snapshot

**Saved:** 2026-12-28
**Workspace Path:** `/home/antigravity/mintdrive`
**GitHub Repository:** `https://github.com/kedisavingsco/GoogledriveforLinux`
**Target Platform:** Linux Mint 22.2 (Cinnamon, Ubuntu 24.04 base), latest kernel, Vivaldi default browser, UFW + AdGuard-cli active.

## User Requirements & Preferences
- **Stack Chosen:** Rust + GTK4 / Libadwaita (single native binary, lowest RAM, Cinnamon-native).
- **Delivery Preference:** Build & test in workspace first; decide on `.deb` packaging or GitHub repo later.
- **Auth:** "Sign in with Google" button opening default browser (Vivaldi) via `xdg-open` + `127.0.0.1` OAuth 2.0 PKCE loopback, permanent token storage in Linux Mint keyring (`secret-service`) with `0600` fallback.
- **Firewall/DNS:** Must work cleanly with UFW and AdGuard-cli (no inbound ports; outbound HTTPS 443 + loopback only).
- **Transfer Modes:** Always recursive for folders (with all subfolders) — Folder Upload, Folder Download, Selected Files Upload/Download, One-Way Sync (Up/Down), Bidirectional Sync.
- **Failsafe & Integrity:** Real-time transfer state, detailed persistent logs, network drop/restart recovery via size + MD5 checksum, resumable uploads/downloads, automatic deletion of broken remote files (on corrupt upload) and broken `.mintdrive.part` files (on corrupt download), atomic rename on verified download.
- **Controls:** Background system tray toggle (Cinnamon StatusNotifierItem via `ksni`) + Master Connect/Disconnect switch to completely halt syncing/network when not needed; pause/resume with integrity verification.

## Current Project Files
- `Cargo.toml` — Dependencies (GTK 4.14 / Libadwaita 1.5, tokio, reqwest, rusqlite, keyring, ksni, md-5, sha2, walkdir).
- `src/lib.rs`, `src/main.rs` — Crate root and entry point.
- `src/config.rs` — Persistent `AppConfig` (including `onboarding_completed` and `AppTheme`: `System`, `Light`, `Dark`, `PowderSparklePink`), `TransferMode`, `ConflictPolicy`, `SyncProfile`.
- `src/logging.rs` — Daily rotating persistent log files (`~/.local/share/mintdrive/logs/`) + real-time broadcast channel.
- `src/integrity.rs` — Streaming MD5 + size verification, `.mintdrive.part` cleanup, atomic download finalization, conflict-safe naming.
- `src/state.rs` — SQLite WAL state store (`~/.local/share/mintdrive/state.db`) with job/item tracking and crash recovery.
- `src/auth.rs` — Google OAuth 2.0 + PKCE loopback flow (opens Vivaldi), permanent keyring storage, transparent token refresh.
- `src/drive.rs` — `DriveBackend` trait + Google Drive REST API v3 client (resumable uploads, offset probing, HTTP Range downloads, folder ops, delete).
- `src/transfer.rs` — `TransferEngine` with recursive folder upload/download, selected files, 1-way & 2-way sync, MD5 skip/verify, broken-file cleanup, pause/master-disconnect.
- `src/tray.rs` — Cinnamon-compatible system tray (`ksni`).
- `src/ui.rs` — Full GTK4 + Libadwaita 5-tab desktop UI (`Transfers`, `Drive`, `Sync`, `Logs`, `Settings`), interactive **First-Open 2-Minute Google Cloud OAuth Setup Tutorial**, and live **Theme Switcher** (`System Default`, `Light`, `Dark`, `Powder Sparkle Pink ✨`).
- `tests/failsafe_engine_tests.rs` — 9 automated integration tests using a fault-injecting `MockDriveBackend`.
- `README.md` — Setup guide (including 2-minute Google Cloud Desktop OAuth `client_secret.json` setup) & build/test commands.

## Verified Status
- `cargo test`: **9 / 9 passed** (0 warnings).
- `cargo build`: **Succeeded** (0 warnings).
- Headless GUI launch & live screenshots verified across Light, **Dark**, and **Powder Sparkle Pink ✨** themes (0 GTK/Pango/CSS warnings).

## Potential Next Steps When Resumed
1. Build `--release` binary and package as a `.deb` for Linux Mint 22.2 (with `.desktop` launcher).
2. Push to a new GitHub repository for easy installation on the user's Linux Mint machine.
3. Optional enhancements: Google Docs/Sheets/Slides export option, real-time `inotify` folder watcher, bandwidth limiter, or live OAuth testing once user supplies `client_secret.json`.
