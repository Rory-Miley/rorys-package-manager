use crate::formula;
use crate::recipe::{CaskBinary, LivecheckConfig, PackageType, Recipe, SourceConfig};
use regex::Regex;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Deserialize, Debug)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Deserialize, Debug)]
struct GitHubRelease {
    tag_name: String,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize, Debug)]
struct CodebergAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Deserialize, Debug)]
struct CodebergRelease {
    tag_name: String,
    assets: Vec<CodebergAsset>,
}

#[derive(Deserialize, Debug)]
struct ChromiumRelease {
    version: String,
}

pub fn detect_mac_architecture() -> &'static str {
    if std::env::consts::ARCH == "aarch64" {
        "arm64"
    } else {
        "x86_64"
    }
}

pub fn normalise_version(version: &str) -> String {
    let trimmed = version.trim();
    if let Some(stripped) = trimmed.strip_prefix("release-") {
        stripped.to_string()
    } else if trimmed.starts_with('v') || trimmed.starts_with('V') {
        trimmed[1..].to_string()
    } else {
        trimmed.to_string()
    }
}

fn build_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("Failed to create client: {}", e))
}

/// Resolves a recipe into its latest version and download URL.
pub fn resolve_recipe(recipe: &Recipe) -> Result<(String, String), String> {
    match &recipe.source {
        SourceConfig::GithubRelease { locator, asset_filter } => {
            fetch_github_release_with_filter(locator, asset_filter.as_ref())
        }
        SourceConfig::CodebergRelease { locator, asset_filter } => {
            fetch_codeberg_release_with_filter(locator, asset_filter.as_ref())
        }
        SourceConfig::ChromiumSnapshot { channel } => {
            let arch = detect_mac_architecture();
            let effective_channel = if channel == "auto" {
                if arch == "arm64" { "Mac_Arm" } else { "Mac" }
            } else {
                channel.as_str()
            };

            let version = resolve_livecheck(&recipe.livecheck, effective_channel)?;
            let download_url = format!(
                "https://commondatastorage.googleapis.com/chromium-browser-snapshots/{}/{}/chrome-mac.zip",
                effective_channel, version
            );
            Ok((version, download_url))
        }
        SourceConfig::DirectUrl { url_template } => {
            let version = resolve_livecheck(&recipe.livecheck, "")?;
            let arch = detect_mac_architecture();
            let url = url_template
                .replace("{version}", &version)
                .replace("{arch}", arch);
            Ok((version, url))
        }
        SourceConfig::HomebrewCask { cask } => {
            let info = fetch_homebrew_cask_info(cask)?;
            Ok((info.version, info.download_url))
        }
        SourceConfig::HomebrewFormula { formula } => {
            let (ver, url, _) = resolve_homebrew_formula_info(formula)?;
            Ok((ver, url))
        }
    }
}

/// Resolves a Homebrew formula's live version (`pkg_version`), host bottle URL, and SHA-256.
pub fn resolve_homebrew_formula_info(
    formula_name: &str,
) -> Result<(String, String, Option<String>), String> {
    let rec = formula::fetch_homebrew_formula(formula_name)?;
    let meta = rec.homebrew_formula.as_ref().ok_or_else(|| {
        format!(
            "Homebrew formula '{}' returned no formula metadata.",
            formula_name
        )
    })?;
    let macos_major = formula::detect_host_macos_major();
    let arch = detect_mac_architecture();
    let (_tag, bottle) = formula::select_bottle_for_host(meta, macos_major, arch)?;
    let ver = formula::pkg_version(meta);
    let sha = if bottle.sha256.is_empty() {
        None
    } else {
        Some(bottle.sha256.clone())
    };
    Ok((ver, bottle.url.clone(), sha))
}

/// Resolves a recipe into its latest version, download URL, and expected SHA-256 hash.
pub fn resolve_recipe_info(recipe: &Recipe) -> Result<(String, String, Option<String>), String> {
    match &recipe.source {
        SourceConfig::HomebrewCask { cask } => {
            let info = fetch_homebrew_cask_info(cask)?;
            Ok((info.version, info.download_url, info.sha256))
        }
        SourceConfig::HomebrewFormula { formula } => resolve_homebrew_formula_info(formula),
        _ => {
            let (ver, url) = resolve_recipe(recipe)?;
            Ok((ver, url, recipe.sha256.clone()))
        }
    }
}

/// Dispatches livecheck strategies to retrieve the current upstream version.
pub fn resolve_livecheck(livecheck: &LivecheckConfig, context: &str) -> Result<String, String> {
    match livecheck {
        LivecheckConfig::GithubLatestRelease => {
            Err("GithubLatestRelease livecheck should be evaluated via GitHub source".to_string())
        }
        LivecheckConfig::CodebergLatestRelease => {
            Err("CodebergLatestRelease livecheck should be evaluated via Codeberg source".to_string())
        }
        LivecheckConfig::ChromiumDash { channel } => {
            fetch_chromium_version(channel)
        }
        LivecheckConfig::RawUrl { url } => {
            let resolved_url = if url.contains("{channel}") {
                url.replace("{channel}", context)
            } else {
                url.clone()
            };
            fetch_raw_url_version(&resolved_url)
        }
        LivecheckConfig::RegexScrape { url, regex } => {
            fetch_regex_scraped_version(url, regex)
        }
        LivecheckConfig::HomebrewCask { cask } => {
            let info = fetch_homebrew_cask_info(cask)?;
            Ok(info.version)
        }
        LivecheckConfig::HomebrewFormula { formula } => {
            let (ver, _, _) = resolve_homebrew_formula_info(formula)?;
            Ok(ver)
        }
    }
}

/// Picks the best macOS download URL for the current CPU architecture and container formats.
pub fn pick_mac_download_url<'a, I>(
    asset_names_and_urls: I,
    repo: &str,
    asset_filter: Option<&HashMap<String, String>>,
) -> Result<String, String>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let current_arch = detect_mac_architecture();
    let assets: Vec<(&str, &str)> = asset_names_and_urls.into_iter().collect();

    // 1. If explicit recipe filter exists for current arch or fallback, try regex matching
    if let Some(filter_map) = asset_filter {
        if let Some(pattern) = filter_map.get(current_arch).or_else(|| filter_map.get("fallback")) {
            if let Ok(re) = Regex::new(pattern) {
                if let Some((_, url)) = assets.iter().find(|(name, _)| re.is_match(name)) {
                    return Ok(url.to_string());
                }
            }
        }
    }

    // 2. Filter candidate assets and score them based on macOS suitability, architecture, and container type
    let mut candidates: Vec<(i32, &str)> = Vec::new();

    for (name, url) in &assets {
        let name_lower = name.to_lowercase();

        // Exclude non-package extensions (checksums, signatures, metadata, etc.)
        let is_non_package = name_lower.ends_with(".sha256sum")
            || name_lower.ends_with(".sha256")
            || name_lower.ends_with(".sha512")
            || name_lower.ends_with(".sig")
            || name_lower.ends_with(".asc")
            || name_lower.ends_with(".txt")
            || name_lower.ends_with(".json")
            || name_lower.ends_with(".blockmap")
            || name_lower.ends_with(".zsync")
            || name_lower.ends_with(".sbom");
        if is_non_package {
            continue;
        }

        // Exclude non-macOS target OSes (Linux, Windows, Android, BSDs)
        let is_windows = name_lower.contains("windows")
            || name_lower.contains("win32")
            || name_lower.contains("win64")
            || name_lower.ends_with(".exe")
            || name_lower.ends_with(".msi")
            || name_lower.ends_with(".msix")
            || name_lower.contains("-win-")
            || name_lower.contains("-win_")
            || name_lower.contains("_win_")
            || name_lower.contains("-win.")
            || name_lower.contains("_win.");

        let is_other_os = name_lower.contains("linux")
            || is_windows
            || name_lower.contains("android")
            || name_lower.contains("freebsd")
            || name_lower.contains("openbsd")
            || name_lower.contains("netbsd")
            || name_lower.ends_with(".deb")
            || name_lower.ends_with(".rpm")
            || name_lower.ends_with(".appimage")
            || name_lower.ends_with(".apk");
        if is_other_os {
            continue;
        }

        // Identify archive / container types
        let is_dmg = name_lower.ends_with(".dmg");
        let is_pkg = name_lower.ends_with(".pkg");
        let is_zip = name_lower.ends_with(".zip");
        let is_tar = name_lower.ends_with(".tar.gz")
            || name_lower.ends_with(".tar.xz")
            || name_lower.ends_with(".tgz")
            || name_lower.ends_with(".tar.bz2")
            || name_lower.ends_with(".tbz2");

        if !(is_dmg || is_pkg || is_zip || is_tar) {
            continue;
        }

        // Check for explicit macOS indicators
        let has_mac_indicator = is_dmg
            || name_lower.contains("macos")
            || name_lower.contains("darwin")
            || name_lower.contains("osx")
            || name_lower.contains("apple")
            || (name_lower.contains("mac") && !name_lower.contains("machine"));

        // Tarballs MUST have an explicit macOS keyword; generic tarballs are usually source or Linux builds
        if is_tar && !has_mac_indicator {
            continue;
        }

        // Architecture detection & compatibility checks
        let is_arm64_indicator = name_lower.contains("arm64")
            || name_lower.contains("aarch64")
            || name_lower.contains("apple-silicon")
            || name_lower.contains("m1")
            || name_lower.contains("m2")
            || name_lower.contains("m3");

        let is_x86_indicator = name_lower.contains("x86_64")
            || name_lower.contains("intel")
            || name_lower.contains("amd64")
            || name_lower.contains("x64");

        let is_universal = name_lower.contains("universal");

        let (matches_arch, is_incompatible) = if current_arch == "arm64" {
            let matches = is_arm64_indicator || is_universal;
            let incompatible = is_x86_indicator && !is_universal && !is_arm64_indicator;
            (matches, incompatible)
        } else {
            let matches = is_x86_indicator || is_universal;
            let incompatible = is_arm64_indicator && !is_universal && !is_x86_indicator;
            (matches, incompatible)
        };

        if is_incompatible {
            continue;
        }

        // Calculate match quality score
        let mut score = 0;

        // Architecture scoring: specific > universal > unspecified
        if matches_arch {
            if is_universal {
                score += 200;
            } else {
                score += 300;
            }
        } else {
            score += 100;
        }

        // Container scoring: prioritize .dmg over .zip, and .zip over .tar
        if is_dmg {
            score += 60;
        } else if is_zip && has_mac_indicator {
            score += 40;
        } else if is_pkg {
            score += 30;
        } else if is_zip {
            score += 20;
        } else if is_tar && has_mac_indicator {
            score += 10;
        }

        candidates.push((score, url));
    }

    // Sort by score descending
    candidates.sort_by(|a, b| b.0.cmp(&a.0));

    if let Some((_, url)) = candidates.first() {
        Ok(url.to_string())
    } else {
        Err(format!(
            "Could not find a valid macOS binary asset in repo: {}",
            repo
        ))
    }
}

/// Queries GitHub Releases for the latest release that includes a matching macOS download URL.
pub fn fetch_github_release_with_filter(
    repo: &str,
    asset_filter: Option<&HashMap<String, String>>,
) -> Result<(String, String), String> {
    let url = format!("https://api.github.com/repos/{}/releases?per_page=10", repo);
    let client = build_client()?;

    let response = client
        .get(&url)
        .header("User-Agent", "rorys-package-manager-cli")
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("Network request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!(
            "GitHub API returned HTTP status: {}",
            response.status()
        ));
    }

    let releases: Vec<GitHubRelease> = response
        .json()
        .map_err(|e| format!("Failed to parse JSON payload: {}", e))?;

    for release in &releases {
        let version = normalise_version(&release.tag_name);
        if let Ok(download_url) = pick_mac_download_url(
            release
                .assets
                .iter()
                .map(|a| (a.name.as_str(), a.browser_download_url.as_str())),
            repo,
            asset_filter,
        ) {
            return Ok((version, download_url));
        }
    }

    Err(format!(
        "Could not find a valid macOS binary asset in any recent release of {}",
        repo
    ))
}

#[allow(dead_code)]
pub fn fetch_github_release(repo: &str) -> Result<(String, String), String> {
    fetch_github_release_with_filter(repo, None)
}

/// Queries Codeberg (Gitea) for the latest release that includes a matching macOS download URL.
pub fn fetch_codeberg_release_with_filter(
    repo: &str,
    asset_filter: Option<&HashMap<String, String>>,
) -> Result<(String, String), String> {
    let url = format!("https://codeberg.org/api/v1/repos/{}/releases?limit=10", repo);
    let client = build_client()?;

    let response = client
        .get(&url)
        .header("User-Agent", "rorys-package-manager-cli")
        .header("Accept", "application/json")
        .send()
        .map_err(|e| format!("Network request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!(
            "Codeberg API returned HTTP status: {}",
            response.status()
        ));
    }

    let releases: Vec<CodebergRelease> = response
        .json()
        .map_err(|e| format!("Failed to parse JSON payload: {}", e))?;

    for release in &releases {
        let version = normalise_version(&release.tag_name);
        if let Ok(download_url) = pick_mac_download_url(
            release
                .assets
                .iter()
                .map(|a| (a.name.as_str(), a.browser_download_url.as_str())),
            repo,
            asset_filter,
        ) {
            return Ok((version, download_url));
        }
    }

    Err(format!(
        "Could not find a valid macOS binary asset in any recent release of {}",
        repo
    ))
}

#[allow(dead_code)]
pub fn fetch_codeberg_release(repo: &str) -> Result<(String, String), String> {
    fetch_codeberg_release_with_filter(repo, None)
}

#[allow(dead_code)]
pub fn fetch_github_version(repo: &str) -> Result<String, String> {
    fetch_github_release(repo).map(|(version, _)| version)
}

#[allow(dead_code)]
pub fn fetch_codeberg_version(repo: &str) -> Result<String, String> {
    fetch_codeberg_release(repo).map(|(version, _)| version)
}

/// Queries the Chromium Dash release API for the specified channel version on macOS.
pub fn fetch_chromium_version(channel: &str) -> Result<String, String> {
    let clean_channel = if channel.is_empty() { "Stable" } else { channel };
    let url = format!(
        "https://chromiumdash.appspot.com/fetch_releases?channel={}&platform=Mac&num=1",
        clean_channel
    );
    let client = build_client()?;

    let response = client
        .get(&url)
        .header("User-Agent", "rorys-package-manager-cli")
        .send()
        .map_err(|e| format!("Network request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!(
            "Chromium Dash API returned HTTP status: {}",
            response.status()
        ));
    }

    let releases: Vec<ChromiumRelease> = response
        .json()
        .map_err(|e| format!("Failed to parse JSON payload: {}", e))?;

    let latest = releases
        .first()
        .ok_or_else(|| "Chromium Dash API returned no releases".to_string())?;

    Ok(normalise_version(&latest.version))
}

/// Downloads a raw plain-text payload (e.g. snapshot LAST_CHANGE manifests).
pub fn fetch_raw_url_version(url: &str) -> Result<String, String> {
    let client = build_client()?;

    let response = client
        .get(url)
        .header("User-Agent", "rorys-package-manager-cli")
        .send()
        .map_err(|e| format!("Network request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!(
            "Server returned HTTP status: {}",
            response.status()
        ));
    }

    let raw_text = response
        .text()
        .map_err(|e| format!("Failed to read body text: {}", e))?;

    Ok(normalise_version(&raw_text))
}

/// Fetches a web page and runs a regex with a capture group to extract the version.
pub fn fetch_regex_scraped_version(url: &str, pattern: &str) -> Result<String, String> {
    let client = build_client()?;

    let response = client
        .get(url)
        .header("User-Agent", "rorys-package-manager-cli")
        .send()
        .map_err(|e| format!("Network request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!("Scrape failed with status: {}", response.status()));
    }

    let text = response.text().map_err(|e| e.to_string())?;
    let re = Regex::new(pattern).map_err(|e| format!("Invalid regex: {}", e))?;

    if let Some(caps) = re.captures(&text) {
        if let Some(matched) = caps.get(1).or_else(|| caps.get(0)) {
            return Ok(normalise_version(matched.as_str()));
        }
    }

    Err(format!("Regex pattern '{}' found no matches in {}", pattern, url))
}

/// Downloads a file, streams bytes to disk, computes its SHA-256 hash in a single pass,
/// and validates against `expected_sha256` if one is provided.
pub fn download_file_with_hash(
    url: &str,
    destination_path: &Path,
    expected_sha256: Option<&str>,
) -> Result<(String, crate::progress::DownloadSummary), String> {
    download_file_with_hash_in_tree(
        url,
        destination_path,
        expected_sha256,
        crate::progress::DOWNLOAD_INDENT,
        None,
    )
}

fn ghcr_auth_headers(url: &str) -> &'static [(&'static str, &'static str)] {
    if url.contains("ghcr.io/v2/homebrew/") {
        &[("Authorization", "Bearer QQ==")]
    } else {
        &[]
    }
}

fn part_path_for(destination_path: &Path) -> PathBuf {
    destination_path.with_extension(format!(
        "{}.part",
        destination_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("bin")
    ))
}

/// Downloads a file within a tree layout with a specified indent and optional `TreeTranscript`.
/// Automatically attaches `Authorization: Bearer QQ==` when fetching Homebrew GHCR bottle blobs.
pub fn download_file_with_hash_in_tree(
    url: &str,
    destination_path: &Path,
    expected_sha256: Option<&str>,
    indent: &'static str,
    transcript: Option<&mut crate::progress::TreeTranscript>,
) -> Result<(String, crate::progress::DownloadSummary), String> {
    download_file_with_headers_in_tree(
        url,
        destination_path,
        expected_sha256,
        ghcr_auth_headers(url),
        indent,
        transcript,
    )
}

pub fn download_file_with_headers_in_tree(
    url: &str,
    destination_path: &Path,
    expected_sha256: Option<&str>,
    extra_headers: &[(&str, &str)],
    indent: &'static str,
    transcript: Option<&mut crate::progress::TreeTranscript>,
) -> Result<(String, crate::progress::DownloadSummary), String> {
    if let Some(parent) = destination_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create download directory: {}", e))?;
    }

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| format!("Failed to create download client: {}", e))?;

    let mut req = client
        .get(url)
        .header("User-Agent", "rorys-package-manager-cli");
    for (k, v) in extra_headers {
        req = req.header(*k, *v);
    }
    let mut response = req
        .send()
        .map_err(|e| format!("Download request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!(
            "Server returned HTTP error code: {}",
            response.status()
        ));
    }

    let total_bytes = response.content_length();
    let mut progress = crate::progress::DownloadProgress::with_tree(total_bytes, indent, transcript);

    let part_path = part_path_for(destination_path);

    let mut dest_file = File::create(&part_path)
        .map_err(|e| format!("Failed to create local staging file: {}", e))?;

    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 32768];

    loop {
        let bytes_read = response
            .read(&mut buffer)
            .map_err(|e| format!("Stream read error: {}", e))?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
        dest_file
            .write_all(&buffer[..bytes_read])
            .map_err(|e| format!("Stream write error: {}", e))?;
        progress.update(bytes_read);
    }

    let summary = progress.finish();

    let calculated_hash = format!("{:x}", hasher.finalize());

    if let Some(expected) = expected_sha256 {
        if !calculated_hash.eq_ignore_ascii_case(expected) {
            let _ = std::fs::remove_file(&part_path);
            return Err(format!(
                "SHA-256 integrity check failed!\n  Expected:   {}\n  Calculated: {}\nDeleted corrupt file.",
                expected, calculated_hash
            ));
        }
    }

    std::fs::rename(&part_path, destination_path)
        .map_err(|e| format!("Failed to finalize downloaded file: {}", e))?;

    Ok((calculated_hash, summary))
}

/// Streams bytes from `reader` into a `.part` staging file while computing SHA-256 in a single
/// pass, reports `(downloaded_bytes, total_bytes)` via `on_progress`, verifies `expected_sha256`,
/// and atomically renames the `.part` file to `destination_path`.
pub(crate) fn stream_reader_to_file_with_hash_callback<R, F>(
    mut reader: R,
    total_bytes: Option<u64>,
    destination_path: &Path,
    expected_sha256: Option<&str>,
    mut on_progress: F,
) -> Result<(String, u64, Option<u64>, Duration), String>
where
    R: Read,
    F: FnMut(u64, Option<u64>),
{
    if let Some(parent) = destination_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create download directory: {}", e))?;
    }

    let part_path = part_path_for(destination_path);
    let mut dest_file = File::create(&part_path)
        .map_err(|e| format!("Failed to create local staging file: {}", e))?;

    let start_time = Instant::now();
    on_progress(0, total_bytes);

    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 32768];
    let mut downloaded_bytes: u64 = 0;

    loop {
        let bytes_read = match reader.read(&mut buffer) {
            Ok(n) => n,
            Err(e) => {
                drop(dest_file);
                let _ = std::fs::remove_file(&part_path);
                return Err(format!("Stream read error: {}", e));
            }
        };
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
        if let Err(e) = dest_file.write_all(&buffer[..bytes_read]) {
            drop(dest_file);
            let _ = std::fs::remove_file(&part_path);
            return Err(format!("Stream write error: {}", e));
        }
        downloaded_bytes += bytes_read as u64;
        on_progress(downloaded_bytes, total_bytes);
    }

    if let Err(e) = dest_file.flush() {
        drop(dest_file);
        let _ = std::fs::remove_file(&part_path);
        return Err(format!("Stream write error: {}", e));
    }
    drop(dest_file);

    let calculated_hash = format!("{:x}", hasher.finalize());

    if let Some(expected) = expected_sha256 {
        if !calculated_hash.eq_ignore_ascii_case(expected) {
            let _ = std::fs::remove_file(&part_path);
            return Err(format!(
                "SHA-256 integrity check failed!\n  Expected:   {}\n  Calculated: {}\nDeleted corrupt file.",
                expected, calculated_hash
            ));
        }
    }

    if let Err(e) = std::fs::rename(&part_path, destination_path) {
        let _ = std::fs::remove_file(&part_path);
        return Err(format!("Failed to finalize downloaded file: {}", e));
    }

    Ok((calculated_hash, downloaded_bytes, total_bytes, start_time.elapsed()))
}

/// Streams a URL to `destination_path` with custom headers and single-pass SHA-256 verification,
/// reporting progress updates through `on_progress` without writing directly to stdout.
pub fn download_file_with_headers_callback<F>(
    url: &str,
    destination_path: &Path,
    expected_sha256: Option<&str>,
    extra_headers: &[(&str, &str)],
    on_progress: F,
) -> Result<(String, u64, Option<u64>, Duration), String>
where
    F: FnMut(u64, Option<u64>),
{
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| format!("Failed to create download client: {}", e))?;

    let mut req = client
        .get(url)
        .header("User-Agent", "rorys-package-manager-cli");
    for (k, v) in extra_headers {
        req = req.header(*k, *v);
    }
    let response = req
        .send()
        .map_err(|e| format!("Download request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!(
            "Server returned HTTP error code: {}",
            response.status()
        ));
    }

    let total_bytes = response.content_length();
    stream_reader_to_file_with_hash_callback(
        response,
        total_bytes,
        destination_path,
        expected_sha256,
        on_progress,
    )
}

/// Streams a URL to `destination_path` with single-pass SHA-256 verification and progress callbacks,
/// automatically attaching Homebrew GHCR bearer auth headers when needed.
pub fn download_file_with_hash_callback<F>(
    url: &str,
    destination_path: &Path,
    expected_sha256: Option<&str>,
    on_progress: F,
) -> Result<(String, u64, Option<u64>, Duration), String>
where
    F: FnMut(u64, Option<u64>),
{
    download_file_with_headers_callback(
        url,
        destination_path,
        expected_sha256,
        ghcr_auth_headers(url),
        on_progress,
    )
}

/// Backwards-compatible download without explicit expected hash.
#[allow(dead_code)]
pub fn download_file(url: &str, destination_path: &Path) -> Result<(), String> {
    download_file_with_hash(url, destination_path, None).map(|_| ())
}

#[derive(Debug, Clone)]
pub struct HomebrewCaskInfo {
    pub token: String,
    pub name: String,
    pub desc: Option<String>,
    pub homepage: Option<String>,
    pub version: String,
    pub bundle_name: String,
    pub suite_dir: Option<String>,
    pub extra_bundles: Vec<String>,
    pub cli_binaries: Vec<CaskBinary>,
    pub font_files: Vec<String>,
    pub download_url: String,
    pub sha256: Option<String>,
    pub conflicts: Vec<String>,
    pub disabled: bool,
    pub disable_reason: Option<String>,
}

impl HomebrewCaskInfo {
    /// Returns true when this cask installs font artifacts directly without a GUI app bundle/suite.
    pub fn is_font_cask(&self) -> bool {
        !self.font_files.is_empty() && self.suite_dir.is_none() && self.bundle_name.is_empty()
    }
}

fn is_safe_relative_subpath(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') || rel.contains("#{") {
        return false;
    }
    let mut has_component = false;
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(_) => has_component = true,
            _ => return false,
        }
    }
    has_component
}

fn parse_single_cask_binary(raw_src: &str, raw_target: Option<&str>) -> Option<CaskBinary> {
    let trimmed = raw_src.trim();
    let rel_src = if let Some(rest) = trimmed.strip_prefix("#{appdir}/") {
        rest.trim_start_matches('/')
    } else if let Some(rest) = trimmed.strip_prefix("/Applications/") {
        rest.trim_start_matches('/')
    } else {
        return None;
    };

    if !is_safe_relative_subpath(rel_src) {
        return None;
    }

    let target = if let Some(t) = raw_target {
        let trimmed_t = t.trim();
        if Path::new(trimmed_t)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return None;
        }
        clean_artifact_name(trimmed_t)
    } else {
        clean_artifact_name(rel_src)
    };

    if target.is_empty() || target.contains('/') || target.contains('\\') {
        return None;
    }

    Some(CaskBinary {
        source: rel_src.to_string(),
        target,
    })
}

fn clean_artifact_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_apps = trimmed.strip_prefix("/Applications/").unwrap_or(trimmed);
    let clean_slashes = without_apps.trim_matches('/');
    let segment = clean_slashes.rsplit('/').next().unwrap_or("").trim();
    if segment.is_empty() || segment == "." || segment == ".." {
        String::new()
    } else {
        segment.to_string()
    }
}

pub fn parse_cask_json_value(val: &serde_json::Value) -> Result<HomebrewCaskInfo, String> {
    let token = val
        .get("token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let name = val
        .get("name")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|v| v.as_str())
        .unwrap_or(&token)
        .to_string();

    let desc = val
        .get("desc")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let homepage = val
        .get("homepage")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let version = val
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let disabled = val
        .get("disabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let disable_reason = val
        .get("disable_reason")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    // Extract suite_dir, all app bundles, cli_binaries, and font_files from artifacts
    let mut suite_dir: Option<String> = None;
    let mut app_bundles: Vec<String> = Vec::new();
    let mut cli_binaries: Vec<CaskBinary> = Vec::new();
    let mut font_files: Vec<String> = Vec::new();
    let mut push_unique_app = |raw: &str| {
        let cleaned = clean_artifact_name(raw);
        if cleaned.is_empty() {
            return;
        }
        if !app_bundles
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&cleaned))
        {
            app_bundles.push(cleaned);
        }
    };
    let mut push_unique_binary = |bin: CaskBinary| {
        if !cli_binaries
            .iter()
            .any(|existing| existing.target.eq_ignore_ascii_case(&bin.target))
        {
            cli_binaries.push(bin);
        }
    };
    let mut push_unique_font = |raw: &str| {
        let cleaned = clean_artifact_name(raw);
        if cleaned.is_empty() {
            return;
        }
        if !font_files
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&cleaned))
        {
            font_files.push(cleaned);
        }
    };

    if let Some(artifacts) = val.get("artifacts").and_then(|v| v.as_array()) {
        for art in artifacts {
            if let Some(suite_val) = art.get("suite") {
                let raw_suite = if let Some(arr) = suite_val.as_array() {
                    arr.get(1)
                        .and_then(|v| v.get("target"))
                        .and_then(|v| v.as_str())
                        .or_else(|| arr.first().and_then(|v| v.as_str()))
                } else {
                    suite_val.as_str()
                };
                if let Some(raw) = raw_suite {
                    let cleaned = clean_artifact_name(raw);
                    if !cleaned.is_empty() && suite_dir.is_none() {
                        suite_dir = Some(cleaned);
                    }
                }
            }

            if let Some(app_val) = art.get("app").and_then(|v| v.as_array()) {
                if let Some(target) = app_val
                    .get(1)
                    .and_then(|v| v.get("target"))
                    .and_then(|v| v.as_str())
                {
                    push_unique_app(target);
                } else {
                    for item in app_val {
                        if let Some(s) = item.as_str() {
                            push_unique_app(s);
                        }
                    }
                }
            }

            if let Some(bin_val) = art.get("binary").and_then(|v| v.as_array()) {
                if let Some(target) = bin_val
                    .get(1)
                    .and_then(|v| v.get("target"))
                    .and_then(|v| v.as_str())
                {
                    if let Some(src) = bin_val.first().and_then(|v| v.as_str()) {
                        if let Some(bin) = parse_single_cask_binary(src, Some(target)) {
                            push_unique_binary(bin);
                        }
                    }
                } else {
                    for item in bin_val {
                        if let Some(src) = item.as_str() {
                            if let Some(bin) = parse_single_cask_binary(src, None) {
                                push_unique_binary(bin);
                            }
                        }
                    }
                }
            }

            if let Some(font_val) = art.get("font").and_then(|v| v.as_array()) {
                if let Some(target) = font_val
                    .get(1)
                    .and_then(|v| v.get("target"))
                    .and_then(|v| v.as_str())
                {
                    push_unique_font(target);
                } else {
                    for item in font_val {
                        if let Some(s) = item.as_str() {
                            push_unique_font(s);
                        }
                    }
                }
            }
        }
    }

    let (bundle_name, extra_bundles) = if !app_bundles.is_empty() {
        let primary = app_bundles.remove(0);
        (primary, app_bundles)
    } else if suite_dir.is_some() || !font_files.is_empty() {
        (String::new(), Vec::new())
    } else {
        let fallback = if name.ends_with(".app") {
            name.clone()
        } else {
            format!("{}.app", name)
        };
        (fallback, Vec::new())
    };

    let arch = detect_mac_architecture();
    let default_url = val.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let default_sha = val
        .get("sha256")
        .and_then(|v| v.as_str())
        .filter(|s| *s != "no_check")
        .map(|s| s.to_string());

    let (download_url, sha256) = if arch == "arm64" {
        (default_url, default_sha)
    } else {
        let mut x86_url = default_url;
        let mut x86_sha = default_sha;

        if let Some(variations) = val.get("variations").and_then(|v| v.as_object()) {
            for (key, var) in variations {
                if !key.starts_with("arm64") {
                    if let Some(u) = var.get("url").and_then(|v| v.as_str()) {
                        x86_url = u.to_string();
                    }
                    if let Some(s) = var
                        .get("sha256")
                        .and_then(|v| v.as_str())
                        .filter(|s| *s != "no_check")
                    {
                        x86_sha = Some(s.to_string());
                    }
                    break;
                }
            }
        }
        (x86_url, x86_sha)
    };

    let mut conflicts = Vec::new();
    if let Some(conf_casks) = val
        .get("conflicts_with")
        .and_then(|v| v.get("cask"))
        .and_then(|v| v.as_array())
    {
        for c in conf_casks {
            if let Some(s) = c.as_str() {
                conflicts.push(s.to_string());
            }
        }
    }

    Ok(HomebrewCaskInfo {
        token,
        name,
        desc,
        homepage,
        version,
        bundle_name,
        suite_dir,
        extra_bundles,
        cli_binaries,
        font_files,
        download_url,
        sha256,
        conflicts,
        disabled,
        disable_reason,
    })
}

pub fn try_fetch_homebrew_cask_info(cask: &str) -> Result<Option<HomebrewCaskInfo>, String> {
    let clean_cask = cask.trim().to_lowercase();
    let url = format!("https://formulae.brew.sh/api/cask/{}.json", clean_cask);
    let client = build_client()?;

    let response = client
        .get(&url)
        .header("User-Agent", "rorys-package-manager-cli")
        .send()
        .map_err(|e| format!("Failed to request Homebrew Cask API: {}", e))?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!(
            "Homebrew Cask API returned HTTP status {}: {}",
            response.status(),
            clean_cask
        ));
    }

    let val: serde_json::Value = response
        .json()
        .map_err(|e| format!("Failed to parse Homebrew Cask JSON for '{}': {}", clean_cask, e))?;

    parse_cask_json_value(&val).map(Some)
}

pub fn fetch_homebrew_cask_info(cask: &str) -> Result<HomebrewCaskInfo, String> {
    match try_fetch_homebrew_cask_info(cask)? {
        Some(info) => Ok(info),
        None => Err(format!("Homebrew cask '{}' not found (404)", cask.trim().to_lowercase())),
    }
}

fn parse_github_raw_symlink_target(body: &str) -> Option<&str> {
    let trimmed = body.trim();
    if trimmed.is_empty()
        || trimmed.contains('\n')
        || trimmed.contains('\r')
        || trimmed.contains('=')
        || !trimmed.ends_with(".toml")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return None;
    }
    Some(trimmed)
}

fn fetch_raw_github_url_once(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<Option<String>, String> {
    let response = client
        .get(url)
        .header("User-Agent", "rorys-package-manager-cli")
        .send()
        .map_err(|e| format!("Network request failed: {}", e))?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!("GitHub raw returned HTTP status: {}", response.status()));
    }

    let body = response.text().map_err(|e| e.to_string())?;
    Ok(Some(body))
}

fn fetch_raw_github_url(client: &reqwest::blocking::Client, url: &str) -> Result<Option<String>, String> {
    let Some(body) = fetch_raw_github_url_once(client, url)? else {
        return Ok(None);
    };

    if let Some(target_file) = parse_github_raw_symlink_target(&body) {
        if let Some((parent, _)) = url.rsplit_once('/') {
            let resolved = format!("{}/{}", parent, target_file);
            let Some(target_body) = fetch_raw_github_url_once(client, &resolved)? else {
                return Ok(None);
            };
            if parse_github_raw_symlink_target(&target_body).is_some() {
                return Ok(None);
            }
            return Ok(Some(target_body));
        }
        return Ok(None);
    }

    Ok(Some(body))
}

/// Fetches native RPM recipes from GitHub raw across `recipes/rpm/app/`, `recipes/rpm/tool/`,
/// and legacy `recipes/rpm/`. Returns all matching `(PackageType, raw_toml)` entries.
pub fn fetch_raw_github_recipes(
    query: &str,
    filter: Option<PackageType>,
) -> Result<Vec<(PackageType, String)>, String> {
    let clean = query.trim().to_lowercase();
    let client = build_client()?;
    let base = "https://raw.githubusercontent.com/Rory-Miley/rorys-package-manager/master/recipes/rpm";
    let mut results = Vec::new();

    if filter.map_or(true, |t| t == PackageType::App) {
        let app_url = format!("{}/app/{}.toml", base, clean);
        if let Some(body) = fetch_raw_github_url(&client, &app_url)? {
            results.push((PackageType::App, body));
        } else {
            let legacy_url = format!("{}/{}.toml", base, clean);
            if let Some(body) = fetch_raw_github_url(&client, &legacy_url)? {
                results.push((PackageType::App, body));
            }
        }
    }

    if filter.map_or(true, |t| t == PackageType::Tool) {
        let tool_url = format!("{}/tool/{}.toml", base, clean);
        if let Some(body) = fetch_raw_github_url(&client, &tool_url)? {
            results.push((PackageType::Tool, body));
        }
    }

    if filter.map_or(true, |t| t == PackageType::Font) {
        let font_url = format!("{}/font/{}.toml", base, clean);
        if let Some(body) = fetch_raw_github_url(&client, &font_url)? {
            results.push((PackageType::Font, body));
        }
    }

    Ok(results)
}

#[allow(dead_code)]
pub fn fetch_raw_github_recipe(query: &str) -> Result<Option<String>, String> {
    Ok(fetch_raw_github_recipes(query, None)?
        .into_iter()
        .next()
        .map(|(_, body)| body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pick_mac_download_url_librewolf_codeberg() {
        let assets = vec![
            ("librewolf-156.0.1-1-linux-arm64-appimage.AppImage", "https://example.com/appimage"),
            ("librewolf-156.0.1-1-linux-arm64-deb.deb", "https://example.com/deb"),
            ("librewolf-156.0.1-1-linux-arm64-package.tar.xz", "https://example.com/linux-arm64-tar"),
            ("librewolf-156.0.1-1-linux-x86_64-package.tar.xz", "https://example.com/linux-x86-tar"),
            ("librewolf-156.0.1-1-macos-arm64-package.dmg", "https://example.com/macos-arm64-dmg"),
            ("librewolf-156.0.1-1-macos-x86_64-package.dmg", "https://example.com/macos-x86-dmg"),
            ("librewolf-156.0.1-1-windows-arm64-package.zip", "https://example.com/win-zip"),
            ("sha256sums.txt", "https://example.com/sha256sums"),
        ];

        let result = pick_mac_download_url(assets, "librewolf/bsys6", None);
        assert!(result.is_ok());
        let selected_url = result.unwrap();

        if detect_mac_architecture() == "arm64" {
            assert_eq!(selected_url, "https://example.com/macos-arm64-dmg");
        } else {
            assert_eq!(selected_url, "https://example.com/macos-x86-dmg");
        }
    }

    #[test]
    fn test_pick_mac_download_url_rejects_generic_tarballs() {
        let assets = vec![
            ("qbittorrent-5.2.4.tar.xz", "https://example.com/source.tar.xz"),
            ("qbittorrent-5.2.4.tar.xz.asc", "https://example.com/source.tar.xz.asc"),
            ("qbittorrent-5.2.4_x86_64.AppImage", "https://example.com/appimage"),
        ];

        let result = pick_mac_download_url(assets, "qbittorrent/qBittorrent", None);
        assert!(result.is_err());
    }

    #[test]
    fn test_pick_mac_download_url_prefers_dmg_over_zip_and_tar() {
        let current_arch = detect_mac_architecture();
        let dmg_name = format!("app-macos-{}.dmg", current_arch);
        let zip_name = format!("app-macos-{}.zip", current_arch);
        let tar_name = format!("app-macos-{}.tar.gz", current_arch);

        let assets = vec![
            (tar_name.as_str(), "https://example.com/app.tar.gz"),
            (zip_name.as_str(), "https://example.com/app.zip"),
            (dmg_name.as_str(), "https://example.com/app.dmg"),
        ];

        let result = pick_mac_download_url(assets, "owner/repo", None);
        assert_eq!(result.unwrap(), "https://example.com/app.dmg");
    }

    #[test]
    fn test_parse_cask_json_value() {
        let json_str = r#"{
            "token": "vlc",
            "name": ["VLC media player"],
            "desc": "Multimedia player",
            "homepage": "https://www.videolan.org/vlc/",
            "url": "https://get.videolan.org/vlc/3.0.24/macosx/vlc-3.0.24-arm64.dmg",
            "version": "3.0.24",
            "sha256": "64a89d93cdd30b0e97131743e246373db82d6826ea882d265d46d74b136da2b7",
            "artifacts": [
                {"app": ["VLC.app"]}
            ],
            "conflicts_with": {"cask": ["vlc@nightly"]}
        }"#;

        let val: serde_json::Value = serde_json::from_str(json_str).unwrap();
        let info = parse_cask_json_value(&val).unwrap();

        assert_eq!(info.token, "vlc");
        assert_eq!(info.name, "VLC media player");
        assert_eq!(info.bundle_name, "VLC.app");
        assert_eq!(info.suite_dir, None);
        assert!(info.extra_bundles.is_empty());
        assert_eq!(info.version, "3.0.24");
        assert_eq!(info.conflicts, vec!["vlc@nightly"]);
    }

    #[test]
    fn test_parse_cask_json_suite() {
        let json_str = r#"{
            "token": "kicad",
            "name": ["KiCad"],
            "desc": "Electronics design automation suite",
            "homepage": "https://kicad.org/",
            "url": "https://downloads.kicad.org/kicad/macos/explore/10.0/kicad-unified-universal-10.0.8.dmg",
            "version": "10.0.8",
            "sha256": "deadbeef",
            "artifacts": [
                {"suite": ["KiCad", {"target": "KiCad"}]},
                {"artifact": ["demos", {"target": "/Library/Application Support/kicad/demos"}]}
            ]
        }"#;

        let val: serde_json::Value = serde_json::from_str(json_str).unwrap();
        let info = parse_cask_json_value(&val).unwrap();
        assert_eq!(info.token, "kicad");
        assert_eq!(info.suite_dir.as_deref(), Some("KiCad"));
        assert!(info.bundle_name.is_empty());
        assert!(info.extra_bundles.is_empty());
    }

    #[test]
    fn test_parse_cask_json_multi_app() {
        let json_str = r#"{
            "token": "multi-tool",
            "name": ["MultiTool"],
            "url": "https://example.com/multi.dmg",
            "version": "2.1.0",
            "sha256": "no_check",
            "artifacts": [
                {"app": ["MainApp.app"]},
                {"app": ["RawHelper.app", {"target": "/Applications/RenamedHelper.app"}]},
                {"app": ["First.app", "Second.app"]}
            ]
        }"#;

        let val: serde_json::Value = serde_json::from_str(json_str).unwrap();
        let info = parse_cask_json_value(&val).unwrap();
        assert_eq!(info.suite_dir, None);
        assert_eq!(info.bundle_name, "MainApp.app");
        assert_eq!(
            info.extra_bundles,
            vec!["RenamedHelper.app", "First.app", "Second.app"]
        );
        assert_eq!(info.sha256, None);
    }

    #[test]
    fn test_parse_cask_json_cli_binaries() {
        let json_str = r##"{
            "token": "cli-test",
            "name": ["CliTest"],
            "url": "https://example.com/clitest.dmg",
            "version": "1.0.0",
            "sha256": "abc123",
            "artifacts": [
                {"app": ["CliTest.app"]},
                {"binary": ["#{appdir}/Ghostty.app/Contents/MacOS/ghostty"]},
                {"binary": ["#{appdir}/Visual Studio Code.app/Contents/Resources/app/bin/code", {"target": "code"}]},
                {"binary": ["#{appdir}/Foo.app/Contents/MacOS/cli", {"target": "#{HOMEBREW_PREFIX}/bin/mycli"}]},
                {"binary": ["#{staged_path}/betterdisplaycli.wrapper.sh"]},
                {"binary": ["#{appdir}/../etc/passwd"]},
                {"binary": ["#{appdir}/Duplicate.app/Contents/MacOS/CODE", {"target": "CODE"}]}
            ]
        }"##;

        let val: serde_json::Value = serde_json::from_str(json_str).unwrap();
        let info = parse_cask_json_value(&val).unwrap();
        assert_eq!(
            info.cli_binaries,
            vec![
                CaskBinary {
                    source: "Ghostty.app/Contents/MacOS/ghostty".to_string(),
                    target: "ghostty".to_string(),
                },
                CaskBinary {
                    source: "Visual Studio Code.app/Contents/Resources/app/bin/code".to_string(),
                    target: "code".to_string(),
                },
                CaskBinary {
                    source: "Foo.app/Contents/MacOS/cli".to_string(),
                    target: "mycli".to_string(),
                },
            ]
        );
    }

    #[test]
    fn test_parse_github_raw_symlink_target() {
        assert_eq!(
            parse_github_raw_symlink_target("chromium-snapshot.toml"),
            Some("chromium-snapshot.toml")
        );
        assert_eq!(
            parse_github_raw_symlink_target("chromium.toml\n"),
            Some("chromium.toml")
        );
        assert!(parse_github_raw_symlink_target(
            "name = \"Chromium\"\n[source]\ntype = \"github_release\""
        )
        .is_none());
        assert!(parse_github_raw_symlink_target("../evil.toml").is_none());
        assert!(parse_github_raw_symlink_target("sub/file.toml").is_none());
        assert!(parse_github_raw_symlink_target("").is_none());
    }

    #[test]
    fn test_stream_reader_to_file_with_hash_callback_verifies_and_cleans_part() {
        let tmp = tempfile::tempdir().unwrap();
        let payload = b"hello concurrent rpm streaming download";
        let expected_sha = format!("{:x}", Sha256::digest(payload));

        let ok_dest = tmp.path().join("nested/ok.tar.gz");
        let ok_part = part_path_for(&ok_dest);
        let mut updates = Vec::new();
        let (hash, bytes, total, _elapsed) = stream_reader_to_file_with_hash_callback(
            std::io::Cursor::new(payload),
            Some(payload.len() as u64),
            &ok_dest,
            Some(&expected_sha),
            |dl, tot| updates.push((dl, tot)),
        )
        .unwrap();

        assert_eq!(hash, expected_sha);
        assert_eq!(bytes, payload.len() as u64);
        assert_eq!(total, Some(payload.len() as u64));
        assert_eq!(updates.first().copied(), Some((0, Some(payload.len() as u64))));
        assert_eq!(
            updates.last().copied(),
            Some((payload.len() as u64, Some(payload.len() as u64)))
        );
        assert_eq!(std::fs::read(&ok_dest).unwrap(), payload);
        assert!(!ok_part.exists());

        // Mismatch removes .part and leaves final destination absent
        let bad_dest = tmp.path().join("bad.tar.gz");
        let bad_part = part_path_for(&bad_dest);
        let err = stream_reader_to_file_with_hash_callback(
            std::io::Cursor::new(payload),
            Some(payload.len() as u64),
            &bad_dest,
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
            |_, _| {},
        )
        .unwrap_err();
        assert!(err.contains("SHA-256 integrity check failed"));
        assert!(!bad_dest.exists());
        assert!(!bad_part.exists());
    }

    #[test]
    fn test_parse_cask_json_font() {
        let val = serde_json::json!({
            "token": "font-0xproto-nerd-font",
            "name": ["0xProto Nerd Font"],
            "desc": "Developer targeted font",
            "homepage": "https://github.com/ryanoasis/nerd-fonts",
            "version": "3.5.1",
            "url": "https://github.com/ryanoasis/nerd-fonts/releases/download/v3.5.1/0xProto.tar.xz",
            "sha256": "deadbeef",
            "artifacts": [
                {
                    "font": [
                        "0xProtoNerdFont-Regular.ttf",
                        "0xProtoNerdFont-Bold.ttf"
                    ]
                },
                {
                    "font": [
                        "nested/0xProtoNerdFont-Italic.ttf",
                        { "target": "0xProtoNerdFont-Italic.ttf" }
                    ]
                }
            ]
        });

        let info = parse_cask_json_value(&val).unwrap();
        assert!(info.is_font_cask());
        assert!(info.bundle_name.is_empty());
        assert!(info.suite_dir.is_none());
        assert_eq!(
            info.font_files,
            vec![
                "0xProtoNerdFont-Regular.ttf",
                "0xProtoNerdFont-Bold.ttf",
                "0xProtoNerdFont-Italic.ttf"
            ]
        );
    }
}

