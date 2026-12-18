# Rory's Package Manager (`rpm`) for macOS

![Version (Beta)](https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2FRory-Miley%2Frorys-package-manager%2Fmaster%2FCargo.toml&query=%24.package.version&prefix=v&label=version&color=orange)

> [!WARNING]
> **Beta Software Disclaimer**: `rpm` is currently in active **beta** (current version tracked in [`Cargo.toml`](Cargo.toml)). While core safety guards—such as atomic bundle swaps, automatic rollback, and unmanaged app protection—are in place, features and CLI behavior may still evolve before `v1.0.0`.

![rpm download screen](images/download-screen.png)

## Table of Contents

- [Installation](#installation)
  - [1. Quick Web Install (Recommended)](#1-quick-web-install-recommended)
  - [2. Local Repo Checkout Install](#2-local-repo-checkout-install)
  - [3. Uninstall `rpm`](#3-uninstall-rpm)
  - [4. Local Development Mode](#4-local-development-mode)
- [Commands](#commands)
  - [CLI Reference](#cli-reference)
  - [Common Examples](#common-examples)
- [About](#about)
  - [Compatibility](#compatibility)
- [Philosophy](#philosophy)
- [Adding Your Own Recipes](#adding-your-own-recipes)
- [Roadmap & Releases](#roadmap--releases)
- [Credits & Attribution](#credits--attribution)
- [License](#license)

---

## Installation

### 1. Quick Web Install (Recommended)
Run the interactive installer directly via `curl`:
```sh
/bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Rory-Miley/rorys-package-manager/master/install.sh)"
```
The installer offers:
1. **Download pre-compiled binary** (Apple Silicon / `arm64`, macOS 12+ — no Rust required, SHA-256 verified from GitHub Releases).
2. **Compile from scratch** (requires **Rust $\ge$ 1.85.0** for Rust 2024 Edition — see [`requirements.txt`](requirements.txt)).

It performs the following setup:
1. Installs the binary to `/opt/rpm/bin/rpm` and creates `/opt/rpm/sbin`.
2. Registers `/opt/rpm/bin` and `/opt/rpm/sbin` in your system `$PATH` via `/etc/paths.d/rpm`.
3. Seeds persistent recipes to `~/.rpm/recipes/rpm/`.

Once complete, open a new terminal window and run `rpm` from anywhere:
```sh
rpm update
rpm install vlc
rpm install fastfetch
```

### 2. Local Repo Checkout Install
You can also clone the repository and run the installer locally:
```sh
git clone https://github.com/Rory-Miley/rorys-package-manager.git
cd rorys-package-manager
./install.sh
```

### 3. Uninstall `rpm`
To cleanly remove `rpm` from your system via `curl` or a local checkout:
```sh
/bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Rory-Miley/rorys-package-manager/master/uninstall.sh)"
```
Or locally:
```sh
./uninstall.sh
```

### 4. Local Development Mode
You can also run commands directly from source inside the repository without installing system-wide (CLI tools install into `./local/bin/` and `./local/sbin/` rather than `$PATH`):
```sh
cargo run -- <command>
```

---

## Commands

### CLI Reference

| Command | Description |
|---|---|
| `rpm install [--app \| --tool \| --font] [--no-quarantine] <pkg>...` | Install one or more GUI apps, CLI tools, or fonts by name, alias, or Homebrew token (`-c` for clean download, `--verified` or `--upstream` for Homebrew cask track override, `--no-quarantine` to strip Apple quarantine on Homebrew packages) |
| `rpm update [-v]` | Check installed apps, tools, and fonts against upstream releases, refresh the update cache, and notify if a newer `rpm` release is available |
| `rpm upgrade [-v] [-c] [--no-quarantine]` | Download (up to 3 concurrently), verify SHA-256, and install pending updates for managed apps, tools, and fonts |
| `rpm list [-v]` | List locally installed packages in 2 columns per category (`# Apps`, `# Tools`, `# Fonts`, `# Dependencies`) showing names only by default (`-v` for versions, target paths, dependency edges, descriptions, and recipe origins) |
| `rpm uninstall [--app \| --tool \| --font] <pkg>` | Safely remove a managed app from `/Applications`, a CLI tool from `/opt/rpm/`, or a font from `~/Library/Fonts` (auto-removes orphaned dependencies) |
| `rpm cleanup [pkg] [-v]` | Remove cached download archives from staging to free disk space (alias: `rpm clean`) |
| `rpm config [--show]` | Open an interactive TUI to configure auto-cleanup (install/upgrade), default Homebrew cask track, `--no-quarantine`, and `--verbose` (`--show` prints active settings) |
| `rpm migrate [homebrew] [--apps \| --tools \| --fonts \| --all] [--dry-run] [-v]` | Interactively adopt existing Homebrew GUI apps (including suites), CLI tools, and/or fonts into `rpm` |
| `rpm self-update [-v]` | Download, verify SHA-256, and atomically update `rpm` from GitHub Releases (Apple Silicon) and sync native recipes |
| `rpm -v` / `rpm --version` | Show the installed `rpm` version |
| `rpm help` | Show CLI usage and available local recipes |

### Common Examples

```sh
# Install GUI apps, CLI tools, or fonts (single or batch)
rpm install qbt
rpm install librewolf qbt vlc
rpm install fastfetch jq
rpm install font-0xproto-nerd-font

# Disambiguate when a package exists as both a GUI app and a CLI tool
rpm install --tool emacs
rpm install --app emacs

# Install a Homebrew cask using a specific track (or opt in to quarantine stripping)
rpm install vlc --verified       # Homebrew-vetted URL & SHA-256
rpm install vlc --upstream       # Direct developer release
rpm install some-app --no-quarantine

# Check for updates and upgrade managed packages
rpm update
rpm upgrade

# Inspect installed packages, configure defaults, migrate from Homebrew, update rpm, and clean cached installers
rpm list -v
rpm config
rpm migrate
rpm migrate --tools --dry-run
rpm migrate --fonts --dry-run
rpm self-update
rpm --version
rpm cleanup
```

> **Note on Existing Files & Apps:** If an app already exists in `/Applications`, a binary/file already exists in `/opt/rpm/{bin,sbin,share}`, or a font file already exists in `~/Library/Fonts` and was **not** installed by `rpm` (unmanaged), `rpm` will refuse to overwrite or auto-update it. Remove the existing file or bundle first (or run `rpm migrate` for Homebrew-installed packages) if you want `rpm` to manage it.

---

## About

NOT TO BE CONFUSED WITH "red hat package manager (rpm) for linux", it is annoying and unfortunate that they have the same name as me, but I don't use Fedora (Arch obviously) and this package manager is for macOS. I will consider changing the name... never.

A fast, lightweight, and safe macOS CLI package manager written in Rust, designed for managing, updating, and installing both **GUI apps** (unsigned/custom recipes + Homebrew Casks) and **CLI tools** (Homebrew Formulae via verified GHCR bottles).

For GUI apps, `rpm` supports standard `.app` bundles, multi-app casks, and application suite folders (such as KiCad), strips Apple's quarantine attribute on unsigned native recipes, performs atomic swaps with automatic rollback, and registers apps with Spotlight and Launchpad. For CLI tools, `rpm` resolves runtime dependencies, relocates Mach-O dynamic libraries (`install_name_tool` + ad-hoc `codesign`) plus opt-in `__TEXT,__cstring` prefix patching, isolates library dependencies under `deps/`, exposes `bin/`/`sbin/`/`share/` directly without a Cellar symlink farm, and tracks `etc/` configs and files pacman-style so upgrades and uninstalls leave zero clutter behind. You can also migrate existing GUI apps and CLI tools over from Homebrew interactively via `rpm migrate`.

On-demand Homebrew `.json` payloads are converted into declarative `.toml` recipes locally on your device—no massive local catalog tap clones required.

### Compatibility

Tested and verified on:
- Apple Silicon (MacBook M3 Pro): macOS 15+ / 26.x
- Supported architectures: `arm64` (Apple Silicon) & `x86_64` (Intel, compile from source)

---

## Philosophy

| Principle | Meaning |
|---|---|
| **Good CLI** | Clean, `pip`-inspired output with connected tree progress bars, clear status badges, and friendly errors (verbose diagnostics stay behind `-v`) |
| **Don't break installs** | Atomic directory swaps, automatic backup/rollback on failure, running app checks, and strict protection for unmanaged apps and files |
| **Be fast** | Index-free on-demand resolution (no multi-gigabyte local catalog clones) and single-pass streaming SHA-256 verification |
| **Recipe-driven** | Simple, declarative `.toml` manifests decoupled from Rust code—adding or editing a package requires zero recompilation |
| **Learn Rust** | Clear, idiomatic, functional Rust |

---

## Adding Your Own Recipes

Native package recipes live in `recipes/rpm/app/<app_name>.toml` and `recipes/rpm/tool/<tool_name>.toml` (or `~/.rpm/recipes/rpm/` when installed system-wide). Adding a new package requires **zero Rust recompilation**.

### Example: GitHub Release (`recipes/rpm/app/qbittorrent.toml`)
```toml
name = "qBittorrent"
aliases = ["qbittorrent", "qbt"]
bundle_name = "qBittorrent.app"
homepage = "https://www.qbittorrent.org"
description = "BitTorrent client with a Qt user interface"
quarantine_strip = true

[source]
type = "github_release"
locator = "qbittorrent/qBittorrent"

[livecheck]
strategy = "github_latest_release"
```

### Example: Conflicting Packages (`recipes/rpm/app/chromium.toml`)
```toml
name = "Chromium"
aliases = ["chromium", "chrome"]
bundle_name = "Chromium.app"
homepage = "https://github.com/ungoogled-software/ungoogled-chromium-macos"
description = "Privacy-focused stable open-source Chromium browser"
quarantine_strip = true
conflicting_applications = ["Chromium Snapshot"]

[source]
type = "github_release"
locator = "ungoogled-software/ungoogled-chromium-macos"

[livecheck]
strategy = "github_latest_release"
```

For the complete recipe schema and livecheck strategies, see [GEMINI.md](GEMINI.md).

---

## Roadmap & Releases

- **Feature Backlog & Roadmap**: See [TO_DO.md](TO_DO.md)
- **Release History**: See [CHANGELOG.md](CHANGELOG.md)

---

## Credits & Attribution

- **[Homebrew](https://brew.sh)**: For inspiring the unmanaged application protection pattern, recipe decoupling, and providing the public [Homebrew Formulae & Cask API](https://formulae.brew.sh/). Package metadata retrieved via the Homebrew API originates from [Homebrew/homebrew-cask](https://github.com/Homebrew/homebrew-cask) and [Homebrew/formulae.brew.sh](https://github.com/Homebrew/formulae.brew.sh) under the [BSD 2-Clause "Simplified" License](https://github.com/Homebrew/homebrew-cask/blob/HEAD/LICENSE.txt). `rpm` is an independent project and is not affiliated with or endorsed by Homebrew.
- **[pip](https://pypa.github.io/pip/)**: For inspiring the clean CLI design and progress bar UX.
- **Third-Party Software**: `rpm` downloads software directly from upstream vendor servers. Your use of any installed application is governed by that vendor's respective license or EULA.

---

## License

Licensed under the **[BSD 2-Clause "Simplified" License](LICENSE)** — Copyright (c) 2026, Rory Miley.
