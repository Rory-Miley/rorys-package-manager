#!/usr/bin/env bash
set -euo pipefail

# Rory's Package Manager (rpm) — Web & Local Installer
# Supports execution via curl or local repo checkout:
#   /bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Rory-Miley/rorys-package-manager/master/install.sh)"
#   curl -fsSL https://raw.githubusercontent.com/Rory-Miley/rorys-package-manager/master/install.sh | bash

REPO_OWNER="Rory-Miley"
REPO_NAME="rorys-package-manager"
REPO_URL="https://github.com/${REPO_OWNER}/${REPO_NAME}"
RELEASE_TAR_NAME="rpm-arm64-macos.tar.gz"
RELEASE_SHA_NAME="${RELEASE_TAR_NAME}.sha256"
RELEASE_TAR_URL="${REPO_URL}/releases/latest/download/${RELEASE_TAR_NAME}"
RELEASE_SHA_URL="${REPO_URL}/releases/latest/download/${RELEASE_SHA_NAME}"
SOURCE_TAR_URL="${REPO_URL}/archive/refs/heads/master.tar.gz"

INSTALL_DIR="/opt/rpm/bin"
SBIN_DIR="/opt/rpm/sbin"
PATHS_FILE="/etc/paths.d/rpm"

TMP_DIR=""
cleanup() {
    if [ -n "${TMP_DIR:-}" ] && [ -d "$TMP_DIR" ]; then
        rm -rf "$TMP_DIR"
    fi
}
trap cleanup EXIT

ensure_tmp_dir() {
    if [ -z "$TMP_DIR" ]; then
        TMP_DIR="$(mktemp -d)"
    fi
}

tty_read() {
    local prompt="$1"
    local varname="$2"
    if [ -t 0 ]; then
        read -r -p "$prompt" "$varname"
    elif [ -r /dev/tty ]; then
        read -r -p "$prompt" "$varname" </dev/tty
    else
        echo -e "\033[31mError:\033[0m Interactive input required, but no TTY is available." >&2
        exit 1
    fi
}

run_sudo() {
    if [ ! -t 0 ] && [ -r /dev/tty ]; then
        sudo "$@" </dev/tty
    else
        sudo "$@"
    fi
}

# Verify macOS
if [ "$(uname -s)" != "Darwin" ]; then
    echo -e "\033[31mError:\033[0m Rory's Package Manager (rpm) supports macOS only." >&2
    exit 1
fi

ARCH="$(uname -m)"
MACOS_VER="$(sw_vers -productVersion 2>/dev/null || echo "0")"
MACOS_MAJOR="${MACOS_VER%%.*}"

# Determine the real user and home directory (even if invoked with sudo)
if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ]; then
    REAL_USER="$SUDO_USER"
    USER_HOME="$(eval echo "~$SUDO_USER")"
else
    REAL_USER="$(whoami)"
    USER_HOME="$HOME"
fi

USER_RPM_DIR="$USER_HOME/.rpm"
USER_RECIPES_DIR="$USER_RPM_DIR/recipes"
CACHE_DIR="$USER_HOME/Library/Caches/rpm/staging"

echo -e "\033[1;34m==>\033[0m \033[1mRory's Package Manager (rpm) Installer\033[0m"
echo -e "    Detected: macOS ${MACOS_VER} (${ARCH})"
echo ""

INSTALL_MODE=""
if [ "$ARCH" = "arm64" ] && [ "${MACOS_MAJOR:-0}" -ge 12 ]; then
    echo "Select installation method:"
    echo "  [1] Download pre-compiled binary (Apple Silicon / ARM64 — no Rust required)"
    echo "  [2] Compile from scratch (requires Rust / cargo)"
    echo ""
    tty_read "Choose [1/2] (default: 1): " choice
    case "${choice:-1}" in
        1|"") INSTALL_MODE="binary" ;;
        2)    INSTALL_MODE="source" ;;
        *)
            echo -e "\033[31mInvalid selection '${choice}'. Aborting.\033[0m" >&2
            exit 1
            ;;
    esac
else
    echo -e "\033[33mNotice:\033[0m Pre-compiled binaries are available for Apple Silicon (arm64, macOS 12+) only."
    echo "        Proceeding with compiling from scratch."
    echo ""
    INSTALL_MODE="source"
fi

BIN_TO_INSTALL=""
RECIPES_SRC=""

download_source_tarball() {
    ensure_tmp_dir
    local src_tar="$TMP_DIR/rpm-source.tar.gz"
    local src_extract="$TMP_DIR/src-tree"
    mkdir -p "$src_extract"

    echo -e "\033[1;34m==>\033[0m \033[1mDownloading repository source from GitHub...\033[0m"
    curl -fsSL "$SOURCE_TAR_URL" -o "$src_tar"
    tar -xzf "$src_tar" -C "$src_extract"

    local top_dir
    top_dir="$(find "$src_extract" -mindepth 1 -maxdepth 1 -type d | head -n 1)"
    if [ -z "$top_dir" ] || [ ! -d "$top_dir" ]; then
        echo -e "\033[31mError:\033[0m Failed to locate extracted repository directory." >&2
        exit 1
    fi
    echo "$top_dir"
}

compile_from_source() {
    local cargo_bin=""
    if command -v cargo >/dev/null 2>&1; then
        cargo_bin="$(command -v cargo)"
    elif [ -x "$USER_HOME/.cargo/bin/cargo" ]; then
        cargo_bin="$USER_HOME/.cargo/bin/cargo"
        export PATH="$USER_HOME/.cargo/bin:$PATH"
    else
        echo -e "\033[31mError:\033[0m Rust toolchain ('cargo') is not installed." >&2
        echo "Install Rust first, then re-run this installer:" >&2
        echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh" >&2
        exit 1
    fi

    local work_dir=""
    if [ -f "Cargo.toml" ] && [ -d "src" ]; then
        work_dir="$(pwd)"
        echo -e "\033[1;34m==>\033[0m \033[1mBuilding rpm from local repository checkout...\033[0m"
    else
        echo ""
        echo "Source archive URL: ${SOURCE_TAR_URL}"
        tty_read "Download repository source, compile with cargo, and install? [Y/n] " confirm
        case "${confirm:-Y}" in
            [yY]|[yY][eE][sS]|"") ;;
            *)
                echo "Installation cancelled."
                exit 0
                ;;
        esac
        work_dir="$(download_source_tarball)"
        echo -e "\033[1;34m==>\033[0m \033[1mBuilding rpm in release mode...\033[0m"
    fi

    if [ "$ARCH" = "arm64" ]; then
        (cd "$work_dir" && MACOSX_DEPLOYMENT_TARGET=12.0 "$cargo_bin" build --release)
    else
        (cd "$work_dir" && "$cargo_bin" build --release)
    fi

    BIN_TO_INSTALL="${work_dir}/target/release/rpm"
    if [ ! -f "$BIN_TO_INSTALL" ]; then
        echo -e "\033[31mError:\033[0m Release binary not found at $BIN_TO_INSTALL" >&2
        exit 1
    fi

    if [ -d "${work_dir}/recipes/rpm" ]; then
        RECIPES_SRC="${work_dir}/recipes/rpm"
    fi
}

if [ "$INSTALL_MODE" = "binary" ]; then
    ensure_tmp_dir
    TAR_PATH="$TMP_DIR/$RELEASE_TAR_NAME"
    SHA_PATH="$TMP_DIR/$RELEASE_SHA_NAME"

    echo -e "\033[1;34m==>\033[0m \033[1mFetching latest pre-compiled ARM64 release...\033[0m"
    if curl -fsSL "$RELEASE_TAR_URL" -o "$TAR_PATH" && curl -fsSL "$RELEASE_SHA_URL" -o "$SHA_PATH"; then
        EXPECTED_SHA="$(awk '{print $1}' "$SHA_PATH" | tr -d '[:space:]' | tr '[:upper:]' '[:lower:]')"
        ACTUAL_SHA="$(shasum -a 256 "$TAR_PATH" | awk '{print $1}' | tr '[:upper:]' '[:lower:]')"

        if [ -z "$EXPECTED_SHA" ] || [ "$EXPECTED_SHA" != "$ACTUAL_SHA" ]; then
            echo -e "\033[31mError:\033[0m SHA-256 verification failed!" >&2
            echo "  Expected: $EXPECTED_SHA" >&2
            echo "  Actual:   $ACTUAL_SHA" >&2
            exit 1
        fi
        echo -e "  \033[32m✓\033[0m SHA-256 verified (${ACTUAL_SHA})"

        BIN_EXTRACT="$TMP_DIR/bin-extract"
        mkdir -p "$BIN_EXTRACT"
        tar -xzf "$TAR_PATH" -C "$BIN_EXTRACT"
        BIN_TO_INSTALL="$(find "$BIN_EXTRACT" -maxdepth 2 -type f -name rpm | head -n 1)"
        if [ -z "$BIN_TO_INSTALL" ] || [ ! -f "$BIN_TO_INSTALL" ]; then
            echo -e "\033[31mError:\033[0m Release archive did not contain an 'rpm' binary." >&2
            exit 1
        fi

        if [ -d "recipes/rpm" ]; then
            RECIPES_SRC="recipes/rpm"
        else
            SRC_TREE="$(download_source_tarball)"
            if [ -d "${SRC_TREE}/recipes/rpm" ]; then
                RECIPES_SRC="${SRC_TREE}/recipes/rpm"
            fi
        fi
    else
        echo -e "\033[33mNotice:\033[0m No pre-compiled ARM64 release asset found at GitHub Releases yet."
        tty_read "Fall back to compiling from scratch instead? [Y/n] " fallback
        case "${fallback:-Y}" in
            [yY]|[yY][eE][sS]|"")
                compile_from_source
                ;;
            *)
                echo "Installation cancelled."
                exit 1
                ;;
        esac
    fi
else
    compile_from_source
fi

echo -e "\033[1;34m==>\033[0m \033[1mInstalling to /opt/rpm/bin (requires administrator password)...\033[0m"
run_sudo mkdir -p "$INSTALL_DIR" "$SBIN_DIR"
run_sudo cp "$BIN_TO_INSTALL" "$INSTALL_DIR/rpm"
run_sudo chmod 755 "$INSTALL_DIR/rpm"

# Give the real user ownership of /opt/rpm so future updates/tool installs don't require sudo
run_sudo chown -R "${REAL_USER}:admin" /opt/rpm

echo -e "\033[1;34m==>\033[0m \033[1mRegistering /opt/rpm/bin and /opt/rpm/sbin in /etc/paths.d/rpm...\033[0m"
if [ ! -t 0 ] && [ -r /dev/tty ]; then
    printf "%s\n%s\n" "$INSTALL_DIR" "$SBIN_DIR" | sudo tee "$PATHS_FILE" </dev/tty > /dev/null
else
    printf "%s\n%s\n" "$INSTALL_DIR" "$SBIN_DIR" | sudo tee "$PATHS_FILE" > /dev/null
fi

echo -e "\033[1;34m==>\033[0m \033[1mSeeding recipes to $USER_RECIPES_DIR/rpm...\033[0m"
mkdir -p "$USER_RECIPES_DIR/rpm"
if [ -n "$RECIPES_SRC" ] && [ -d "$RECIPES_SRC" ]; then
    cp -R "$RECIPES_SRC/." "$USER_RECIPES_DIR/rpm/"
fi
printf "%s\n" "$INSTALL_MODE" > "$USER_RPM_DIR/install_method"

# Ensure user owns ~/.rpm and download cache
chown -R "$REAL_USER" "$USER_RPM_DIR" 2>/dev/null || run_sudo chown -R "$REAL_USER" "$USER_RPM_DIR"
mkdir -p "$CACHE_DIR"
chown -R "$REAL_USER" "$USER_HOME/Library/Caches/rpm" 2>/dev/null || run_sudo chown -R "$REAL_USER" "$USER_HOME/Library/Caches/rpm"

echo -e "\033[1;32m==>\033[0m \033[1mInstallation complete!\033[0m"
echo -e "Binary installed to: \033[1m$INSTALL_DIR/rpm\033[0m"
echo -e "Recipes seeded to:   \033[1m$USER_RECIPES_DIR\033[0m"
echo -e "Cache directory:     \033[1m$CACHE_DIR\033[0m"
echo ""
echo -e "Open a new terminal window (to pick up /etc/paths.d/rpm) or run:"
echo -e "  \033[1m$INSTALL_DIR/rpm help\033[0m"
