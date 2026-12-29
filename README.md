# MintDrive — Native Google Drive Client for Linux (Rust + GTK4)

[![Built with Rust](https://img.shields.io/badge/Built%20with-Rust-orange?logo=rust)](https://www.rust-lang.org/)
[![UI GTK4 + Libadwaita](https://img.shields.io/badge/UI-GTK4%20%2F%20Libadwaita-4a86cf?logo=gnome)](https://gtk.org/)
[![Platform Linux Mint / Ubuntu](https://img.shields.io/badge/Linux-Mint%2022.2%20%7C%20Ubuntu%2024.04%2B-87cf3e?logo=linuxmint)](https://linuxmint.com/)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

**MintDrive** is an open-source, **100% native Google Drive desktop app for Linux** (built and tested for **Linux Mint 22.2 Cinnamon** and **Ubuntu 24.04+**). Written in **Rust** with **native GTK4 / Libadwaita**, it compiles to a single ultra-fast native binary with minimal RAM usage, zero Electron/browser-wrapper bloat, and failsafe MD5-verified file transfers.

---

## Screenshots

### Dark Theme — Real-Time Transfer Dashboard
![MintDrive Google Drive for Linux Dark Theme Transfers Dashboard](docs/screenshots/dark-transfers.png)

### Powder Sparkle Pink Theme ✨ — Built-In 2-Minute Google OAuth Setup Tutorial & Settings
| First-Open Setup Tutorial | Appearance & Settings |
| :---: | :---: |
| ![MintDrive First-Open Google OAuth Setup Tutorial](docs/screenshots/pink-setup-tutorial.png) | ![MintDrive Powder Sparkle Pink Theme Settings](docs/screenshots/pink-settings.png) |

---

## Why MintDrive? (Native Speed & Reliability)

- **Written in Native, Fastest Languages:** Powered by **Rust** (`tokio` async multi-threaded I/O) and **native GTK4 / Libadwaita** — no Electron, no JVM, no WebView memory overhead.
- **Failsafe Resumable Transfers & MD5 Integrity Checks:**
  - **Uploads:** Uses Google Drive's chunked **Resumable Upload API**. If your internet drops or your PC restarts, MintDrive probes the exact committed byte offset and resumes cleanly. After upload, it verifies size & `md5Checksum` — if a remote file is corrupted, it **deletes the broken remote file and re-uploads automatically**.
  - **Downloads:** Writes to temporary `.mintdrive.part` files, supports HTTP `Range` resume, verifies size & MD5 checksum, automatically cleans up oversized or corrupted `.part` files, and **atomically renames** only when verified.
  - **SQLite Crash Recovery:** Every transfer job, offset, and resumable upload URI is persisted in `~/.local/share/mintdrive/state.db` (WAL mode).
- **Versatile Modes (Always Recursive for Folders):**
  - Upload Folder only (recursive with all subfolders)
  - Download Folder only (recursive with all subfolders)
  - Upload or Download Selected Files only
  - One-Way Folder Sync (`Local → Drive` or `Drive → Local`)
  - Bidirectional Folder Sync (with configurable conflict policy)
- **Sign in with Google via Default Browser (Vivaldi, Firefox, Chrome):**
  - Standard OAuth 2.0 + PKCE over local loopback (`127.0.0.1`), letting you pick your Google account and storing refresh tokens permanently in the Linux system keyring (GNOME Keyring / Secret Service).
  - **Firewall & DNS Friendly (UFW + AdGuard-cli):** Requires **zero inbound firewall ports** — only local loopback + standard outbound HTTPS (`443`).
- **Background System Tray & Master Disconnect Switch:**
  - Minimize to Cinnamon's system tray (`StatusNotifierItem`) to run silently in the background.
  - Flip the **Connected / Offline** master switch in the header bar or tray menu to completely stop all syncing and network activity whenever you want.
- **Real-Time Monitor & Persistent Detailed Logs:** Live progress bar, transfer speed (MiB/s), ETA, per-file status, plus daily rotating log files in `~/.local/share/mintdrive/logs/`.
- **Instant Live Themes:** Switch between **System Default**, **Light**, **Dark**, and **Powder Sparkle Pink ✨** with zero restart.

---

## Quick Start & Installation (Linux Mint 22.2 / Ubuntu 24.04+)

### 1. Install System Dependencies

```bash
sudo apt-get update
sudo apt-get install -y libgtk-4-dev libadwaita-1-dev libsqlite3-dev libssl-dev libdbus-1-dev pkg-config build-essential
```

### 2. Install Rust (if not already installed)

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

### 3. Clone, Build & Run

```bash
git clone https://github.com/kedisavingsco/GoogledriveforLinux.git
cd GoogledriveforLinux
cargo build --release
./target/release/mintdrive
```

---

## One-Time Google OAuth Setup (2 Minutes)

On first launch, MintDrive opens an interactive **2-Minute Setup Tutorial** with direct one-click browser buttons for each step:

1. Open [Google Cloud Console](https://console.cloud.google.com/?utm_source=antigravity) and create (or select) a free project (no billing required).
2. Enable the **Google Drive API** under **APIs & Services → Library**.
3. Go to **APIs & Services → OAuth consent screen**, choose **External**, name it `MintDrive`, and add your Google email under **Test users**.
4. Go to **APIs & Services → Credentials → Create Credentials → OAuth client ID**, choose **Desktop app**, and download the JSON file (`client_secret_*.json`).
5. Click **Import client_secret.json...** inside MintDrive, then click **Sign in with Google** (opens your default browser, e.g. Vivaldi).

---

## Running Automated Tests

MintDrive includes an automated integration test suite using a fault-injecting Drive backend to verify recursive transfers, MD5 deduplication, mid-transfer network drops, corrupt upload/download cleanup, master disconnect, bidirectional sync, and SQLite crash recovery:

```bash
cargo test
```

---

## FAQ

**Does MintDrive work with UFW firewall and AdGuard-cli?**
Yes. OAuth sign-in uses an ephemeral loopback port on `127.0.0.1` (no inbound UFW rules needed) and all Drive traffic uses standard outbound HTTPS (`443`) to `accounts.google.com`, `oauth2.googleapis.com`, and `www.googleapis.com`.

**Does it send my files or tokens to any third-party server?**
No. MintDrive connects directly from your Linux machine to Google's official Drive API using your own Google Cloud Desktop OAuth credentials. Tokens are stored locally in your Linux keyring.

**Which Linux distributions are supported?**
Built and tested on **Linux Mint 22.2 (Cinnamon)** and **Ubuntu 24.04 LTS**, and compatible with any Linux distribution providing GTK 4.12+ and Libadwaita 1.5+ (Fedora, Arch, Pop!\_OS, Debian, etc.).
