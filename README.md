# Rory's Package Manager (`rpm`) for macOS

![Version (Beta)](https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2FRory-Miley%2Frorys-package-manager%2Fmaster%2FCargo.toml&query=%24.package.version&prefix=v&label=version&color=orange)

> [!WARNING]
> **Beta Software Disclaimer**: `rpm` is currently in active **beta** (current version tracked in [`Cargo.toml`](Cargo.toml)). While core safety guards—such as atomic bundle swaps, automatic rollback, and unmanaged app protection—are in place, features and CLI behavior may still evolve before `v1.0.0`.

![rpm download screen](images/download-screen.png)

## Table of Contents

- [Installation](#installation)
  - [1. Clone & Install System-Wide](#1-clone--install-system-wide)
  - [2. Uninstall `rpm`](#2-uninstall-rpm)
  - [3. Local Development Mode](#3-local-development-mode)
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

### 1. Clone & Install System-Wide
Clone the repository and run the installer script (requires **Rust $\ge$ 1.85.0** for Rust 2024 Edition — see [`requirements.txt`](requirements.txt)):
```sh
git clone https://github.com/Rory-Miley/rorys-package-manager.git
cd rorys-package-manager
./scripts/install-local.sh
```
This script:
1. Compiles the optimized release binary (`cargo build --release`).
2. Installs the executable to `/opt/rpm/bin/rpm`.
3. Adds `/opt/rpm/bin` to your system `$PATH` via `/etc/paths.d/rpm`.
4. Seeds persistent recipes to `~/.rpm/recipes/rpm/`.

Once complete, open a new terminal window and run `rpm` from anywhere:
```sh
rpm update
rpm install vlc
```

### 2. Uninstall `rpm`
To cleanly remove `rpm` from your system:
```sh
./scripts/uninstall-local.sh
```

### 3. Local Development Mode
You can also run commands directly from source inside the repository without installing system-wide:
```sh
cargo run -- <command>
```

---

## Commands

### CLI Reference

| Command | Description |
|---|---|
| `rpm install <app>...` | Install one or more apps by name, alias, or Homebrew cask token (`-c` for clean download, `--verified` or `--upstream` for Homebrew track override) |
| `rpm update [-v]` | Check installed apps against upstream releases and refresh the update cache |
| `rpm upgrade [-v] [-c]` | Download, verify SHA-256, and install pending updates for managed apps |
| `rpm list [-v]` | List locally installed packages and versions (`-v` for bundle paths, descriptions, and recipe origins) |
| `rpm uninstall <app>` | Safely remove a managed app from `/Applications` and clean up its state |
| `rpm cleanup [app] [-v]` | Remove cached download archives from staging to free disk space (alias: `rpm clean`) |
| `rpm homebrew [-default \| -upstream \| -request]` | View or set the default verification track for Homebrew casks |
| `rpm help` | Show CLI usage and available local recipes |

### Common Examples

```sh
# Install a single app or multiple apps in a batch
rpm install qbt
rpm install librewolf qbt vlc

# Install a Homebrew cask using a specific track
rpm install vlc --verified    # Homebrew-vetted URL & SHA-256
rpm install vlc --upstream    # Direct developer release

# Check for updates and upgrade managed apps
rpm update
rpm upgrade

# Inspect installed apps and clean cached installers
rpm list -v
rpm cleanup
```

> **Note on Existing Apps:** If an application already exists in `/Applications` and was **not** installed by `rpm` (unmanaged), `rpm` will refuse to overwrite or auto-update it. Remove the existing `.app` bundle first if you want `rpm` to manage it.

---

## About

NOT TO BE CONFUSED WITH "red hat package manager (rpm) for linux", it is annoying and unfortunate that they have the same name as me, but I don't use Fedora (Arch obviously) and this package manager is for macOS. I will consider changing the name... never.

A fast, lightweight, and safe macOS CLI package manager written in Rust, designed for managing, updating, and installing unsigned and custom macOS software. In addition, it strips Apple's "quarantine" attribute and automatically registers applications with Spotlight and Launchpad.

This package manager utilises custom recipes for apps that are not maintained by homebrew as well as hooking into the existing api from homebrew to allow the install of any casks from their repo. To do this the `.json` files are converted to `.toml` on the fly and stored locally on your device.

Currently, only casks are supported from homebrew. Non GUI apps will be supported at a later date.

### Compatibility

Tested and verified on:
- Apple Silicon (MacBook M3 Pro): macOS 15+ / 26.x
- Supported architectures: `arm64` (Apple Silicon) & `x86_64` (Intel)

---

## Philosophy

| Principle | Meaning |
|---|---|
| **Good CLI** | Clean, `pip`-inspired output with connected tree progress bars, clear status badges, and friendly errors (verbose diagnostics stay behind `-v`) |
| **Don't break installs** | Atomic directory swaps, automatic backup/rollback on failure, running app checks, and strict protection for unmanaged apps in `/Applications` |
| **Be fast** | Index-free on-demand resolution (no multi-gigabyte local catalog clones) and single-pass streaming SHA-256 verification |
| **Recipe-driven** | Simple, declarative `.toml` manifests decoupled from Rust code—adding or editing a package requires zero recompilation |
| **Learn Rust** | Clear, idiomatic, functional Rust |

---

## Adding Your Own Recipes

Native package recipes live in `recipes/rpm/<app_name>.toml` (or `~/.rpm/recipes/rpm/` when installed system-wide). Adding a new package requires **zero Rust recompilation**.

### Example: GitHub Release (`recipes/rpm/qbittorrent.toml`)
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

### Example: Conflicting Packages (`recipes/rpm/chromium.toml`)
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
