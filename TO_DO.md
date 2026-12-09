# Rory's Package Manager — To-Do & Roadmap

This file tracks planned features, enhancements, and roadmap items for `rpm`. Work items should be driven from this list.

---

## High Priority

- [ ] **Cap Download & Install Progress Bar Max Width**
  - Limit the maximum width of download and install progress bars (`src/progress.rs`) to half the horizontal terminal width (`term_width / 2`) so bars remain compact and readable on wide screens while still scaling down cleanly on narrow terminals.

- [ ] **Streamlined & Responsive `rpm update` Output**
  - Only list packages that have an available update by default in `rpm update` (`src/cli.rs`), omitting up-to-date packages with identical local and upstream versions (full listing can remain available under `-v` / `--verbose`).
  - Remove the redundant `(Current)` suffix when local and upstream versions match, since `==` already indicates equality and removing it keeps version lines shorter.
  - Display `rpm update` entries in a responsive 2-column layout on wider terminals, automatically falling back to a single column when terminal width is constrained.

- [ ] **Concurrent Package Downloads**
  - Download multiple packages simultaneously (with bounded concurrency) during `rpm upgrade` and multi-package/dependency installs so transfers are not bottlenecked by single-host upstream server speed limits.
  - Support coordinated multi-bar progress rendering (`src/progress.rs`) while preserving single-pass SHA-256 verification and atomic `.part` staging promotion per download.

- [ ] **Modernise `README.md` & Add Operation Demo GIF**
  - Restructure `README.md` to present core app functionality and CLI usage first.
  - Remove feature section bloat for a cleaner, more concise layout.
  - Record and embed an animated GIF demonstrating `rpm` in operation.

---

## Medium Priority

- [ ] **GitHub Releases Pre-Built Binaries & Automation**
  - Publish pre-compiled Apple Silicon (`arm64` / `aarch64-apple-darwin`) release tarballs (`rpm-arm64-macos.tar.gz`) and `.sha256` checksums on GitHub Releases (`MACOSX_DEPLOYMENT_TARGET=12.0`, supporting macOS 12.0 Monterey and newer across M1/M2/M3/M4+ chips with modern `LC_DYLD_CHAINED_FIXUPS` Mach-O headers).
  - Optionally automate release builds on tag push via GitHub Actions so `install.sh` Option 1 and `rpm self-update` always have an up-to-date binary ready.

- [ ] **Native Self-Update (`rpm self-update`)**
  - Query GitHub Releases upstream for new `rpm` binary versions (`rpm-arm64-macos.tar.gz` + `.sha256`).
  - Download binary, verify SHA-256 digest, and atomically replace the active executable at `/opt/rpm/bin/rpm`.
  - Sync native recipes (`recipes/rpm/`) alongside binary update.
  - Display pip/brew-style banner during `rpm update` when a newer version of `rpm` itself is detected upstream.

---

## Future Ideas & Explorations

- [ ] **Parallel Update Checking**
  - Concurrently check remote livecheck endpoints across installed apps using tokio tasks with concurrency limits.
- [ ] **Shell Auto-Completion**
  - Generate shell completions for `zsh` and `bash` covering `rpm` commands, options, and installed app aliases.
