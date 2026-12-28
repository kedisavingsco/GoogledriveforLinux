# MintDrive

A native **Rust + GTK4 / Libadwaita** Google Drive client built for **Linux Mint 22.2 (Cinnamon)**.

## Key Features

- **Sign in with Google via Default Browser (Vivaldi):** Uses OAuth 2.0 + PKCE with an ephemeral `127.0.0.1` loopback listener (`xdg-open`), lets you pick your Google account, and saves your credentials permanently in the Linux Mint keyring (GNOME Keyring / Secret Service).
- **UFW & AdGuard-cli Friendly:** Requires **zero inbound firewall ports** (loopback callback only + standard outbound HTTPS 443 to `accounts.google.com`, `oauth2.googleapis.com`, and `www.googleapis.com`).
- **Versatile, Always-Recursive Transfers:**
  - Upload Folder (recursive with all subfolders)
  - Download Folder (recursive with all subfolders)
  - Upload Selected Files / Download Selected Files
  - Folder Sync (One-Way Local → Drive, One-Way Drive → Local, or Bidirectional)
- **Failsafe Integrity & Recovery:**
  - **SQLite state store** (`~/.local/share/mintdrive/state.db`) persists every job, file offset, and resumable upload URI across crashes, network drops, and pauses.
  - **Uploads:** Google Drive chunked Resumable Upload API + post-upload size & MD5 verification. If a remote file is corrupted, MintDrive deletes the broken remote file and re-uploads cleanly.
  - **Downloads:** Writes to `.mintdrive.part` temp files, supports HTTP `Range` resume on connection drops, verifies size & MD5 checksum, deletes broken `.part` files automatically, and atomically renames only when verified.
- **Real-Time Transfer Monitor & Persistent Detailed Logs:** Live progress bar, speed (MiB/s), ETA, per-file status, plus daily rotating log files in `~/.local/share/mintdrive/logs/`.
- **Background Tray & Master Disconnect Switch:**
  - Toggle **Run in Background** to minimize to Cinnamon's system tray when closed.
  - Flip the **Connected / Offline** switch in the header bar (or tray menu) to completely halt all syncing and network activity until you need it again.

## One-Time Google OAuth Setup (2 Minutes)

Because MintDrive is a private open-source desktop app you run locally:

1. Open [Google Cloud Console](https://console.cloud.google.com/) and create (or select) a free project.
2. Enable the **Google Drive API** under **APIs & Services → Library**.
3. Go to **APIs & Services → OAuth consent screen**, choose **External**, fill in an app name (e.g. `MintDrive`), and add your Google email under **Test users**.
4. Go to **APIs & Services → Credentials → Create Credentials → OAuth client ID**, choose **Desktop app**, and download the JSON file (`client_secret_*.json`).
5. Launch MintDrive, go to **Settings → Import client_secret.json...**, select the file, and click **Sign in with Google** (opens Vivaldi).

## Building on Linux Mint 22.2

```bash
sudo apt-get install -y libgtk-4-dev libadwaita-1-dev libsqlite3-dev libssl-dev libdbus-1-dev pkg-config build-essential
cargo build --release
./target/release/mintdrive
```

## Running Tests

```bash
cargo test
```
