use crate::formula;
use crate::local;
use crate::network;
use crate::paths;
use crate::progress::TREE_LAST_INDENT;
use crate::recipe::Recipe;
use crate::version::{self, VersionComparison};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const REPO_OWNER: &str = "Rory-Miley";
pub const REPO_NAME: &str = "rorys-package-manager";
pub const RELEASE_ASSET_NAME: &str = "rpm-arm64-macos.tar.gz";
pub const RELEASE_SHA_NAME: &str = "rpm-arm64-macos.tar.gz.sha256";
pub const MIN_ARM64_MACOS_MAJOR: u32 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    Binary,
    Source,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfUpdateEligibility {
    Eligible,
    DevMode,
    UnsupportedPlatform { arch: String, macos_major: u32 },
    BuiltFromSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub tarball_url: Option<String>,
    pub sha256_url: Option<String>,
}

pub fn read_install_method_from(path: &Path) -> InstallMethod {
    let Ok(raw) = fs::read_to_string(path) else {
        return InstallMethod::Unknown;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "binary" => InstallMethod::Binary,
        "source" => InstallMethod::Source,
        _ => InstallMethod::Unknown,
    }
}

pub fn read_install_method() -> InstallMethod {
    read_install_method_from(&paths::install_method_path())
}

pub fn write_install_method_to(path: &Path, method: InstallMethod) -> Result<(), String> {
    let label = match method {
        InstallMethod::Binary => "binary\n",
        InstallMethod::Source => "source\n",
        InstallMethod::Unknown => return Ok(()),
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
    }
    fs::write(path, label)
        .map_err(|e| format!("Failed to write {}: {}", path.display(), e))
}

pub fn check_eligibility(
    is_dev_mode: bool,
    arch: &str,
    macos_major: u32,
    install_method: InstallMethod,
) -> SelfUpdateEligibility {
    if is_dev_mode {
        SelfUpdateEligibility::DevMode
    } else if arch != "arm64" || macos_major < MIN_ARM64_MACOS_MAJOR {
        SelfUpdateEligibility::UnsupportedPlatform {
            arch: arch.to_string(),
            macos_major,
        }
    } else if install_method == InstallMethod::Source {
        SelfUpdateEligibility::BuiltFromSource
    } else {
        SelfUpdateEligibility::Eligible
    }
}

pub fn parse_github_release_json(val: &serde_json::Value) -> Result<SelfReleaseInfo, String> {
    let tag_name = val
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "GitHub release JSON missing 'tag_name'.".to_string())?;

    let version = tag_name
        .trim_start_matches(['v', 'V'])
        .trim()
        .to_string();
    if version.is_empty() {
        return Err(format!("Invalid release tag '{}'.", tag_name));
    }

    let mut tarball_url = None;
    let mut sha256_url = None;
    if let Some(assets) = val.get("assets").and_then(|v| v.as_array()) {
        for asset in assets {
            let Some(name) = asset.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(url) = asset.get("browser_download_url").and_then(|v| v.as_str()) else {
                continue;
            };
            if name == RELEASE_ASSET_NAME {
                tarball_url = Some(url.to_string());
            } else if name == RELEASE_SHA_NAME {
                sha256_url = Some(url.to_string());
            }
        }
    }

    Ok(SelfReleaseInfo {
        version,
        tag_name,
        tarball_url,
        sha256_url,
    })
}

pub fn fetch_latest_rpm_release(timeout_secs: u64) -> Result<SelfReleaseInfo, String> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/releases/latest",
        REPO_OWNER, REPO_NAME
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;

    let resp = client
        .get(&url)
        .header("User-Agent", "rorys-package-manager-cli")
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("Failed to query GitHub Releases: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!(
            "GitHub Releases API returned HTTP {}",
            resp.status()
        ));
    }

    let val: serde_json::Value = resp
        .json()
        .map_err(|e| format!("Failed to parse GitHub Releases JSON: {}", e))?;
    parse_github_release_json(&val)
}

pub fn parse_sha256_file_content(raw: &str) -> Result<String, String> {
    let token = raw
        .split_whitespace()
        .next()
        .ok_or_else(|| "SHA-256 checksum file was empty.".to_string())?
        .to_ascii_lowercase();

    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("Invalid SHA-256 digest format: '{}'", token));
    }
    Ok(token)
}

pub fn fetch_expected_sha256(sha_url: &str) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;

    let resp = client
        .get(sha_url)
        .header("User-Agent", "rorys-package-manager-cli")
        .send()
        .map_err(|e| format!("Failed to fetch release SHA-256 file: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!(
            "Failed to download SHA-256 checksum (HTTP {})",
            resp.status()
        ));
    }

    let body = resp
        .text()
        .map_err(|e| format!("Failed to read SHA-256 checksum response: {}", e))?;
    parse_sha256_file_content(&body)
}

pub fn format_self_update_banner(
    current_version: &str,
    latest_version: &str,
    eligibility: &SelfUpdateEligibility,
) -> Option<String> {
    if version::compare(current_version, latest_version) != VersionComparison::UpdateAvailable {
        return None;
    }

    let hint = match eligibility {
        SelfUpdateEligibility::Eligible => {
            "    Run \x1b[1mrpm self-update\x1b[0m to update.".to_string()
        }
        SelfUpdateEligibility::UnsupportedPlatform { .. }
        | SelfUpdateEligibility::BuiltFromSource
        | SelfUpdateEligibility::DevMode => {
            "    Built from source: pull the latest release from GitHub and run \x1b[1m./install.sh\x1b[0m to update."
                .to_string()
        }
    };

    Some(format!(
        "\x1b[1;34m==>\x1b[0m \x1b[33mNotice:\x1b[0m A new release of rpm is available: [\x1b[33m{}\x1b[0m] → [\x1b[32m{}\x1b[0m]\n{}",
        current_version, latest_version, hint
    ))
}

pub fn maybe_print_update_banner(verbose: bool) {
    let info = match fetch_latest_rpm_release(4) {
        Ok(i) => i,
        Err(e) => {
            if verbose {
                println!(
                    "\n\x1b[90m(Skipped rpm release check: {})\x1b[0m",
                    e
                );
            }
            return;
        }
    };

    let eligibility = check_eligibility(
        paths::is_dev_mode(),
        network::detect_mac_architecture(),
        formula::detect_host_macos_major(),
        read_install_method(),
    );

    if let Some(banner) =
        format_self_update_banner(env!("CARGO_PKG_VERSION"), &info.version, &eligibility)
    {
        println!("\n{}", banner);
    }
}

enum SwapError {
    PermissionDenied(String),
    Other(String),
}

fn swap_binary_atomic_inner(new_binary: &Path, target_binary: &Path) -> Result<(), SwapError> {
    let src_meta = fs::metadata(new_binary).map_err(|e| {
        SwapError::Other(format!(
            "Extracted binary {} missing: {}",
            new_binary.display(),
            e
        ))
    })?;
    if !src_meta.is_file() || src_meta.len() == 0 {
        return Err(SwapError::Other(format!(
            "Extracted binary {} is empty or not a regular file.",
            new_binary.display()
        )));
    }

    let target_dir = target_binary.parent().ok_or_else(|| {
        SwapError::Other(format!(
            "Invalid target binary path {}",
            target_binary.display()
        ))
    })?;

    if let Err(e) = fs::create_dir_all(target_dir) {
        if e.kind() == io::ErrorKind::PermissionDenied {
            return Err(SwapError::PermissionDenied(format!(
                "Permission denied creating {}: {}",
                target_dir.display(),
                e
            )));
        }
        return Err(SwapError::Other(format!(
            "Failed to create {}: {}",
            target_dir.display(),
            e
        )));
    }

    let pid = std::process::id();
    let staged_new = target_dir.join(format!(".rpm.new.{}", pid));
    let backup = target_dir.join(format!(".rpm.bak.{}", pid));

    if let Err(e) = fs::copy(new_binary, &staged_new) {
        if e.kind() == io::ErrorKind::PermissionDenied {
            return Err(SwapError::PermissionDenied(format!(
                "Permission denied staging {}: {}",
                staged_new.display(),
                e
            )));
        }
        return Err(SwapError::Other(format!(
            "Failed to stage {}: {}",
            staged_new.display(),
            e
        )));
    }

    if let Err(e) = fs::set_permissions(&staged_new, fs::Permissions::from_mode(0o755)) {
        let _ = fs::remove_file(&staged_new);
        return Err(SwapError::Other(format!(
            "Failed to chmod {}: {}",
            staged_new.display(),
            e
        )));
    }

    let had_existing = fs::symlink_metadata(target_binary).is_ok();
    if had_existing {
        let _ = fs::remove_file(&backup);
        if let Err(e) = fs::rename(target_binary, &backup) {
            let _ = fs::remove_file(&staged_new);
            if e.kind() == io::ErrorKind::PermissionDenied {
                return Err(SwapError::PermissionDenied(format!(
                    "Permission denied backing up {}: {}",
                    target_binary.display(),
                    e
                )));
            }
            return Err(SwapError::Other(format!(
                "Failed to back up {}: {}",
                target_binary.display(),
                e
            )));
        }
    }

    if let Err(e) = fs::rename(&staged_new, target_binary) {
        if had_existing && backup.exists() {
            let _ = fs::rename(&backup, target_binary);
        }
        let _ = fs::remove_file(&staged_new);
        if e.kind() == io::ErrorKind::PermissionDenied {
            return Err(SwapError::PermissionDenied(format!(
                "Permission denied installing {}: {}",
                target_binary.display(),
                e
            )));
        }
        return Err(SwapError::Other(format!(
            "Failed to replace {}: {}",
            target_binary.display(),
            e
        )));
    }

    if had_existing {
        let _ = fs::remove_file(&backup);
    }

    Ok(())
}

/// Atomically replaces `target_binary` with `new_binary` using same-directory staging and rollback.
#[allow(dead_code)]
pub fn swap_binary_atomic(new_binary: &Path, target_binary: &Path) -> Result<(), String> {
    match swap_binary_atomic_inner(new_binary, target_binary) {
        Ok(()) => Ok(()),
        Err(SwapError::PermissionDenied(e)) | Err(SwapError::Other(e)) => Err(e),
    }
}

fn swap_binary_with_sudo_fallback(new_binary: &Path, target_binary: &Path) -> Result<(), String> {
    match swap_binary_atomic_inner(new_binary, target_binary) {
        Ok(()) => Ok(()),
        Err(SwapError::Other(e)) => Err(e),
        Err(SwapError::PermissionDenied(_)) => {
            let target_dir = target_binary.parent().ok_or_else(|| {
                format!("Invalid target binary path {}", target_binary.display())
            })?;
            let pid = std::process::id();
            let staged_new = target_dir.join(format!(".rpm.new.{}", pid));
            let backup = target_dir.join(format!(".rpm.bak.{}", pid));

            println!(
                "  \x1b[33mNotice:\x1b[0m Administrator privileges required to update {}.",
                target_binary.display()
            );

            let mkdir_status = Command::new("sudo")
                .arg("mkdir")
                .arg("-p")
                .arg(target_dir)
                .status()
                .map_err(|e| format!("Failed to invoke sudo mkdir: {}", e))?;
            if !mkdir_status.success() {
                return Err("sudo mkdir failed while updating rpm.".to_string());
            }

            let cp_status = Command::new("sudo")
                .arg("cp")
                .arg(new_binary)
                .arg(&staged_new)
                .status()
                .map_err(|e| format!("Failed to invoke sudo cp: {}", e))?;
            if !cp_status.success() {
                return Err("sudo cp failed while staging rpm.".to_string());
            }

            let chmod_status = Command::new("sudo")
                .arg("chmod")
                .arg("755")
                .arg(&staged_new)
                .status()
                .map_err(|e| format!("Failed to invoke sudo chmod: {}", e))?;
            if !chmod_status.success() {
                let _ = Command::new("sudo").arg("rm").arg("-f").arg(&staged_new).status();
                return Err("sudo chmod failed while staging rpm.".to_string());
            }

            let had_existing = fs::symlink_metadata(target_binary).is_ok();
            if had_existing {
                let bak_status = Command::new("sudo")
                    .arg("mv")
                    .arg("-f")
                    .arg(target_binary)
                    .arg(&backup)
                    .status()
                    .map_err(|e| format!("Failed to invoke sudo mv backup: {}", e))?;
                if !bak_status.success() {
                    let _ = Command::new("sudo").arg("rm").arg("-f").arg(&staged_new).status();
                    return Err("sudo mv failed backing up existing rpm binary.".to_string());
                }
            }

            let swap_status = Command::new("sudo")
                .arg("mv")
                .arg("-f")
                .arg(&staged_new)
                .arg(target_binary)
                .status()
                .map_err(|e| format!("Failed to invoke sudo mv install: {}", e))?;
            if !swap_status.success() {
                if had_existing {
                    let _ = Command::new("sudo")
                        .arg("mv")
                        .arg("-f")
                        .arg(&backup)
                        .arg(target_binary)
                        .status();
                }
                let _ = Command::new("sudo").arg("rm").arg("-f").arg(&staged_new).status();
                return Err("sudo mv failed installing new rpm binary.".to_string());
            }

            if had_existing {
                let _ = Command::new("sudo").arg("rm").arg("-f").arg(&backup).status();
            }

            Ok(())
        }
    }
}

fn cleanup_broken_recipe_stub(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    if toml::from_str::<Recipe>(&content).is_err() {
        return fs::remove_file(path).is_ok();
    }
    false
}

fn validate_and_write_synced_recipe(path: &Path, content: &str) -> bool {
    if toml::from_str::<Recipe>(content).is_err() {
        return false;
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            let _ = fs::remove_file(path);
        }
    }
    fs::write(path, content).is_ok()
}

pub fn sync_native_recipes_from_github(recipes_dir: &Path, verbose: bool) -> usize {
    let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return 0;
    };

    let mut synced = 0usize;
    for sub in ["app", "tool", "font"] {
        let api_url = format!(
            "https://api.github.com/repos/{}/{}/contents/recipes/rpm/{}",
            REPO_OWNER, REPO_NAME, sub
        );
        let Ok(resp) = client
            .get(&api_url)
            .header("User-Agent", "rorys-package-manager-cli")
            .header("Accept", "application/vnd.github+json")
            .send()
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(entries) = resp.json::<Vec<serde_json::Value>>() else {
            continue;
        };

        let dest_dir = recipes_dir.join("rpm").join(sub);
        if fs::create_dir_all(&dest_dir).is_err() {
            continue;
        }

        for entry in entries {
            let Some(fname) = entry.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            if !fname.ends_with(".toml") || fname.contains('/') || fname.contains("..") {
                continue;
            }
            let entry_type = entry.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let dest_path = dest_dir.join(fname);
            if entry_type == "symlink" {
                if cleanup_broken_recipe_stub(&dest_path) && verbose {
                    println!(
                        "  \x1b[90m↳ Cleaned broken recipe stub: recipes/rpm/{}/{}\x1b[0m",
                        sub, fname
                    );
                }
                continue;
            }
            if entry_type != "file" {
                continue;
            }
            let Some(dl_url) = entry.get("download_url").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(file_resp) = client
                .get(dl_url)
                .header("User-Agent", "rorys-package-manager-cli")
                .send()
            else {
                continue;
            };
            if !file_resp.status().is_success() {
                continue;
            }
            let Ok(content) = file_resp.text() else {
                continue;
            };
            if validate_and_write_synced_recipe(&dest_path, &content) {
                synced += 1;
                if verbose {
                    println!(
                        "  \x1b[90m↳ Synced recipe: recipes/rpm/{}/{}\x1b[0m",
                        sub, fname
                    );
                }
            }
        }
    }

    synced
}

fn find_extracted_rpm_binary(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join("rpm");
    if direct.is_file() {
        return Some(direct);
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let nested = p.join("rpm");
            if nested.is_file() {
                return Some(nested);
            }
        }
    }
    None
}

fn prompt_yes_no(prompt: &str) -> bool {
    print!("{}", prompt);
    let _ = io::stdout().flush();
    let mut input = String::new();
    if io::stdin().read_line(&mut input).is_ok() {
        let t = input.trim().to_ascii_lowercase();
        return t == "y" || t == "yes";
    }
    false
}

pub fn cmd_self_update(verbose: bool) -> i32 {
    let arch = network::detect_mac_architecture();
    let macos_major = formula::detect_host_macos_major();
    let install_method = read_install_method();
    let eligibility = check_eligibility(paths::is_dev_mode(), arch, macos_major, install_method);

    match &eligibility {
        SelfUpdateEligibility::DevMode => {
            println!(
                "\x1b[33mNotice:\x1b[0m Running in dev mode (`{}`)",
                paths::runner_cmd()
            );
            println!("  `self-update` is disabled in dev mode so local checkouts don't overwrite the system binary.");
            println!("  To update from source: pull the latest version from GitHub (`git pull`) and run \x1b[1m./install.sh\x1b[0m.");
            println!(
                "  Or run \x1b[1m{} self-update\x1b[0m outside this repository to update the system binary.",
                paths::INSTALLED_BINARY_PATH
            );
            return 0;
        }
        SelfUpdateEligibility::UnsupportedPlatform { arch, macos_major } => {
            println!(
                "\x1b[33mNotice:\x1b[0m Pre-compiled release binaries are available for Apple Silicon (arm64, macOS 12+) only (detected: {}, macOS {}).",
                arch, macos_major
            );
            println!("  Because rpm was built from source on this machine, self-update cannot download a binary release.");
            println!("  To update: pull the latest version from GitHub (`git pull`) and run \x1b[1m./install.sh\x1b[0m again, or run:");
            println!(
                "  \x1b[1m/bin/bash -c \"$(curl -fsSL https://raw.githubusercontent.com/{}/{}/master/install.sh)\"\x1b[0m",
                REPO_OWNER, REPO_NAME
            );
            return 0;
        }
        SelfUpdateEligibility::BuiltFromSource => {
            println!("\x1b[33mNotice:\x1b[0m This installation of rpm was built from source.");
            println!("  Recommended: pull the latest version from GitHub (`git pull`) and run \x1b[1m./install.sh\x1b[0m again.");
            if !prompt_yes_no(
                "  Switch to the pre-compiled Apple Silicon release binary instead? [y/N]: ",
            ) {
                return 0;
            }
        }
        SelfUpdateEligibility::Eligible => {}
    }

    let current_version = env!("CARGO_PKG_VERSION");
    println!("\x1b[1;34m==>\x1b[0m \x1b[1mChecking for rpm updates...\x1b[0m");

    let release = match fetch_latest_rpm_release(15) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("\x1b[31mError:\x1b[0m {}", e);
            return 1;
        }
    };

    match version::compare(current_version, &release.version) {
        VersionComparison::UpToDate => {
            println!(
                "  \x1b[32m✓\x1b[0m rpm [\x1b[32m{}\x1b[0m] is already up to date.",
                current_version
            );
            let synced = sync_native_recipes_from_github(&paths::recipes_dir(), verbose);
            if synced > 0 && verbose {
                println!(
                    "  \x1b[90mSynced {} native recipe(s) into {}\x1b[0m",
                    synced,
                    paths::recipes_dir().join("rpm").display()
                );
            }
            return 0;
        }
        VersionComparison::AheadOfUpstream => {
            println!(
                "  \x1b[36m•\x1b[0m rpm [\x1b[35m{}\x1b[0m] is ahead of latest release [\x1b[36m{}\x1b[0m].",
                current_version, release.version
            );
            return 0;
        }
        VersionComparison::UpdateAvailable | VersionComparison::NotInstalled => {}
    }

    let (Some(tar_url), Some(sha_url)) = (release.tarball_url, release.sha256_url) else {
        println!(
            "\x1b[33mNotice:\x1b[0m Release [{}] does not have a pre-compiled ARM64 binary asset ({}) yet.",
            release.version, RELEASE_ASSET_NAME
        );
        println!("  Pull the latest version from GitHub and run \x1b[1m./install.sh\x1b[0m to build from source.");
        return 1;
    };

    let expected_sha = match fetch_expected_sha256(&sha_url) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("\x1b[31mError:\x1b[0m {}", e);
            return 1;
        }
    };

    println!(
        "\x1b[1;34m==>\x1b[0m \x1b[1mUpdating rpm\x1b[0m ([\x1b[33m{}\x1b[0m] → [\x1b[32m{}\x1b[0m])",
        current_version, release.version
    );
    if verbose {
        println!("{}🔗 \x1b[90m{}\x1b[0m", TREE_LAST_INDENT, tar_url);
        println!(
            "{}🔒 Expected SHA-256: \x1b[90m{}\x1b[0m",
            TREE_LAST_INDENT, expected_sha
        );
    }

    let staging = paths::staging_dir();
    let tar_path = staging.join(format!("rpm-{}-arm64-macos.tar.gz", release.version));
    let extract_dir = staging.join(format!(
        "self-update-{}-{}",
        release.version,
        std::process::id()
    ));

    if let Err(e) = network::download_file_with_hash_in_tree(
        &tar_url,
        &tar_path,
        Some(&expected_sha),
        TREE_LAST_INDENT,
        None,
    ) {
        eprintln!("\x1b[31mDownload failed:\x1b[0m {}", e);
        let _ = fs::remove_file(&tar_path);
        return 1;
    }

    let install_result = (|| -> Result<(), String> {
        fs::create_dir_all(&extract_dir)
            .map_err(|e| format!("Failed to create extract directory: {}", e))?;

        let tar_out = Command::new("tar")
            .arg("-xzf")
            .arg(&tar_path)
            .arg("-C")
            .arg(&extract_dir)
            .output()
            .map_err(|e| format!("Failed to run tar: {}", e))?;
        if !tar_out.status.success() {
            return Err(format!(
                "Failed to extract release archive: {}",
                String::from_utf8_lossy(&tar_out.stderr).trim()
            ));
        }

        let extracted_bin = find_extracted_rpm_binary(&extract_dir).ok_or_else(|| {
            "Release archive did not contain an 'rpm' executable.".to_string()
        })?;

        fs::set_permissions(&extracted_bin, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("Failed to mark binary executable: {}", e))?;

        let _ = local::remove_quarantine(&extracted_bin);

        let verify_out = Command::new(&extracted_bin)
            .arg("--version")
            .output()
            .map_err(|e| format!("Failed to smoke-test new rpm binary: {}", e))?;
        if !verify_out.status.success() {
            return Err(format!(
                "New rpm binary failed `--version` smoke test (exit {})",
                verify_out.status
            ));
        }

        swap_binary_with_sudo_fallback(&extracted_bin, Path::new(paths::INSTALLED_BINARY_PATH))?;
        Ok(())
    })();

    let _ = fs::remove_dir_all(&extract_dir);
    let _ = fs::remove_file(&tar_path);

    if let Err(e) = install_result {
        eprintln!("\x1b[31mself-update failed:\x1b[0m {}", e);
        return 1;
    }

    let _ = write_install_method_to(&paths::install_method_path(), InstallMethod::Binary);
    let synced = sync_native_recipes_from_github(&paths::recipes_dir(), verbose);

    println!(
        "  \x1b[32m✓\x1b[0m Updated rpm ([\x1b[33m{}\x1b[0m] → [\x1b[32m{}\x1b[0m])",
        current_version, release.version
    );
    if synced > 0 {
        println!(
            "  \x1b[90m↳ Synced {} native recipe(s) into {}\x1b[0m",
            synced,
            paths::recipes_dir().join("rpm").display()
        );
    }

    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_github_release_json_extracts_version_and_arm64_assets() {
        let json = serde_json::json!({
            "tag_name": "v0.6.2",
            "assets": [
                {
                    "name": "other-file.txt",
                    "browser_download_url": "https://example.com/other.txt"
                },
                {
                    "name": "rpm-arm64-macos.tar.gz",
                    "browser_download_url": "https://github.com/Rory-Miley/rorys-package-manager/releases/download/v0.6.2/rpm-arm64-macos.tar.gz"
                },
                {
                    "name": "rpm-arm64-macos.tar.gz.sha256",
                    "browser_download_url": "https://github.com/Rory-Miley/rorys-package-manager/releases/download/v0.6.2/rpm-arm64-macos.tar.gz.sha256"
                }
            ]
        });

        let parsed = parse_github_release_json(&json).unwrap();
        assert_eq!(parsed.tag_name, "v0.6.2");
        assert_eq!(parsed.version, "0.6.2");
        assert!(parsed
            .tarball_url
            .unwrap()
            .ends_with("rpm-arm64-macos.tar.gz"));
        assert!(parsed
            .sha256_url
            .unwrap()
            .ends_with("rpm-arm64-macos.tar.gz.sha256"));
    }

    #[test]
    fn test_parse_sha256_file_content_valid_and_invalid() {
        let valid = "46D81939B0C246815B0052F6D6C6DC534FA8B2376FF1C3BD96AA0BDC0807737B  rpm-arm64-macos.tar.gz\n";
        assert_eq!(
            parse_sha256_file_content(valid).unwrap(),
            "46d81939b0c246815b0052f6d6c6dc534fa8b2376ff1c3bd96aa0bdc0807737b"
        );
        assert!(parse_sha256_file_content("").is_err());
        assert!(parse_sha256_file_content("not-a-sha").is_err());
        assert!(parse_sha256_file_content(&"z".repeat(64)).is_err());
    }

    #[test]
    fn test_check_eligibility_matrix() {
        assert_eq!(
            check_eligibility(true, "arm64", 15, InstallMethod::Binary),
            SelfUpdateEligibility::DevMode
        );
        assert_eq!(
            check_eligibility(false, "x86_64", 15, InstallMethod::Source),
            SelfUpdateEligibility::UnsupportedPlatform {
                arch: "x86_64".to_string(),
                macos_major: 15,
            }
        );
        assert_eq!(
            check_eligibility(false, "arm64", 11, InstallMethod::Binary),
            SelfUpdateEligibility::UnsupportedPlatform {
                arch: "arm64".to_string(),
                macos_major: 11,
            }
        );
        assert_eq!(
            check_eligibility(false, "arm64", 15, InstallMethod::Source),
            SelfUpdateEligibility::BuiltFromSource
        );
        assert_eq!(
            check_eligibility(false, "arm64", 15, InstallMethod::Binary),
            SelfUpdateEligibility::Eligible
        );
        assert_eq!(
            check_eligibility(false, "arm64", 15, InstallMethod::Unknown),
            SelfUpdateEligibility::Eligible
        );
    }

    #[test]
    fn test_format_self_update_banner_cases() {
        assert!(format_self_update_banner("0.6.2", "0.6.2", &SelfUpdateEligibility::Eligible).is_none());
        assert!(format_self_update_banner("0.6.3", "0.6.2", &SelfUpdateEligibility::Eligible).is_none());

        let eligible =
            format_self_update_banner("0.6.1", "0.6.2", &SelfUpdateEligibility::Eligible).unwrap();
        assert!(eligible.contains("0.6.1"));
        assert!(eligible.contains("0.6.2"));
        assert!(eligible.contains("rpm self-update"));

        let x86 = format_self_update_banner(
            "0.6.1",
            "0.6.2",
            &SelfUpdateEligibility::UnsupportedPlatform {
                arch: "x86_64".to_string(),
                macos_major: 15,
            },
        )
        .unwrap();
        assert!(x86.contains("./install.sh"));
    }

    #[test]
    fn test_swap_binary_atomic_replaces_and_rolls_back_on_error() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("bin/rpm");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"old-binary").unwrap();

        let new_bin = tmp.path().join("staged_rpm");
        fs::write(&new_bin, b"new-binary").unwrap();

        swap_binary_atomic(&new_bin, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new-binary");
        assert_ne!(fs::metadata(&target).unwrap().permissions().mode() & 0o111, 0);

        // Missing or empty replacement leaves existing binary untouched
        let empty_bin = tmp.path().join("empty_rpm");
        fs::write(&empty_bin, b"").unwrap();
        assert!(swap_binary_atomic(&empty_bin, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"new-binary");
    }

    #[test]
    fn test_read_and_write_install_method_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("install_method");
        assert_eq!(read_install_method_from(&marker), InstallMethod::Unknown);

        write_install_method_to(&marker, InstallMethod::Source).unwrap();
        assert_eq!(read_install_method_from(&marker), InstallMethod::Source);

        write_install_method_to(&marker, InstallMethod::Binary).unwrap();
        assert_eq!(read_install_method_from(&marker), InstallMethod::Binary);
    }

    #[test]
    fn test_recipe_sync_skips_symlinks_heals_broken_stubs_and_validates_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let valid_toml = r#"
name = "Chromium Snapshot"
aliases = ["chromium-snapshot", "chrome-snapshot"]
bundle_name = "Chromium Snapshot.app"

[source]
type = "chromium_snapshot"
channel = "auto"

[livecheck]
strategy = "raw_url"
url = "https://example.com/LAST_CHANGE"
"#;

        // 1. Broken 1-line stub file (like v0.6.2 wrote from GitHub symlink download_url) is cleaned up
        let broken_stub = tmp.path().join("chrome-snapshot.toml");
        fs::write(&broken_stub, "chromium-snapshot.toml\n").unwrap();
        assert!(cleanup_broken_recipe_stub(&broken_stub));
        assert!(!broken_stub.exists());

        // 2. Valid TOML recipe file is untouched by stub cleanup
        let real_recipe = tmp.path().join("chromium-snapshot.toml");
        assert!(validate_and_write_synced_recipe(&real_recipe, valid_toml));
        assert!(!cleanup_broken_recipe_stub(&real_recipe));
        assert!(real_recipe.exists());

        // 3. Real OS symlink is left untouched by stub cleanup
        let os_symlink = tmp.path().join("chrome-alias.toml");
        std::os::unix::fs::symlink("chromium-snapshot.toml", &os_symlink).unwrap();
        assert!(!cleanup_broken_recipe_stub(&os_symlink));
        assert!(fs::symlink_metadata(&os_symlink).unwrap().file_type().is_symlink());

        // 4. Invalid TOML (e.g. symlink target text) is rejected without writing
        let rejected = tmp.path().join("bad.toml");
        assert!(!validate_and_write_synced_recipe(&rejected, "chromium-snapshot.toml"));
        assert!(!rejected.exists());
    }
}
