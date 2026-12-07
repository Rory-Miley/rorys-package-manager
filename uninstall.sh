#!/usr/bin/env bash
set -euo pipefail

# Rory's Package Manager (rpm) — Uninstaller
# Supports execution via curl or local repo checkout:
#   /bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Rory-Miley/rorys-package-manager/master/uninstall.sh)"
#   curl -fsSL https://raw.githubusercontent.com/Rory-Miley/rorys-package-manager/master/uninstall.sh | bash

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

# Determine the real user and home directory (even if invoked with sudo)
if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ]; then
    USER_HOME="$(eval echo "~$SUDO_USER")"
else
    USER_HOME="$HOME"
fi

OPT_DIR="/opt/rpm"
PATHS_FILE="/etc/paths.d/rpm"
USER_RPM_DIR="$USER_HOME/.rpm"
CACHE_DIR="$USER_HOME/Library/Caches/rpm"

echo -e "\033[1;34m==>\033[0m \033[1mUninstalling Rory's Package Manager (rpm)...\033[0m"

# 1. Warn if CLI tools are installed under /opt/rpm, then remove /opt/rpm
if [ -d "$OPT_DIR" ]; then
    extra_bins="$(find "$OPT_DIR/bin" "$OPT_DIR/sbin" -maxdepth 1 \( -type f -o -type l \) ! -name "rpm" 2>/dev/null || true)"
    if [ -n "$extra_bins" ]; then
        echo -e "  \033[33mNotice:\033[0m Removing $OPT_DIR will also remove rpm-managed CLI tools in bin/sbin."
    fi
    echo -e "  • Removing \033[1m$OPT_DIR\033[0m..."
    rm -rf "$OPT_DIR" 2>/dev/null || run_sudo rm -rf "$OPT_DIR"
fi

# 2. Remove /etc/paths.d/rpm (requires administrator password)
if [ -f "$PATHS_FILE" ]; then
    echo -e "  • Removing \033[1m$PATHS_FILE\033[0m (requires administrator password)..."
    run_sudo rm -f "$PATHS_FILE"
fi

# 3. Prompt specifically to remove ~/.rpm folder
if [ -d "$USER_RPM_DIR" ]; then
    echo ""
    tty_read "Do you want to remove the ~/.rpm folder (recipes, config, cache)? [y/N] " response
    case "${response:-N}" in
        [yY][eE][sS]|[yY])
            echo -e "  • Removing \033[1m$USER_RPM_DIR\033[0m..."
            rm -rf "$USER_RPM_DIR"
            ;;
        *)
            echo -e "  • Kept \033[1m$USER_RPM_DIR\033[0m"
            ;;
    esac
fi

# 4. Prompt to remove download cache if present
if [ -d "$CACHE_DIR" ]; then
    tty_read "Do you want to remove the download cache ($CACHE_DIR)? [y/N] " cache_resp
    case "${cache_resp:-N}" in
        [yY][eE][sS]|[yY])
            echo -e "  • Removing \033[1m$CACHE_DIR\033[0m..."
            rm -rf "$CACHE_DIR"
            ;;
        *)
            echo -e "  • Kept \033[1m$CACHE_DIR\033[0m"
            ;;
    esac
fi

echo ""
echo -e "\033[1;32m==>\033[0m \033[1mUninstallation complete!\033[0m"
echo -e "Rory's Package Manager binary and PATH registration have been removed."
echo -e "Note: Restart your terminal or open a new window to refresh your PATH."
