# Rory's Package Manager — To-Do & Roadmap

This file tracks planned features, enhancements, and roadmap items for `rpm`. Work items should be driven from this list.

---

## High Priority

- [ ] **Homebrew to RPM Migration Tool (`src/migrate.rs`)**
  - **Command**: `rpm migrate [homebrew]`
  - **Safety & Zero-Disruption Invariant**: Ultra-safe. Existing applications in `/Applications` are left completely intact and untouched (no re-downloading, no bundle swapping, zero risk of data loss).
  - **Homebrew Cask Research & Disowning**:
    - Investigate how Homebrew tracks casks (`/opt/homebrew/Caskroom/` on Apple Silicon, `/usr/local/Caskroom/` on Intel).
    - Safely modify or remove Homebrew Caskroom records/receipts to release Homebrew's ownership *without* triggering Homebrew to delete the `/Applications` bundle.
  - **Adoption & TOML Generation**:
    - Inspect local bundle (`Info.plist`) to record current installed version and bundle ID.
    - Query Homebrew Cask API to generate corresponding `recipes/homebrew/cask/<cask>.toml` manifests.
    - Register migrated applications in `cache.toml` with `managed = true`.
  - **Interactive Selection UI**:
    - Discover and present an enumerated list of all currently Homebrew-managed casks and their installed versions.
    - Provide interactive selection prompt allowing the user to select specific casks (e.g., `1, 3-5`), select all (`a` / `all`), or cancel.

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
