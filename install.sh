#!/usr/bin/env bash
set -euo pipefail

# ==============================================================================
# MintDrive — Frictionless Installer & Incremental Updater for Linux Mint / Ubuntu
#
# - Safe to re-run anytime to update to the latest version!
# - NEVER touches your saved Google OAuth client_secret.json, keyring tokens,
#   config.json, SQLite state.db, or logs.
# - Installs binary to ~/.local/bin/mintdrive, SVG logo, and Start Menu entry.
# ==============================================================================

REPO_URL="https://github.com/kedisavingsco/GoogledriveforLinux.git"
DEFAULT_SRC_DIR="${HOME}/.local/share/mintdrive-src"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"

echo "============================================================"
echo "  MintDrive Installer & Updater (Native Rust + GTK4)"
echo "============================================================"

# 1. Install system dependencies only if missing
REQUIRED_PKGS=(
    curl
    git
    libgtk-4-dev
    libadwaita-1-dev
    libsqlite3-dev
    libssl-dev
    libdbus-1-dev
    pkg-config
    build-essential
)

MISSING_PKGS=()
for pkg in "${REQUIRED_PKGS[@]}"; do
    if ! dpkg -s "$pkg" >/dev/null 2>&1; then
        MISSING_PKGS+=("$pkg")
    fi
done

if [ "${#MISSING_PKGS[@]}" -gt 0 ]; then
    echo "-> Installing missing system packages: ${MISSING_PKGS[*]}"
    sudo apt-get update
    sudo apt-get install -y "${MISSING_PKGS[@]}"
else
    echo "-> All required system packages are already installed."
fi

# 2. Ensure Rust / Cargo is installed
if [ -f "${HOME}/.cargo/env" ]; then
    # shellcheck disable=SC1091
    source "${HOME}/.cargo/env"
fi

if ! command -v cargo >/dev/null 2>&1; then
    echo "-> Installing Rust toolchain via rustup..."
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
    # shellcheck disable=SC1091
    source "${HOME}/.cargo/env"
else
    echo "-> Rust/Cargo detected: $(cargo --version)"
fi

# 3. Determine source directory (update in-place if run inside an existing clone)
if [ -f "./Cargo.toml" ] && grep -q 'name = "mintdrive"' "./Cargo.toml" 2>/dev/null; then
    SRC_DIR="$(pwd)"
    echo "-> Updating existing MintDrive repository at: ${SRC_DIR}"
    git pull --ff-only origin main || echo "   (Note: local branch not fast-forwarded; building current working tree)"
elif [ -d "${DEFAULT_SRC_DIR}/.git" ]; then
    SRC_DIR="${DEFAULT_SRC_DIR}"
    echo "-> Pulling latest MintDrive updates into: ${SRC_DIR}"
    git -C "${SRC_DIR}" fetch origin main
    git -C "${SRC_DIR}" checkout main
    git -C "${SRC_DIR}" pull --ff-only origin main
else
    SRC_DIR="${DEFAULT_SRC_DIR}"
    echo "-> Cloning MintDrive into: ${SRC_DIR}"
    mkdir -p "$(dirname "${SRC_DIR}")"
    git clone "${REPO_URL}" "${SRC_DIR}"
fi

# 4. Build optimized release binary
echo "-> Compiling native release binary (cargo build --release)..."
(cd "${SRC_DIR}" && cargo build --release)

# 5. Install binary, SVG icon, and Start Menu .desktop entry
mkdir -p "${BIN_DIR}" "${APP_DIR}" "${ICON_DIR}"

install -m 755 "${SRC_DIR}/target/release/mintdrive" "${BIN_DIR}/mintdrive"
install -m 644 "${SRC_DIR}/assets/mintdrive.svg" "${ICON_DIR}/mintdrive.svg"

sed "s|^Exec=.*|Exec=${BIN_DIR}/mintdrive|" "${SRC_DIR}/assets/mintdrive.desktop" \
    > "${APP_DIR}/mintdrive.desktop"
chmod 644 "${APP_DIR}/mintdrive.desktop"

# Refresh Cinnamon / FreeDesktop caches if available
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "${APP_DIR}" 2>/dev/null || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "${HOME}/.local/share/icons/hicolor" 2>/dev/null || true
fi

# Ensure ~/.local/bin is on PATH for future shells
if [[ ":${PATH}:" != *":${BIN_DIR}:"* ]]; then
    if [ -f "${HOME}/.bashrc" ] && ! grep -q 'HOME/.local/bin' "${HOME}/.bashrc"; then
        echo 'export PATH="$HOME/.local/bin:$PATH"' >> "${HOME}/.bashrc"
    fi
fi

VERSION="$(grep -m1 '^version' "${SRC_DIR}/Cargo.toml" | cut -d'"' -f2)"
COMMIT="$(git -C "${SRC_DIR}" rev-parse --short HEAD 2>/dev/null || echo 'local')"

echo ""
echo "============================================================"
echo "  MintDrive v${VERSION} (${COMMIT}) installed successfully!"
echo "============================================================"
echo "  Binary:     ${BIN_DIR}/mintdrive"
echo "  Start Menu: Applications -> Internet -> MintDrive"
echo "  Icon:       ${ICON_DIR}/mintdrive.svg"
echo "  User Data:  Preserved untouched (~/.config/mintdrive/ & keyring)"
echo ""
echo "  Launch now from your Start Menu, or run: ${BIN_DIR}/mintdrive"
echo "  To update later, simply re-run this script!"
echo "============================================================"
