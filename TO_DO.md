# Rory's Package Manager — To-Do & Roadmap

This file tracks planned features, enhancements, and roadmap items for `rpm`. Work items should be driven from this list.

---

## High Priority

- [ ] **Font Casks & CLI-Only Cask Support (`font-*`, `command_wrapper`, standalone `binary`)**
  - Support Homebrew font casks (`artifacts[].font`) by installing `.ttf`/`.otf`/`.ttc`/`.woff2` files atomically into `~/Library/Fonts` and adopting/migrating existing Homebrew `font-*` casks cleanly without duplicate font files.
  - Support CLI-only Homebrew casks (`artifacts[].binary`, `command_wrapper` scripts) without requiring an `.app` bundle (such as `antigravity-cli`), exposing managed binaries/wrappers under `/opt/rpm/bin/`.
  - **Running-Process Guard on Migration**: Before migrating or replacing a CLI cask or GUI app whose binary/process is currently running, abort that package's migration with a clear notice telling the user it will not migrate while the process is running and to exit the process first before running `rpm migrate`.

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

---

## Future Ideas & Explorations

- [ ] **Parallel Update Checking**
  - Concurrently check remote livecheck endpoints across installed apps using tokio tasks with concurrency limits.
- [ ] **Shell Auto-Completion**
  - Generate shell completions for `zsh` and `bash` covering `rpm` commands, options, and installed app aliases.
