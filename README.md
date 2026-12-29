# MintDrive — Google Drive for Linux

A fast, failsafe, **100% native Linux desktop client for Google Drive**, built with the **fastest native stack**: **Rust** + **native GTK4 / Libadwaita** (zero Electron, zero JVM, zero browser-wrapper bloat — compiles to a single high-performance native binary with minimal RAM and native Linux Mint / Cinnamon integration).

## Why Native Rust + GTK4?

- **Blazing Fast & Low Memory:** Compiled native Rust binary with async multi-threaded I/O (`tokio`), streaming C-speed MD5 hashing, and zero garbage-collection pauses.
- **100% Native Linux Desktop UI:** Built directly on **GTK4 + Libadwaita** with native Cinnamon system tray (`StatusNotifierItem`), native file dialogs, and instant live theme switching (**System Default**, **Light**, **Dark**, and **Powder Sparkle Pink ✨**).

## Key Features

- **Sign in with Google via Default Browser (Vivaldi / Firefox / Chrome):** Uses OAuth 2.0 + PKCE with an ephemeral `127.0.0.1` loopback listener (`xdg-open`), lets you pick your Google account, and saves your credentials permanently in the Linux Mint keyring (GNOME Keyring / Secret Service).
- **Built-In First-Open 2-Minute Setup Tutorial:** Guides you step-by-step with direct one-click browser links to create & import your free Google Cloud Desktop OAuth `client_secret.json` (also reopenable anytime from **Settings**).
- **UFW & AdGuard-cli Friendly:** Requires **zero inbound firewall ports** (loopback `127.0.0.1` callback + standard outbound HTTPS `443` to `accounts.google.com`, `oauth2.googleapis.com`, and `www.googleapis.com`).
- **Versatile, Always-Recursive Transfers:**
  - Upload Folder (recursive with all subfolders)
  - Download Folder (recursive with all subfolders)
  - Upload Selected Files / Download Selected Files
  - Folder Sync (One-Way Local → Drive, One-Way Drive → Local, or Bidirectional)
- **Failsafe Integrity & Recovery:**
  - **SQLite state store** (`~/.local/share/mintdrive/state.db`) persists every job, file offset, and resumable upload URI across crashes, network drops, and pauses.
  - **Uploads:** Google Drive chunked Resumable Upload API + post-upload size & MD5 verification. If a remote file is corrupted, MintDrive automatically deletes the broken remote file and re-uploads cleanly.
  - **Downloads:** Streams to `.mintdrive.part` temp files, supports HTTP `Range` resume on connection drops, verifies size & MD5 checksum, deletes broken `.part` files automatically, and atomically renames only when verified.
- **Real-Time Transfer Monitor & Persistent Detailed Logs:** Live progress bar, speed (MiB/s), ETA, per-file status, plus daily rotating log files in `~/.local/share/mintdrive/logs/`.
- **Background Tray & Master Disconnect Switch:**
  - Toggle **Run in Background** to minimize to Cinnamon's system tray when closed.
  - Flip the **Connected / Offline** switch in the header bar (or tray menu) to completely halt all syncing and network activity until you need it again.

## One-Time Google OAuth Setup (2 Minutes)

MintDrive opens this walkthrough automatically on first launch (with clickable buttons for each step):

1. Open [Google Cloud Console](https://console.cloud.google.com/?utm_source=antigravity) and create (or select) a free project.
2. Enable the **Google Drive API** under **APIs & Services → Library**.
3. Go to **APIs & Services → OAuth consent screen**, choose **External**, set App Name to `MintDrive`, and add your Google email under **Test users**.
4. Go to **APIs & Services → Credentials → Create Credentials → OAuth client ID**, choose **Desktop app**, and download the JSON file (`client_secret_*.json`).
5. Click **Import client_secret.json...** in MintDrive and click **Sign in with Google**.

## Building on Linux Mint 22.2 (or Ubuntu 24.04+)

```bash
sudo apt-get update
sudo apt-get install -y libgtk-4-dev libadwaita-1-dev libsqlite3-dev libssl-dev libdbus-1-dev pkg-config build-essential
git clone https://github.com/kedisavingsco/GoogledriveforLinux.git
cd GoogledriveforLinux
cargo build --release
./target/release/mintdrive
```

## Running Automated Tests

```bash
cargo test
```
