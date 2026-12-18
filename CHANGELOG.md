# Changelog

All notable changes to Rory's Package Manager (`rpm`) will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)

---

## [Unreleased]

---

## [0.9.4] - 2026-12-18

### Added
- **Interactive Configuration TUI (`rpm config`) (`src/config_tui.rs`, `src/config.rs`)**: Added an inline `crossterm`-powered configuration TUI (`rpm config`, plus non-interactive `rpm config --show`) to toggle automatic staging cleanup after `install` and `upgrade`, choose the default Homebrew cask track (`request`, `verified`, or `upstream`), and set default `--no-quarantine` and `--verbose` behavior.
- **Automatic Staging Cleanup (`src/installer.rs`, `src/cli.rs`)**: Added `auto_cleanup_staging` to automatically clear cached staging archives after successful `rpm install` and/or `rpm upgrade` runs when enabled in `config.toml` (with minimalist default output and detailed file output under `-v`).

### Changed
- **Configurable Default Flags (`src/cli.rs`, `src/config.rs`)**: Wired `[defaults] no_quarantine` and `[defaults] verbose` from `config.toml` across CLI commands while preserving backwards compatibility with legacy `config.toml` files.

### Removed
- **`rpm homebrew` Command (`src/cli.rs`, `README.md`, `AGENTS.md`)**: Removed the standalone `rpm homebrew` command; default Homebrew cask track configuration is now managed inside `rpm config`.

## [0.9.3] - 2026-12-11

### Fixed
- **Flicker-Free Concurrent Download Progress Bars (`src/progress.rs`)**: Eliminated multi-download terminal flashing by rendering active download slots into a single atomic DEC 2026 synchronized-output frame (`\x1b[?2026h` … `\x1b[?2026l`) with in-place line overwrites (`\r...\x1b[K\n`, only emitting `\x1b[J` when the active region shrinks), removing the pre-render erase+flush gap, and caching `get_half_screen_max_columns()` per terminal width to avoid 20 Hz macOS CoreGraphics IPC overhead.

## [0.9.2] - 2026-12-10

### Fixed
- **Dynamic Homebrew Prefix & `brew shellenv` Shell Config Audit (`src/migrate.rs`)**: Widened `scan_shell_configs_for_homebrew_refs` to detect dynamic Homebrew prefix lookups (`$(brew --prefix)`, `` `brew --prefix` ``, fish `(brew --prefix)`, `$HOMEBREW_PREFIX`, `${HOMEBREW_PREFIX}`, `$HOMEBREW_CELLAR`, `${HOMEBREW_CELLAR}`) in addition to literal prefix paths, and added `scan_shell_configs_for_brew_shellenv` to display a read-only `Shell Environment Note` when active `brew shellenv` lines exist in shell configs.

## [0.9.1] - 2026-12-10

### Changed
- **2-Column Name-Only Compact `rpm list` (`src/cli.rs`)**: Rendered each category section (`# Apps`, `# Tools`, `# Fonts`, `# Dependencies`) in a responsive 2-column column-major layout showing package names only (falling back automatically to 1 column on narrow terminals), while keeping versions, target paths, dependency edges, descriptions, and recipe origins under `rpm list -v`.

## [0.9.0] - 2026-12-10

### Added
- **First-Class Font Management (`PackageType::Font`)**: Added a dedicated font package type across `recipes/rpm/font/` and `recipes/homebrew/font/` that installs font files atomically into `~/Library/Fonts` (`./local/fonts` in dev mode) with unmanaged-font protection, quarantine stripping, stale-file pruning on upgrade, and safe `rpm uninstall --font`.
- **Zero-Copy Homebrew Font Migration (`rpm migrate --fonts`)**: Added `discover_homebrew_fonts`, `migrate_font_in_dirs`, `--fonts` / `--all` CLI flags, and `[3] Fonts` / `[4] All` options in the `rpm migrate` menu to adopt Homebrew font casks without modifying existing font files in `~/Library/Fonts`.
- **`# Fonts` Section in `rpm list` & `--font` CLI Support**: Added `# Fonts` grouping alongside `# Apps`, `# Tools`, and `# Dependencies` in `rpm list` and `rpm list -v`, plus `--font` filtering in `rpm install` and `rpm uninstall` and comprehensive unit tests across `paths`, `recipe`, `cache`, `network`, `installer`, `migrate`, and `cli`.

## [0.8.0] - 2026-12-10

### Added
- **3-Way Concurrent Package Downloads (`src/installer.rs`, `src/network.rs`, `src/progress.rs`)**: Multi-package batches in `rpm upgrade`, `rpm install`, and `rpm migrate --tools` now download up to 3 packages concurrently with 3 live `ORANGE` progress bars below permanently committed `TreeTranscript` items, single-pass SHA-256 verification and atomic `.part` staging promotion per worker, clean staging pre-purge before worker start, and original topological ordering preserved for installation.
- **Cyan `rpm update` Progress Bar (`src/progress.rs`, `src/cli.rs`)**: Replaced the plain `Checking (x/Y)` text line in `rpm update` with a `SLATE_CYAN` live progress bar (`UpdateProgress`) respecting the half-screen width cap and keeping stable bar geometry across short/long package names.
- **Unit Tests & Interactive UI Simulation**: Added unit tests covering `< 3` and `3`-way bounded concurrency, order preservation, error isolation, streaming hash/cleanup, multi-bar slot rendering, cyan update bar rendering, and the opt-in `test_visual_demo_ui_simulation` live terminal demo.

## [0.7.1] - 2026-12-10

### Changed
- **Grouped `rpm list` Output (`src/cli.rs`)**: Partitioned `rpm list` and `rpm list -v` entries into distinct `# Apps`, `# Tools`, and `# Dependencies` section headers (with item counts and empty sections omitted), replacing the inline `(dependency)` suffix on tool dependencies.

### Added
- **Section Grouping Tests (`src/cli.rs`)**: Added unit test `test_partition_and_format_list_sections` covering `# Apps`, `# Tools`, `# Dependencies` partitioning, compact rendering without `(dependency)`, and empty-section omission.

## [0.7.0] - 2026-12-10

### Added
- **Atomic Post-Install Rollback Coverage**: Added unit test `test_install_tool_rolls_back_on_post_install_step_failure` verifying failed `post_install_steps` leave no orphaned binaries, symlinks, or `pkg/`/`opt/` roots behind.

### Changed
- **Half-Screen Progress Bar Cap (`src/progress.rs`)**: Capped download and install progress bar width at half of the logical display width on macOS (combining CoreGraphics display geometry with `TIOCGWINSZ` pixel/column dimensions) so bars stay compact on wide displays while still scaling down on narrow terminals.
- **Streamlined Responsive `rpm update` Output (`src/cli.rs`)**: Switched `rpm update` to display compact 2-column cards on wide terminals (automatically falling back to 1 column when narrow), show only packages with updates or errors by default, show a transient TTY check line, and removed the redundant `(Current)` label everywhere.

### Fixed
- **Full Finalization Rollback in Tool Installer (`src/tool_installer.rs`)**: Retained staged file backups, prior `pkg/`/`deps/` root backups, and previous `opt/<name>` symlink targets until after `etc/` config copying, `opt/` symlink updates, quarantine stripping, and declarative `post_install_steps` all complete cleanly, rolling back all changes on error.

## [0.6.5] - 2026-12-10

### Fixed
- **Full Homebrew Declarative `post_install_steps` Support (`src/tool_installer.rs`)**:
  - Added support for plural `"paths": [...]` arrays (fixing `Missing path in post_install_step` errors on formulae like `python@3.15` and `node`), additional `"base"` path roots (`frameworks`, `lib`, `share`, `pkgshare`, `include`, `sbin`, `opt_prefix`), and version template placeholders (`{{version}}`, `{{version.major_minor}}`, `{{version.major}}`).
  - Added step guard evaluation (`on: macos/linux/arm/intel`, `if_exists`, `if_not_exists`/`unless_exists`), POSIX symbolic permissions (`u+w`, `a+x`, `go-w`, etc.), recursive directory copies into existing target directories (e.g. `node`'s `npm` tree), and brace/glob wildcard expansion (`**/*`, `{npm,npx,package-}*`) for `set_permissions` and `source_glob` symlinks while tracking exposed `bin/`/`sbin/`/`share/` links in `installed_files`.

---

## [0.6.4] - 2026-12-10

### Added & Fixed
- **Native `balenaEtcher` Recipe (`recipes/rpm/app/balenaetcher.toml`)**:
  - Added curated native recipe for `balenaEtcher` sourcing releases directly from GitHub (`balena-io/etcher`) with quarantine stripping enabled, replacing the removed `balenaetcher` Homebrew cask.
- **Auto-Switch Removed Homebrew Casks to GitHub Releases on Migration (`src/migrate.rs`)**:
  - When `rpm migrate` encounters a 404 from Homebrew's live Cask API and falls back to local Caskroom `.metadata`, automatically switches the generated recipe to `github_release` / `github_latest_release` whenever the cached download URL points to GitHub Releases, avoiding dead `homebrew_cask` recipes on future `rpm update` runs.

---

## [0.6.3] - 2026-12-08

### Fixed
- **GitHub Recipe Symlink Handling & Auto-Heal (`src/self_update.rs`, `src/network.rs`)**:
  - Fixed `rpm self-update` recipe syncing (`sync_native_recipes_from_github`) so it only downloads `"type": "file"` entries from the GitHub Contents API, validates every recipe parses as valid TOML before writing to disk, and automatically cleans up any corrupted 1-line symlink stub files (`chrome.toml`, `chrome-snapshot.toml`, `libwolf.toml`, `qbt.toml`) left behind by `v0.6.2`.
  - Updated on-demand native recipe fetching (`fetch_raw_github_url`) to detect and follow 1-line `.toml` GitHub raw symlink targets so alias lookups like `rpm install chrome` or `rpm install qbt` resolve cleanly even when local recipes are absent.

---

## [0.6.2] - 2026-12-08

### Added
- **Native Self-Update (`rpm self-update [-v]`)**:
  - Added `src/self_update.rs` to check GitHub Releases (`releases/latest`) for newer `rpm` versions, stream-download `rpm-arm64-macos.tar.gz` with single-pass SHA-256 verification against `.sha256`, strip quarantine, smoke-test `--version`, atomically replace `/opt/rpm/bin/rpm` with automatic rollback (and `sudo` fallback on `PermissionDenied`), and sync native `recipes/rpm/` from GitHub.
  - Added platform and source-build awareness via `~/.rpm/install_method` (recorded by `install.sh`): on Intel (`x86_64`), macOS `< 12`, or Dev Mode, instructs the user to pull the latest version from GitHub and re-run `./install.sh`; on Apple Silicon source installs, notes the source build and offers an interactive switch to the pre-compiled release binary.
  - Supports `rpm self-update`, `rpm selfupdate`, and `rpm self update` invocations.
- **Version Flag & `rpm update` Release Banner (`src/cli.rs`)**:
  - Added `rpm -v`, `rpm --version`, `rpm -V`, and `rpm version` printing `rpm [<version>]`.
  - Added `self-update` and `version, -v, --version` to `rpm help`.
  - Wired a best-effort upstream release check into `rpm update` that displays a pip-style update notice pointing to `rpm self-update` (or `./install.sh` for source/Intel installs) when a newer version of `rpm` is available.

---

## [0.6.1] - 2026-12-08

### Fixed & Added
- **Homebrew Cask CLI Wrapper & `binary` Artifact Support (`migrate`, `install`, `upgrade`, `uninstall`)**:
  - **Migration CLI Adoption (`src/migrate.rs`)**: Before removing `<caskroom>/<token>`, detects symlinks in Homebrew's `bin/` pointing into `<caskroom>/<token>` (including relative symlinks like `../Caskroom/...`) or the migrated `/Applications/<bundle>` targets. Copies Caskroom wrapper scripts/standalone binaries or recreates `/Applications/...` symlinks into `<rpm_prefix>/bin/<name>` with unmanaged/cross-package collision protection, tracks them in `CachedApp.installed_files`, and removes the old Homebrew `bin/` symlink (skipped in Dev Mode).
  - **Cask `binary` Artifacts (`src/network.rs`, `src/recipe.rs`, `src/installer.rs`, `src/cli.rs`)**: Added `CaskBinary` and `[[cli_binaries]]` recipe support parsed from Homebrew Cask JSON `artifacts[*].binary` (`#{appdir}/...` paths and `target` aliases). `rpm install` and `rpm upgrade` automatically create/maintain `/opt/rpm/bin/<cli>` symlinks, preserve migrated Caskroom wrappers across upgrades, prune stale links, and surface `$PATH` hints when needed.
  - **Unified Ownership & Clean Uninstall (`src/cache.rs`, `src/tool_installer.rs`, `src/installer.rs`)**: Extended `UpdateCache::file_owner` across both managed apps and CLI tools, and updated `uninstall_app` to remove all tracked `installed_files` (including dangling symlinks) cleanly.

---

## [0.6.0] - 2026-12-07

### Added
- **Interactive Homebrew Migration Wizard (`rpm migrate [homebrew]`)**:
  - Added unified interactive scope selection (`GUI Apps`, `CLI Tools`, or `Both`) with `--apps` / `--tools` (`--cask` / `--formulae`), `--dry-run`, `-v`, `--upstream`, `--verified`, and `--no-quarantine` flags.
  - **GUI App & Suite Adoption**: Scans Homebrew's `Caskroom` for eligible `.app` bundles and application suite folders, verifies intact non-symlink `/Applications` targets, reuses native `rpm` recipes or generates `recipes/homebrew/cask/<token>.toml` (with local `.metadata` offline fallback), stamps `user.rpm.version` xattr, registers `managed = true` in `cache.toml`, and removes only the Caskroom receipt folder so `/Applications` apps and user settings remain untouched. Includes an optional pre-flight `brew upgrade --cask` prompt.
  - **CLI Tool Blue/Green Cutover**: Scans `/opt/homebrew/Cellar/*/*/INSTALL_RECEIPT.json` for explicitly requested (`installed_on_request == true`) stable `homebrew/core` bottles, installs each tool and its transitive runtime dependencies cleanly into `rpm`'s prefix first, carries over customized `etc/<tool>` configs (saving stock defaults as `.rpmnew`) and missing `var/<tool>` data, verifies the installed copy before running `brew uninstall --formula <name>` (preserving reverse dependencies and skipping `brew uninstall` / `brew autoremove` automatically in Dev Mode to protect global `$PATH`), offers `brew autoremove`, and runs a read-only shell config audit (`~/.zshrc`, `~/.zprofile`, `~/.bashrc`, `~/.bash_profile`, `~/.config/fish/config.fish`) flagging active `/opt/homebrew/...` path references.
- **Multi-App & Application Suite Cask Support**:
  - Extended `Recipe` and `HomebrewCaskInfo` with `suite_dir` and `extra_bundles` fields, parsing Homebrew Cask JSON `suite` artifacts and multi-`app` / `target` stanzas.
  - Added suite inspection, version resolution, running-app detection, Launch Services/Spotlight registration, unified multi-target unmanaged protection, `uninstall` cleanup, and atomic multi-target/suite swaps with backup and rollback while preserving internal `.app` symlinks (e.g. `KiCad`).
- **Opt-In Mach-O `__TEXT,__cstring` Binary Prefix Patching**:
  - Added `[non-relocatable prefix]` detection during CLI tool discovery (`INSTALL_RECEIPT.json` `binary_relocation_files` and `brew info --installed --json=v2` `cellar` checks) with an explanatory component breakdown.
  - Added an interactive prompt when non-relocatable tools are selected and a section-restricted Mach-O `__TEXT,__cstring` patcher (`patch_macho_cstring_prefixes`) in `src/tool_installer.rs` using exact-length POSIX slash-padding (`/opt/homebrew` → `/opt//////rpm`, `/opt/homebrew/Cellar/<name>` → `/opt/rpm/{deps,pkg}/...`) paired with mandatory ad-hoc `codesign --force --sign -`.

---

## [0.5.0] - 2026-12-07

### Added
- **Homebrew Formula & CLI Tool Support (`package_type = "tool"`)**:
  - Full Homebrew Formula JSON API (`formulae.brew.sh/api/formula/<name>.json`) support in `src/formula.rs`, storing complete lossless formula metadata under `[homebrew_formula]` in `recipes/homebrew/formula/<name>.toml`.
  - macOS codename resolution (including macOS 26 Tahoe) with downward OS bottle fallback (`arm64_<codename>`, `<codename>`, `all`), platform & relocatability guards (`versions.bottle == false`, `bottle_disabled`, Linux-only rejection, `pour_bottle_only_if == "default_prefix"`), `variations`-aware runtime dependency overrides, and `uses_from_macos_bounds` evaluation.
  - Transitive runtime dependency graph resolution (`resolve_dependency_graph`) with topological ordering, diamond deduplication, and cycle detection.
  - Lean direct-expose layout (`bin/`, `sbin/`, `share/`, `etc/bash_completion.d/` exposed into `/opt/rpm/` or `./local/` in Dev Mode) paired with version-isolated library dependencies (`deps/<name>/<ver>/`), private/keg-only tool roots (`pkg/<name>/<ver>/`), and unversioned `opt/<name>` symlinks.
  - Mach-O load-command relocation (`otool -l` + `install_name_tool` with `opt/<name>` headerpad fallback), mandatory ad-hoc `codesign --force --sign -`, text placeholder substitution (`@@HOMEBREW_*@@`), and symlink target rewriting for exposed `bin/`/`sbin/`/`share/` links pointing into private subdirs.
  - Safe execution of declarative `post_install_steps` (`symlink`, `mkdir_p`, `copy`, `touch`, `set_permissions`, `remove`, `link_children`, `run`) with prefix containment, plus `caveats` display.
  - Three-tier conflict and pre-flight file collision protection (preserving unmanaged files), dependency promotion (`installed_on_request`), and ref-counted cascading orphan auto-cleanup on `uninstall` and `upgrade`.
- **CLI Disambiguation, Quarantine Control & Path Hints**:
  - Added `--app` / `--tool` (aliases `--cask` / `--formula`) disambiguation flags on `install` and `uninstall` when a query matches both an app and a tool.
  - Added warning and verified-bottle fallback when `--upstream` is passed for a tool.
  - Added opt-in `--no-quarantine` (alias `--strip-quarantine`) flag on `install` and `upgrade`.
  - Added post-install Dev-mode / missing-`$PATH` executable hints via `format_tool_path_hint`.
- **Curl-Executable Root Installer & Uninstaller (`install.sh`, `uninstall.sh`)**:
  - Replaced `scripts/install-local.sh` and `scripts/uninstall-local.sh` with root-level `install.sh` and `uninstall.sh` supporting `/dev/tty` prompts over `curl`.
  - Prompts Apple Silicon (`arm64`, macOS 12+) users to either download the SHA-256 verified pre-compiled binary from GitHub Releases or compile from scratch via `cargo`, registers both `/opt/rpm/bin` and `/opt/rpm/sbin` in `/etc/paths.d/rpm`, and seeds `~/.rpm/recipes/rpm/`.

### Changed
- **Native Recipe Layout**: Moved native curated recipes into `recipes/rpm/app/` (with `recipes/rpm/tool/` supported for native tools) and updated `fetch_raw_github_recipes` URLs to `Rory-Miley/rorys-package-manager`.
- **Homebrew Quarantine Defaults & Read-Only Bottle Handling**: Defaulted `quarantine_strip = false` for Homebrew casks and formulae; updated `local::remove_quarantine` (`xattr -drs` with `TreeWriteGuard`) to strip quarantine cleanly on read-only `0o444`/`0o555` bottle files without leaking stderr.
- **Pacman-Style Config, Upgrade & Directory Tidiness**: Tracked `etc/` config SHA-256 hashes in `cache.toml` (`config_files`) to update untouched defaults and preserve user-modified configs across upgrades and uninstalls; tracked `etc/bash_completion.d/` in `installed_files`; removed unconditional `var/` creation; pruned stale upgrade files, superseded `pkg/<name>/<old_ver>` directories, and empty non-`bin`/`sbin` prefix directories.
- **Release Workflow & Git Hygiene**: Added GitHub Release ARM64 binary build/upload prompts and instructions to `AGENTS.md`; updated `.gitignore` to ignore all machine-local `/local/*` state (keeping `/local/.gitkeep`).

---

## [0.4.5] - 2026-10-20

### Added
- **Multi-Package Batch Installation**: `rpm install [-v] [-c] [--upstream | --verified] <app1> [app2 ...]` now accepts multiple packages in a single command, resolving all targets and verifying cross-package conflict compatibility (`recipes_conflict_with_each_other`) before downloading.
- **Two-Phase Connected Tree Pipeline (`install` & `upgrade`)**: Unified `rpm install` and `rpm upgrade` into a connected `├─` / `│` / `└─` tree workflow that downloads and verifies all packages in Phase 1 (`==> Downloading N package(s)...`) and then extracts and installs all packages in Phase 2 (`==> Installing N package(s)...`).
- **Slate-Cyan Installation Progress Bar**: Added `InstallProgress` and `render_install_progress_line` in `src/progress.rs` (`\x1b[38;2;90;145;165m`) tracking real-time archive extraction (`DMG`, `ZIP`, `TAR.GZ`, `TAR.XZ`) and `.app` bundle installation via uncompressed size estimation (`hdiutil imageinfo`, `unzip -Zt`, TAR heuristic) and symlink-aware directory byte polling (`compute_dir_size`).
- **Proactive Multi-Bar Terminal Resize Sync (`TreeTranscript`)**: Resizing the terminal window wider or narrower during multi-stage or multi-package operations dynamically redraws all previously completed bars in the active tree to match the new window width and clears soft-wrapped ghost lines.
- **Unit Tests**: Added `test_render_install_progress_line_green_color_and_bounds`, `test_render_install_progress_line_completion`, `test_download_and_install_bars_always_equal_length`, `test_compute_dir_size_skips_symlinks`, `test_parse_unzip_zt_total`, `test_format_tree_branch_headers`, and `test_recipes_conflict_with_each_other`.

### Changed
- **Tree-Aligned `rpm update` Output**: Updated `rpm update` and `rpm update -v` to render package checks, version comparisons, download URLs, and SHA-256 digests inside the unified `├─` / `│` / `└─` tree hierarchy.
- **Locked Equal Progress Bar Widths**: Standardized right-hand progress metrics (`MB`, speed, elapsed/ETA) to a fixed 36-character column width (`{:>5.1}/{:>5.1} MB • {:>10} • {:>6}`) so Download and Install progress bars always share identical `[` and `]` bracket positions regardless of payload size or duration.

---

## [0.4.4] - 2026-10-19

### Added
- **Install & Upgrade Recipe Origin Badges**: `rpm install` and `rpm upgrade` now display color-coded recipe origin and track badges (`[recipe: rpm]`, `[recipe: homebrew (verified)]`, `[recipe: homebrew (upstream)]`) directly in the installation/upgrade header and up-to-date notices.
- **Expanded Verbose Diagnostics (`-v` / `--verbose`)**: Added explicit staging path, expected vs. calculated SHA-256 digests, and source-to-destination archive extraction paths (`DMG`, `ZIP`, `TAR.GZ`, `TAR.XZ`) when running with `-v`.
- Unit test `test_format_install_and_upgrade_headers` verifying install and upgrade header formatting across native and Homebrew tracks.

### Changed
- **Minimalist Default Install Output**: Gated Homebrew Cask catalog discovery notices strictly behind `-v` / `--verbose` so default `rpm install` output remains clean and pip-like.

---

## [0.4.3] - 2026-10-15

### Added
- **Homebrew Recipe Cleanup on Uninstall**: `recipe::remove_cask_recipe` automatically removes generated manifests in `recipes/homebrew/cask/<token>.toml` when an app is uninstalled via `rpm uninstall`. Native curated recipes in `recipes/rpm/` are strictly protected.
- **Track-Aware Track Switching in `install`**: Added `Recipe::matches_homebrew_track` and track mismatch detection in `cmd_install`. Installing with `--upstream` or `--verified` against a mismatched recipe automatically regenerates the recipe for the requested track.
- Unit tests `test_remove_cask_recipe` and `test_matches_homebrew_track`.

### Changed
- Standardized default install output: removed redundant `🔒 SHA-256 Verified` line when installing without `-v`.

---

## [0.4.2] - 2026-10-15

### Added
- **Recipe Origin & Track Badges in `rpm list -v`**: Modeled `RecipeOrigin` enum (`Rpm` vs `Homebrew { track }`) and displayed color-coded badges (`[recipe: rpm]`, `[recipe: homebrew (verified)]`, `[recipe: homebrew (upstream)]`) in verbose list output.
- Stored explicit `origin` and `track` metadata in generated Homebrew Cask manifests.
- Added `-list` and `--list` aliases to CLI dispatch.

---

## [0.4.1] - 2026-10-15

### Added
- **Instant System Registration**: Installed applications are registered with Launch Services (`lsregister -f`), Spotlight (`mdimport`), and touch-refreshed for instant visibility in Launchpad and Spotlight without opening Finder.
- **System Deregistration on Uninstall**: Removed bundles are unregistered from Launch Services via `lsregister -u`.
- Two-phase Gatekeeper quarantine stripping on both staged and destination `/Applications/<bundle>.app` paths.

### Changed
- **Directory Layout Isolation**: Moved native curated recipes to `recipes/rpm/` to isolate them from user-imported `recipes/homebrew/cask/` manifests.
- **Fast Filesystem Relocation**: Replaced recursive `ditto` bundle copy with fast atomic filesystem move (`fs::rename`, $O(1)$) with copy fallback on cross-device boundary (`EXDEV`).

---

## [0.4.0] - 2026-10-15

### Added
- **Index-Free On-Demand Resolution**: `rpm install <query>` checks local recipes, then native GitHub raw manifests, and falls back to the Homebrew Cask public API (`formulae.brew.sh/api/cask/<query>.json`).
- **Dual-Track Homebrew Cask Importer**:
  - Track 1 (`default` / `verified`): Homebrew verified SHA-256 and tested download URL.
  - Track 2 (`upstream`): Direct developer upstream source with dynamic checksum calculation on download.
- **Dual-Mode Configuration Engine (`src/config.rs`)**:
  - Config file at `local/config.toml` (dev) or `~/.rpm/config.toml` (installed).
  - CLI command `rpm homebrew [-default | -upstream | -request]`.
- Recursive recipe loader scanning subdirectories in `recipes/`.

### Removed
- Deprecated and removed `rpm list-all` in favor of on-demand catalog queries.

---

## [0.3.1] - 2026-10-01

### Fixed
- Progress bar layout jitter: fixed-width metrics, stable bracket positions, and dynamic terminal resize handling.
- Installer script permissions detecting `$SUDO_USER` to guarantee user ownership of `~/.rpm` and `/opt/rpm`.

---

## [0.3.0] - 2026-10-01

### Added
- **Standalone CLI Binary**: Defined `[[bin]] name = "rpm"` in `Cargo.toml`.
- **Dual-Mode Paths Engine (`src/paths.rs`)**: Automatic switching between dev mode (`./recipes/`, `./local/`) and installed system mode (`/opt/rpm/bin/rpm`, `~/.rpm/`, `~/Library/Caches/rpm/staging/`).
- Local installer and uninstaller scripts (`scripts/install-local.sh`, `scripts/uninstall-local.sh`).

---

## [0.2.1] - 2026-10-01

### Changed
- Migrated declarative recipe manifest format from JSON (`recipes/*.json`) to TOML (`recipes/*.toml`).
- Migrated state cache from `local/cache.json` to `local/cache.toml`.
- Baked binary version via compile-time `env!("CARGO_PKG_VERSION")`.

---

## [0.2.0] - 2026-09-29

### Added
- **Declarative Recipe System**: Replaced hardcoded package catalog with extensible manifests.
- **Semantic Versioning Engine (`src/version.rs`)**: Multi-segment comparison with pre-release and build revision handling.
- **Pip-Style Dynamic Progress UI (`src/progress.rs`)**: Real-time progress bar with download speed, downloaded/total MB, and ETA.
- **Mutual Conflict Protection**: Rejection of incompatible applications declared in `conflicting_applications`.
- **Unmanaged Package Protection**: Refusal to overwrite or update apps not installed by `rpm`.
- **Cached Payload Reuse**: Verified staging archives are reused on interrupted installs or re-runs.
- **Staging Cleanup**: Added `rpm cleanup [app]` (alias `clean`) and `-c` / `--clean` install flag.
- Extended attribute version tagging (`user.rpm.version`) preserving package build revisions.

---

## [0.1.0] - 2026-09-25

### Added
- Initial project implementation of macOS CLI package manager (`rpm`).
- Baseline commands: `update`, `upgrade`, `install`, `uninstall`, `list`, `help`.
- Atomic directory swap protocol with backup and automatic rollback.
- Active process detection via `pgrep` with graceful quit requests.
- Path-based Gatekeeper quarantine stripping (`xattr -dr com.apple.quarantine`).
