use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::cache::{self, CachedApp, UpdateCache};
use crate::cli;
use crate::config::{self, HomebrewTrack};
use crate::formula;
use crate::installer;
use crate::local;
use crate::network::{self, HomebrewCaskInfo};
use crate::paths;
use crate::recipe::{self, CaskBinary, PackageType, Recipe, RecipeOrigin};
use crate::tool_installer;
use crate::version::{self, VersionComparison};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrateScope {
    Prompt,
    Apps,
    Tools,
    Fonts,
    Both,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonRelocatableAction {
    Patch,
    Skip,
    InstallUnpatched,
}

/// Parses the interactive prompt response for `[non-relocatable prefix]` tools.
pub fn parse_non_relocatable_choice(input: &str) -> Result<NonRelocatableAction, String> {
    match input.trim().to_ascii_lowercase().as_str() {
        "1" | "p" | "patch" => Ok(NonRelocatableAction::Patch),
        "" | "2" | "s" | "skip" => Ok(NonRelocatableAction::Skip),
        "3" | "u" | "keep" | "unpatched" => Ok(NonRelocatableAction::InstallUnpatched),
        other => Err(format!(
            "Invalid choice '{}'. Expected 1 (patch), 2 (skip), or 3 (install without patching).",
            other
        )),
    }
}

#[derive(Debug, Clone)]
pub struct MigrableCask {
    pub token: String,
    pub caskroom_path: PathBuf,
    pub caskroom_version: String,
    pub bundle_name: String,
    pub extra_bundles: Vec<String>,
    pub is_suite: bool,
    pub app_path: PathBuf,
    pub local_version: String,
    pub already_managed: bool,
    pub native_recipe_name: Option<String>,
}

#[derive(Debug, Clone)]
struct DiscoveredGuiArtifacts {
    primary_name: String,
    extra_bundles: Vec<String>,
    is_suite: bool,
}

#[derive(Debug, Clone)]
pub struct MigrableFont {
    pub token: String,
    pub caskroom_path: PathBuf,
    pub caskroom_version: String,
    pub font_files: Vec<String>,
    pub already_managed: bool,
    pub native_recipe_name: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FontDiscoveryResult {
    pub eligible: Vec<MigrableFont>,
    pub skipped: Vec<SkippedCask>,
}

#[derive(Debug, Clone)]
pub struct SkippedCask {
    pub token: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct DiscoveryResult {
    pub eligible: Vec<MigrableCask>,
    pub skipped: Vec<SkippedCask>,
}

#[derive(Debug, Clone, Default)]
pub struct MigrationOutcome {
    pub migrated: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct MigrableFormula {
    pub name: String,
    #[allow(dead_code)]
    pub cellar_path: PathBuf,
    pub version: String,
    #[allow(dead_code)]
    pub tap: String,
    #[allow(dead_code)]
    pub poured_from_bottle: bool,
    pub has_etc: bool,
    pub has_var: bool,
    pub has_service_plist: bool,
    pub reverse_dependents: Vec<String>,
    pub non_relocatable_components: Vec<String>,
    pub already_managed: bool,
}

#[derive(Debug, Clone)]
pub struct SkippedFormula {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct FormulaDiscoveryResult {
    pub eligible: Vec<MigrableFormula>,
    pub skipped: Vec<SkippedFormula>,
    pub dependency_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CutoverDecision {
    RunUninstall,
    SkipDevMode,
    SkipDryRun,
    SkipUnverified,
    SkipDependents(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellConfigMatch {
    pub file: PathBuf,
    pub line_number: usize,
    pub line: String,
    pub tool: String,
}

/// Detects the active Homebrew Caskroom directory on Apple Silicon or Intel macOS.
pub fn detect_caskroom_dir() -> Option<PathBuf> {
    for candidate in ["/opt/homebrew/Caskroom", "/usr/local/Caskroom"] {
        let p = PathBuf::from(candidate);
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

/// Detects the active Homebrew Cellar directory on Apple Silicon or Intel macOS.
pub fn detect_cellar_dir() -> Option<PathBuf> {
    for candidate in ["/opt/homebrew/Cellar", "/usr/local/Cellar"] {
        let p = PathBuf::from(candidate);
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

/// Finds the latest non-hidden version directory inside `<root>/<pkg>/`.
fn find_latest_version_dir(pkg_dir: &Path) -> Option<(String, PathBuf)> {
    let entries = fs::read_dir(pkg_dir).ok()?;
    let mut versions: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            versions.push((name, path));
        }
    }
    versions.sort_by(|a, b| version::Version::parse(&a.0).cmp(&version::Version::parse(&b.0)));
    versions.pop()
}

/// Discovers `.app` bundle(s) or a suite directory inside `<caskroom>/<token>/<ver>/`
/// whose target lives in `applications_dir` (e.g. `KiCad -> /Applications/KiCad`).
/// Auxiliary symlinks outside `applications_dir` (such as `demos -> /Library/...`) are ignored.
fn find_gui_artifacts_in_version_dir(
    ver_dir: &Path,
    applications_dir: &Path,
) -> Option<DiscoveredGuiArtifacts> {
    let mut entries: Vec<PathBuf> = fs::read_dir(ver_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort_by_key(|p| {
        p.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase()
    });

    let apps_canonical = fs::canonicalize(applications_dir).ok();
    let mut app_bundles: Vec<String> = Vec::new();
    let mut suite_candidate: Option<String> = None;

    for p in entries {
        let Some(name) = p.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }

        let is_symlink = fs::symlink_metadata(&p)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);

        if name.ends_with(".app") {
            let resolved_name = if is_symlink {
                fs::read_link(&p)
                    .ok()
                    .and_then(|t| t.file_name().and_then(|s| s.to_str()).map(str::to_string))
                    .filter(|t| t.ends_with(".app"))
                    .unwrap_or(name)
            } else {
                name
            };
            if !app_bundles
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&resolved_name))
            {
                app_bundles.push(resolved_name);
            }
            continue;
        }

        // Check for suite directory symlink pointing to `<applications_dir>/<SuiteName>`
        if suite_candidate.is_none() && is_symlink {
            if let Ok(raw_target) = fs::read_link(&p) {
                let target = if raw_target.is_absolute() {
                    raw_target
                } else {
                    ver_dir.join(raw_target)
                };
                if let Some(target_name) = target.file_name().and_then(|s| s.to_str()) {
                    let parent_matches = target
                        .parent()
                        .map(|par| {
                            par == applications_dir
                                || match (fs::canonicalize(par).ok(), apps_canonical.as_ref()) {
                                    (Some(a), Some(b)) => &a == b,
                                    _ => false,
                                }
                        })
                        .unwrap_or(false);

                    if parent_matches {
                        let candidate_in_apps = applications_dir.join(target_name);
                        let is_real_dir = fs::symlink_metadata(&candidate_in_apps)
                            .map(|m| !m.file_type().is_symlink() && m.is_dir())
                            .unwrap_or(false);
                        let has_real_app = is_real_dir
                            && local::find_apps_in_suite(&candidate_in_apps)
                                .into_iter()
                                .any(|app_p| {
                                    fs::symlink_metadata(&app_p)
                                        .map(|m| !m.file_type().is_symlink() && m.is_dir())
                                        .unwrap_or(false)
                                });
                        if has_real_app {
                            suite_candidate = Some(target_name.to_string());
                        }
                    }
                }
            }
        }
    }

    if !app_bundles.is_empty() {
        let primary_name = app_bundles.remove(0);
        Some(DiscoveredGuiArtifacts {
            primary_name,
            extra_bundles: app_bundles,
            is_suite: false,
        })
    } else {
        suite_candidate.map(|suite_name| DiscoveredGuiArtifacts {
            primary_name: suite_name,
            extra_bundles: Vec::new(),
            is_suite: true,
        })
    }
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_dir())
        .unwrap_or(false)
}

/// Scans `caskroom_dir` and classifies installed casks into eligible GUI `.app` bundles vs skipped entries.
pub fn discover_homebrew_casks(
    caskroom_dir: &Path,
    applications_dir: &Path,
    existing_recipes: &[Recipe],
    cache: &UpdateCache,
) -> Result<DiscoveryResult, String> {
    if !caskroom_dir.is_dir() {
        return Err(format!(
            "Homebrew Caskroom directory not found at {}",
            caskroom_dir.display()
        ));
    }

    let entries = fs::read_dir(caskroom_dir).map_err(|e| {
        format!(
            "Failed to read Homebrew Caskroom {}: {}",
            caskroom_dir.display(),
            e
        )
    })?;

    let mut result = DiscoveryResult::default();

    for entry in entries.flatten() {
        let token = entry.file_name().to_string_lossy().to_string();
        if token.starts_with('.') {
            continue;
        }
        let token_dir = entry.path();
        if !token_dir.is_dir() {
            continue;
        }

        let Some((caskroom_version, ver_dir)) = find_latest_version_dir(&token_dir) else {
            result.skipped.push(SkippedCask {
                token,
                reason: "No installed version directory in Caskroom".to_string(),
            });
            continue;
        };

        let Some(artifacts) = find_gui_artifacts_in_version_dir(&ver_dir, applications_dir) else {
            let (found_fonts, missing_fonts) =
                find_font_artifacts_in_version_dir(&ver_dir, &paths::fonts_dir());
            let reason = if token.starts_with("font-")
                || !found_fonts.is_empty()
                || !missing_fonts.is_empty()
            {
                "Font cask (use 'rpm migrate --fonts' to migrate fonts)".to_string()
            } else {
                "Not a GUI .app or app-suite cask (pkg or CLI cask)".to_string()
            };
            result.skipped.push(SkippedCask { token, reason });
            continue;
        };

        let app_path = applications_dir.join(&artifacts.primary_name);
        let Ok(app_meta) = fs::symlink_metadata(&app_path) else {
            result.skipped.push(SkippedCask {
                token,
                reason: format!(
                    "'{}' missing from {}",
                    artifacts.primary_name,
                    applications_dir.display()
                ),
            });
            continue;
        };

        if app_meta.file_type().is_symlink() || !app_meta.is_dir() {
            result.skipped.push(SkippedCask {
                token,
                reason: format!(
                    "'{}' in {} is a symlink or non-directory; skipping for safety",
                    artifacts.primary_name,
                    applications_dir.display()
                ),
            });
            continue;
        }

        let mut missing_or_unsafe_extra: Option<String> = None;
        for extra in &artifacts.extra_bundles {
            let extra_path = applications_dir.join(extra);
            if !extra_path.exists() {
                missing_or_unsafe_extra = Some(format!(
                    "'{}' missing from {}",
                    extra,
                    applications_dir.display()
                ));
                break;
            }
            if !is_real_dir(&extra_path) {
                missing_or_unsafe_extra = Some(format!(
                    "'{}' in {} is a symlink or non-directory; skipping for safety",
                    extra,
                    applications_dir.display()
                ));
                break;
            }
        }
        if let Some(reason) = missing_or_unsafe_extra {
            result.skipped.push(SkippedCask { token, reason });
            continue;
        }

        let bundle_name = artifacts.primary_name;
        let extra_bundles = artifacts.extra_bundles;
        let is_suite = artifacts.is_suite;

        let native_recipe_name = existing_recipes
            .iter()
            .find(|r| {
                r.package_type == PackageType::App
                    && matches!(r.origin(), RecipeOrigin::Rpm)
                    && (r.matches(&token)
                        || (!r.bundle_name.is_empty() && r.bundle_name.eq_ignore_ascii_case(&bundle_name))
                        || r.suite_dir
                            .as_ref()
                            .map(|s| s.eq_ignore_ascii_case(&bundle_name))
                            .unwrap_or(false))
            })
            .map(|r| r.name.clone());

        let stem = bundle_name.strip_suffix(".app").unwrap_or(&bundle_name);
        let already_managed = [
            native_recipe_name.as_deref(),
            Some(token.as_str()),
            Some(stem),
            Some(bundle_name.as_str()),
        ]
        .into_iter()
        .flatten()
        .any(|cand| {
            cache
                .find_by_type(cand, PackageType::App)
                .map(|c| c.managed)
                .unwrap_or(false)
        });

        let local_version = if is_suite {
            local::get_suite_version_at_path(&app_path)
        } else {
            local::get_bundle_version_at_path(&app_path)
        }
        .unwrap_or_else(|| caskroom_version.clone());

        result.eligible.push(MigrableCask {
            token,
            caskroom_path: token_dir,
            caskroom_version,
            bundle_name,
            extra_bundles,
            is_suite,
            app_path,
            local_version,
            already_managed,
            native_recipe_name,
        });
    }

    result.eligible.sort_by(|a, b| a.token.cmp(&b.token));
    result.skipped.sort_by(|a, b| a.token.cmp(&b.token));
    Ok(result)
}

fn collect_font_symlinks_in_dir(
    dir: &Path,
    fonts_dir: &Path,
    fonts_canonical: Option<&Path>,
    valid_files: &mut Vec<String>,
    invalid_files: &mut Vec<String>,
    depth: usize,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut sorted: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    sorted.sort();
    for p in sorted {
        let Some(fname) = p.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
            continue;
        };
        if fname.starts_with('.') {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            let Ok(raw_target) = fs::read_link(&p) else {
                continue;
            };
            let target = if raw_target.is_absolute() {
                raw_target
            } else {
                dir.join(raw_target)
            };
            let parent_matches = target
                .parent()
                .map(|par| {
                    par == fonts_dir
                        || match (fs::canonicalize(par).ok(), fonts_canonical) {
                            (Some(a), Some(b)) => a.as_path() == b,
                            _ => false,
                        }
                })
                .unwrap_or(false);
            if !parent_matches {
                continue;
            }
            let target_name = target
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&fname)
                .to_string();
            if !installer::is_font_filename(&target_name) {
                continue;
            }
            let in_fonts = fonts_dir.join(&target_name);
            let is_real_file = fs::symlink_metadata(&in_fonts)
                .map(|m| !m.file_type().is_symlink() && m.is_file())
                .unwrap_or(false);
            if is_real_file {
                if !valid_files
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case(&target_name))
                {
                    valid_files.push(target_name);
                }
            } else if !invalid_files
                .iter()
                .any(|e| e.eq_ignore_ascii_case(&target_name))
            {
                invalid_files.push(target_name);
            }
        } else if meta.is_dir() && depth < 1 {
            collect_font_symlinks_in_dir(
                &p,
                fonts_dir,
                fonts_canonical,
                valid_files,
                invalid_files,
                depth + 1,
            );
        }
    }
}

/// Discovers installed font basenames inside `<caskroom>/<token>/<ver>/` whose symlink targets
/// live in `fonts_dir`. Returns `(valid_regular_files, missing_or_unsafe_files)`.
pub fn find_font_artifacts_in_version_dir(
    ver_dir: &Path,
    fonts_dir: &Path,
) -> (Vec<String>, Vec<String>) {
    let fonts_canonical = fs::canonicalize(fonts_dir).ok();
    let mut valid = Vec::new();
    let mut invalid = Vec::new();
    collect_font_symlinks_in_dir(
        ver_dir,
        fonts_dir,
        fonts_canonical.as_deref(),
        &mut valid,
        &mut invalid,
        0,
    );
    (valid, invalid)
}

/// Scans `caskroom_dir` and discovers Homebrew font casks installed under `fonts_dir`.
pub fn discover_homebrew_fonts(
    caskroom_dir: &Path,
    fonts_dir: &Path,
    existing_recipes: &[Recipe],
    cache: &UpdateCache,
) -> Result<FontDiscoveryResult, String> {
    if !caskroom_dir.is_dir() {
        return Err(format!(
            "Homebrew Caskroom directory not found at {}",
            caskroom_dir.display()
        ));
    }

    let entries = fs::read_dir(caskroom_dir).map_err(|e| {
        format!(
            "Failed to read Homebrew Caskroom {}: {}",
            caskroom_dir.display(),
            e
        )
    })?;

    let mut result = FontDiscoveryResult::default();
    for entry in entries.flatten() {
        let token = entry.file_name().to_string_lossy().to_string();
        if token.starts_with('.') {
            continue;
        }
        let token_dir = entry.path();
        if !token_dir.is_dir() {
            continue;
        }
        let Some((caskroom_version, ver_dir)) = find_latest_version_dir(&token_dir) else {
            continue;
        };

        let (valid_files, invalid_files) = find_font_artifacts_in_version_dir(&ver_dir, fonts_dir);
        if valid_files.is_empty() && invalid_files.is_empty() {
            continue;
        }
        if !invalid_files.is_empty() {
            result.skipped.push(SkippedCask {
                token,
                reason: format!(
                    "Font file(s) missing or unsafe symlink in {}: {}",
                    fonts_dir.display(),
                    invalid_files.join(", ")
                ),
            });
            continue;
        }

        let native_recipe_name = existing_recipes
            .iter()
            .find(|r| {
                r.package_type == PackageType::Font
                    && matches!(r.origin(), RecipeOrigin::Rpm)
                    && r.matches(&token)
            })
            .map(|r| r.name.clone());

        let already_managed = [native_recipe_name.as_deref(), Some(token.as_str())]
            .into_iter()
            .flatten()
            .any(|cand| {
                cache
                    .find_by_type(cand, PackageType::Font)
                    .map(|c| c.managed)
                    .unwrap_or(false)
            });

        result.eligible.push(MigrableFont {
            token,
            caskroom_path: token_dir,
            caskroom_version,
            font_files: valid_files,
            already_managed,
            native_recipe_name,
        });
    }

    result.eligible.sort_by(|a, b| a.token.cmp(&b.token));
    result.skipped.sort_by(|a, b| a.token.cmp(&b.token));
    Ok(result)
}

/// Zero-copy adoption of a Homebrew font cask into `rpm` without modifying files in `fonts_dir`.
#[allow(clippy::too_many_arguments)]
pub fn migrate_font_in_dirs(
    font: &MigrableFont,
    cask_info: Option<&HomebrewCaskInfo>,
    native_recipe: Option<&Recipe>,
    track: HomebrewTrack,
    recipes_dir: &Path,
    fonts_dir: &Path,
    cache: &mut UpdateCache,
    dry_run: bool,
) -> Result<String, String> {
    if font.font_files.is_empty() {
        return Err(format!("No font files found for '{}'", font.token));
    }
    for fname in &font.font_files {
        let p = fonts_dir.join(fname);
        let meta = fs::symlink_metadata(&p).map_err(|_| {
            format!(
                "Font file {} no longer exists; aborting migration for '{}'.",
                p.display(),
                font.token
            )
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!(
                "Font file {} is a symlink or non-regular file; refusing to disown '{}'.",
                p.display(),
                font.token
            ));
        }
    }

    let (canonical_name, remote_version, download_url, sha256) = if let Some(nat) = native_recipe {
        let (r_ver, d_url, r_sha) = network::resolve_recipe_info(nat).unwrap_or_else(|_| {
            (
                font.caskroom_version.clone(),
                String::new(),
                nat.sha256.clone(),
            )
        });
        (nat.name.clone(), r_ver, d_url, r_sha)
    } else {
        let mut info = cask_info.cloned().ok_or_else(|| {
            format!(
                "Could not fetch metadata for '{}' from Homebrew Cask API (no local receipt JSON either); leaving Caskroom untouched.",
                font.token
            )
        })?;
        info.bundle_name.clear();
        info.suite_dir = None;
        info.extra_bundles.clear();
        if info.font_files.is_empty() {
            info.font_files = font.font_files.clone();
        }
        let toml_content = cli::generate_cask_recipe_toml(&info, track, false);
        if !dry_run {
            let font_recipe_dir = recipes_dir.join("homebrew").join("font");
            fs::create_dir_all(&font_recipe_dir).map_err(|e| {
                format!(
                    "Failed to create recipe dir {}: {}",
                    font_recipe_dir.display(),
                    e
                )
            })?;
            let recipe_path = font_recipe_dir.join(format!("{}.toml", info.token));
            fs::write(&recipe_path, &toml_content).map_err(|e| {
                format!(
                    "Failed to write recipe {}: {}",
                    recipe_path.display(),
                    e
                )
            })?;
        }
        (info.name, info.version, info.download_url, info.sha256)
    };

    let update_available = if remote_version.is_empty() {
        false
    } else {
        version::compare(&font.caskroom_version, &remote_version) == VersionComparison::UpdateAvailable
    };

    if !dry_run {
        cache.upsert_by_type(CachedApp {
            name: canonical_name.clone(),
            package_type: PackageType::Font,
            local_version: font.caskroom_version.clone(),
            remote_version,
            download_url,
            update_available,
            managed: true,
            sha256,
            installed_files: font.font_files.clone(),
            ..Default::default()
        });

        if font.caskroom_path.exists() {
            fs::remove_dir_all(&font.caskroom_path).map_err(|e| {
                format!(
                    "Adopted '{}' into rpm cache, but failed removing Homebrew Caskroom record {}: {}",
                    font.token,
                    font.caskroom_path.display(),
                    e
                )
            })?;
        }
    }

    Ok(canonical_name)
}

fn fetch_cask_info_for_migration(
    token: &str,
    caskroom_path: &Path,
    verbose: bool,
) -> (Option<HomebrewCaskInfo>, bool) {
    match network::try_fetch_homebrew_cask_info(token) {
        Ok(Some(info)) => (Some(info), false),
        Ok(None) => (load_local_cask_metadata(caskroom_path, token), true),
        Err(e) => {
            if verbose {
                eprintln!(
                    "  \x1b[90m(API lookup failed for {}: {}; checking local metadata)\x1b[0m",
                    token, e
                );
            }
            (load_local_cask_metadata(caskroom_path, token), false)
        }
    }
}

/// Interactive `rpm migrate --fonts` entrypoint for Homebrew font casks.
pub fn run_homebrew_font_migration(
    verbose: bool,
    dry_run: bool,
    track_override: Option<HomebrewTrack>,
) -> i32 {
    run_homebrew_font_migration_inner(verbose, dry_run, track_override, dry_run)
}

fn run_homebrew_font_migration_inner(
    verbose: bool,
    dry_run: bool,
    track_override: Option<HomebrewTrack>,
    print_dry_banner: bool,
) -> i32 {
    let Some(caskroom_dir) = detect_caskroom_dir() else {
        println!("\x1b[1;34m==>\x1b[0m No Homebrew Caskroom directory found (/opt/homebrew/Caskroom or /usr/local/Caskroom).");
        return 0;
    };

    if print_dry_banner {
        println!("\x1b[33m[Dry Run]\x1b[0m No files, recipes, cache, or Caskroom records will be modified.\n");
    }

    let existing_recipes = recipe::load_recipes().unwrap_or_default();
    let mut cache = match cache::load_cache_or_empty() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("\x1b[31mFailed to load cache:\x1b[0m {}", e);
            return 1;
        }
    };

    let fonts_dir = paths::fonts_dir();
    let discovery = match discover_homebrew_fonts(&caskroom_dir, &fonts_dir, &existing_recipes, &cache) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("\x1b[31mDiscovery failed:\x1b[0m {}", e);
            return 1;
        }
    };

    if discovery.eligible.is_empty() {
        println!(
            "\x1b[1;34m==>\x1b[0m No eligible Homebrew font casks found in {}.",
            caskroom_dir.display()
        );
        if verbose && !discovery.skipped.is_empty() {
            println!("    Skipped ({}):", discovery.skipped.len());
            for s in &discovery.skipped {
                println!("      • {} — {}", s.token, s.reason);
            }
        }
        return 0;
    }

    println!(
        "\x1b[1;34m==>\x1b[0m \x1b[1mDiscovered {} Homebrew-managed font(s) in {}:\x1b[0m",
        discovery.eligible.len(),
        caskroom_dir.display()
    );
    for (idx, f) in discovery.eligible.iter().enumerate() {
        let mut tags = Vec::new();
        if let Some(ref nat) = f.native_recipe_name {
            tags.push(format!("native recipe: {}", nat));
        }
        if f.already_managed {
            tags.push("already managed".to_string());
        }
        let suffix = if tags.is_empty() {
            String::new()
        } else {
            format!(" \x1b[90m[{}]\x1b[0m", tags.join(", "))
        };
        println!(
            "  [{:>2}] \x1b[1m{}\x1b[0m [\x1b[32m{}\x1b[0m] — \x1b[36m{} font file(s)\x1b[0m{}",
            idx + 1,
            f.token,
            f.caskroom_version,
            f.font_files.len(),
            suffix
        );
    }

    if !discovery.skipped.is_empty() && verbose {
        println!("\n  \x1b[90mSkipped {} font cask(s):\x1b[0m", discovery.skipped.len());
        for s in &discovery.skipped {
            println!("    \x1b[90m• {} — {}\x1b[0m", s.token, s.reason);
        }
    }

    print!("\nSelect fonts to migrate (e.g. 1, 3-5, 'all', or 'q' to cancel): ");
    let _ = std::io::stdout().flush();
    let mut selection_raw = String::new();
    if std::io::stdin().read_line(&mut selection_raw).is_err() {
        eprintln!("\x1b[31mFailed to read selection input.\x1b[0m");
        return 1;
    }

    let indices = match parse_selection_input(&selection_raw, discovery.eligible.len()) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("\x1b[31mError:\x1b[0m {}", e);
            return 1;
        }
    };

    if indices.is_empty() {
        println!("Migration cancelled.");
        return 0;
    }

    let effective_track = track_override.unwrap_or_else(|| {
        let cfg = config::Config::load_or_default();
        match cfg.homebrew.track {
            HomebrewTrack::Request => cli::prompt_user_for_track("migrated Homebrew fonts"),
            other => other,
        }
    });

    let recipes_dir = paths::recipes_dir();
    let mut outcome = MigrationOutcome {
        dry_run,
        ..Default::default()
    };

    println!();
    for idx in indices {
        let font = &discovery.eligible[idx];
        let native_recipe = font.native_recipe_name.as_deref().and_then(|nat_name| {
            existing_recipes
                .iter()
                .find(|r| r.package_type == PackageType::Font && r.name == nat_name)
        });

        let (cask_info, api_returned_404) = if native_recipe.is_some() {
            (None, false)
        } else {
            fetch_cask_info_for_migration(&font.token, &font.caskroom_path, verbose)
        };

        let cask_track = cask_info
            .as_ref()
            .map(|info| {
                select_migration_track(effective_track, api_returned_404, &info.download_url)
            })
            .unwrap_or(effective_track);

        match migrate_font_in_dirs(
            font,
            cask_info.as_ref(),
            native_recipe,
            cask_track,
            &recipes_dir,
            &fonts_dir,
            &mut cache,
            dry_run,
        ) {
            Ok(name) => {
                if !dry_run {
                    if let Err(e) = cache::save_cache(&cache) {
                        outcome.failed.push((font.token.clone(), e));
                        continue;
                    }
                }
                println!(
                    "  \x1b[32m✓\x1b[0m {} \x1b[1m{}\x1b[0m [{}]",
                    if dry_run { "Would migrate" } else { "Migrated" },
                    name,
                    font.caskroom_version
                );
                outcome.migrated.push(name);
            }
            Err(e) => {
                println!("  \x1b[31m✗\x1b[0m {}: {}", font.token, e);
                outcome.failed.push((font.token.clone(), e));
            }
        }
    }

    println!();
    if outcome.dry_run {
        println!(
            "\x1b[1;34m==>\x1b[0m Dry run complete: {} font(s) ready to migrate, {} error(s).",
            outcome.migrated.len(),
            outcome.failed.len()
        );
    } else {
        println!(
            "\x1b[1;34m==>\x1b[0m \x1b[32mMigrated {} font(s)\x1b[0m ({} error(s)). Run \x1b[1m{} list\x1b[0m or \x1b[1m{} update\x1b[0m to verify.",
            outcome.migrated.len(),
            outcome.failed.len(),
            paths::runner_cmd(),
            paths::runner_cmd()
        );
    }

    if outcome.failed.is_empty() { 0 } else { 1 }
}

/// Parses an interactive selection string like `"1, 3-5"`, `"all"`, or `"q"` into 0-based indices.
pub fn parse_selection_input(input: &str, max_count: usize) -> Result<Vec<usize>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("q")
        || trimmed.eq_ignore_ascii_case("quit")
        || trimmed.eq_ignore_ascii_case("c")
        || trimmed.eq_ignore_ascii_case("cancel")
    {
        return Ok(Vec::new());
    }
    if trimmed.eq_ignore_ascii_case("a") || trimmed.eq_ignore_ascii_case("all") {
        return Ok((0..max_count).collect());
    }

    let mut chosen = BTreeSet::new();
    for raw_part in trimmed.split([',', ' ']) {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start_s, end_s)) = part.split_once('-') {
            let start: usize = start_s
                .trim()
                .parse()
                .map_err(|_| format!("Invalid range start in '{}'", part))?;
            let end: usize = end_s
                .trim()
                .parse()
                .map_err(|_| format!("Invalid range end in '{}'", part))?;
            if start == 0 || end == 0 || start > end || end > max_count {
                return Err(format!(
                    "Selection range '{}' is out of bounds (1..={}).",
                    part, max_count
                ));
            }
            for idx in start..=end {
                chosen.insert(idx - 1);
            }
        } else {
            let num: usize = part
                .parse()
                .map_err(|_| format!("Invalid selection '{}'. Use numbers, ranges (1-3), 'all', or 'q'.", part))?;
            if num == 0 || num > max_count {
                return Err(format!(
                    "Selection '{}' is out of bounds (1..={}).",
                    num, max_count
                ));
            }
            chosen.insert(num - 1);
        }
    }

    Ok(chosen.into_iter().collect())
}

/// Attempts to read cached cask JSON metadata from `<caskroom>/<token>/.metadata/*/Casks/<token>.json`
/// as an offline/tap fallback when the public Homebrew Cask API returns 404.
pub fn load_local_cask_metadata(caskroom_path: &Path, token: &str) -> Option<HomebrewCaskInfo> {
    let meta_dir = caskroom_path.join(".metadata");
    if !meta_dir.is_dir() {
        return None;
    }

    fn find_json(dir: &Path, target_name: &str, depth: usize) -> Option<PathBuf> {
        if depth > 4 {
            return None;
        }
        for entry in fs::read_dir(dir).ok()?.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if let Some(found) = find_json(&p, target_name, depth + 1) {
                    return Some(found);
                }
            } else if p.file_name().and_then(|s| s.to_str()) == Some(target_name) {
                return Some(p);
            }
        }
        None
    }

    let json_path = find_json(&meta_dir, &format!("{}.json", token), 0)?;
    let raw = fs::read_to_string(json_path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let info = network::parse_cask_json_value(&val).ok()?;
    if info.token.is_empty() || info.download_url.is_empty() {
        return None;
    }
    Some(info)
}

#[derive(Debug, Clone)]
enum HomebrewCaskBinKind {
    CaskroomFile(PathBuf),
    AppBundleTarget(PathBuf),
}

#[derive(Debug, Clone)]
struct HomebrewCaskBinLink {
    name: String,
    hb_link_path: PathBuf,
    kind: HomebrewCaskBinKind,
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(out.components().next_back(), Some(Component::RootDir)) {
                    out.pop();
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    out
}

fn resolve_symlink_target(link_dir: &Path, raw_target: &Path) -> PathBuf {
    if raw_target.is_absolute() {
        normalize_lexical(raw_target)
    } else {
        normalize_lexical(&link_dir.join(raw_target))
    }
}

fn find_homebrew_cask_bin_links(
    caskroom_path: &Path,
    app_targets: &[PathBuf],
) -> Vec<HomebrewCaskBinLink> {
    let mut hits = Vec::new();
    let Some(prefix) = caskroom_path.parent().and_then(|c| c.parent()) else {
        return hits;
    };
    let bin_dir = prefix.join("bin");
    let norm_caskroom = normalize_lexical(caskroom_path);
    let norm_targets: Vec<PathBuf> = app_targets.iter().map(|p| normalize_lexical(p)).collect();

    if let Ok(entries) = fs::read_dir(&bin_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let Some(name) = p.file_name().and_then(|s| s.to_str()).map(|s| s.to_string()) else {
                continue;
            };
            if let Ok(raw_target) = fs::read_link(&p) {
                let resolved = resolve_symlink_target(&bin_dir, &raw_target);
                if resolved.starts_with(&norm_caskroom) {
                    hits.push(HomebrewCaskBinLink {
                        name,
                        hb_link_path: p,
                        kind: HomebrewCaskBinKind::CaskroomFile(resolved),
                    });
                } else if norm_targets.iter().any(|t| resolved.starts_with(t)) {
                    hits.push(HomebrewCaskBinLink {
                        name,
                        hb_link_path: p,
                        kind: HomebrewCaskBinKind::AppBundleTarget(resolved),
                    });
                }
            }
        }
    }
    hits.sort_by(|a, b| a.name.cmp(&b.name));
    hits
}

/// Adopts a single Homebrew cask into `rpm` without touching `/Applications/<bundle_name>`:
/// 1. Verifies `/Applications/<bundle>` is an intact non-symlink directory.
/// 2. Reuses matching native recipe or writes `recipes/homebrew/cask/<token>.toml`.
/// 3. Adopts companion Homebrew CLI wrappers/symlinks into `<rpm_prefix>/bin/`.
/// 4. Registers `managed = true` and `installed_files` in `cache`.
/// 5. Removes `<caskroom>/<token>` receipt directory to disown from Homebrew.
#[allow(clippy::too_many_arguments)]
pub fn migrate_cask_in_dirs(
    cask: &MigrableCask,
    cask_info: Option<&HomebrewCaskInfo>,
    native_recipe: Option<&Recipe>,
    track: HomebrewTrack,
    recipes_dir: &Path,
    rpm_prefix: &Path,
    remove_hb_bin_links: bool,
    cache: &mut UpdateCache,
    dry_run: bool,
    stamp_xattr: bool,
) -> Result<String, String> {
    // 1. Pre-flight verification: bundle must exist and NOT be a symlink
    let meta = fs::symlink_metadata(&cask.app_path).map_err(|_| {
        format!(
            "Target bundle {} no longer exists; aborting migration for '{}'.",
            cask.app_path.display(),
            cask.token
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "Target bundle {} is a symlink or non-directory; refusing to disown '{}'.",
            cask.app_path.display(),
            cask.token
        ));
    }

    let mut app_targets = vec![cask.app_path.clone()];
    if let Some(apps_parent) = cask.app_path.parent() {
        for extra in &cask.extra_bundles {
            let extra_path = apps_parent.join(extra);
            let extra_meta = fs::symlink_metadata(&extra_path).map_err(|_| {
                format!(
                    "Target extra bundle {} no longer exists; aborting migration for '{}'.",
                    extra_path.display(),
                    cask.token
                )
            })?;
            if extra_meta.file_type().is_symlink() || !extra_meta.is_dir() {
                return Err(format!(
                    "Target extra bundle {} is a symlink or non-directory; refusing to disown '{}'.",
                    extra_path.display(),
                    cask.token
                ));
            }
            app_targets.push(extra_path);
        }
    }

    let bin_links = find_homebrew_cask_bin_links(&cask.caskroom_path, &app_targets);

    // 2. Resolve canonical name, recipe, remote metadata
    let (canonical_name, remote_version, download_url, sha256, recipe_cli_binaries) =
        if let Some(nat) = native_recipe {
            let (r_ver, d_url, r_sha) = network::resolve_recipe_info(nat).unwrap_or_else(|_| {
                (
                    cask.local_version.clone(),
                    String::new(),
                    nat.sha256.clone(),
                )
            });
            (
                nat.name.clone(),
                r_ver,
                d_url,
                r_sha,
                nat.cli_binaries.clone(),
            )
        } else {
            let mut info = cask_info
                .cloned()
                .ok_or_else(|| {
                    format!(
                        "Could not fetch metadata for '{}' from Homebrew Cask API (no local receipt JSON either); leaving Caskroom untouched.",
                        cask.token
                    )
                })?;
            if cask.is_suite && info.suite_dir.is_none() {
                info.suite_dir = Some(cask.bundle_name.clone());
                info.bundle_name.clear();
            }
            if !cask.extra_bundles.is_empty() && info.extra_bundles.is_empty() {
                info.extra_bundles = cask.extra_bundles.clone();
            }
            let toml_content = cli::generate_cask_recipe_toml(&info, track, false);
            if !dry_run {
                let cask_dir = recipes_dir.join("homebrew").join("cask");
                fs::create_dir_all(&cask_dir).map_err(|e| {
                    format!(
                        "Failed to create recipe dir {}: {}",
                        cask_dir.display(),
                        e
                    )
                })?;
                let recipe_path = cask_dir.join(format!("{}.toml", info.token));
                fs::write(&recipe_path, &toml_content).map_err(|e| {
                    format!(
                        "Failed to write recipe {}: {}",
                        recipe_path.display(),
                        e
                    )
                })?;
            }
            (
                info.name,
                info.version,
                info.download_url,
                info.sha256,
                info.cli_binaries,
            )
        };

    // 3. Adopt Homebrew CLI wrappers / symlinks BEFORE removing Caskroom receipt
    let mut adopted_files: Vec<String> = Vec::new();
    let mut adopted_names: Vec<String> = Vec::new();
    let norm_caskroom = normalize_lexical(&cask.caskroom_path);
    let norm_caskroom_str = norm_caskroom.to_string_lossy().into_owned();
    let raw_caskroom_str = cask.caskroom_path.to_string_lossy().into_owned();

    for link in &bin_links {
        let rel_path = format!("bin/{}", link.name);
        let dest = rpm_prefix.join(&rel_path);

        if let Some(owner) = cache.file_owner(&rel_path) {
            if !owner.name.eq_ignore_ascii_case(&canonical_name) {
                println!(
                    "  \x1b[33mNotice:\x1b[0m Skipping CLI '{}' for '{}': '{}' is already owned by '{}'.",
                    link.name,
                    cask.token,
                    dest.display(),
                    owner.name
                );
                continue;
            }
        } else if fs::symlink_metadata(&dest).is_ok() {
            println!(
                "  \x1b[33mNotice:\x1b[0m Skipping CLI '{}' for '{}': unmanaged file exists at {}.",
                link.name,
                cask.token,
                dest.display()
            );
            continue;
        }

        if dry_run {
            println!("  \x1b[90m↳ Would adopt CLI:\x1b[0m {}", link.name);
            continue;
        }

        let bin_dir = rpm_prefix.join("bin");
        if let Err(e) = fs::create_dir_all(&bin_dir) {
            println!(
                "  \x1b[33mWarning:\x1b[0m Failed to create {}: {} (skipping CLI '{}').",
                bin_dir.display(),
                e,
                link.name
            );
            continue;
        }

        if fs::symlink_metadata(&dest).is_ok() {
            if let Err(e) = fs::remove_file(&dest) {
                println!(
                    "  \x1b[33mWarning:\x1b[0m Failed to replace {}: {} (skipping CLI '{}').",
                    dest.display(),
                    e,
                    link.name
                );
                continue;
            }
        }

        let adopted_ok = match &link.kind {
            HomebrewCaskBinKind::AppBundleTarget(app_target) => {
                match std::os::unix::fs::symlink(app_target, &dest) {
                    Ok(()) => true,
                    Err(e) => {
                        println!(
                            "  \x1b[33mWarning:\x1b[0m Failed to symlink {} -> {}: {}.",
                            dest.display(),
                            app_target.display(),
                            e
                        );
                        false
                    }
                }
            }
            HomebrewCaskBinKind::CaskroomFile(src_file) => match fs::metadata(src_file) {
                Ok(src_meta) if src_meta.is_file() => match fs::read(src_file) {
                    Ok(bytes) => {
                        if let Ok(text) = std::str::from_utf8(&bytes) {
                            if (!norm_caskroom_str.is_empty() && text.contains(&norm_caskroom_str))
                                || (!raw_caskroom_str.is_empty() && text.contains(&raw_caskroom_str))
                            {
                                println!(
                                    "  \x1b[33mWarning:\x1b[0m Adopted CLI '{}' contains a reference to removed Caskroom path {}.",
                                    link.name,
                                    cask.caskroom_path.display()
                                );
                            }
                        }
                        match fs::write(&dest, &bytes) {
                            Ok(()) => {
                                let mode = src_meta.permissions().mode() | 0o111;
                                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(mode));
                                true
                            }
                            Err(e) => {
                                println!(
                                    "  \x1b[33mWarning:\x1b[0m Failed to copy CLI {} -> {}: {}.",
                                    src_file.display(),
                                    dest.display(),
                                    e
                                );
                                false
                            }
                        }
                    }
                    Err(e) => {
                        println!(
                            "  \x1b[33mWarning:\x1b[0m Failed to read {}: {}.",
                            src_file.display(),
                            e
                        );
                        false
                    }
                },
                _ => {
                    println!(
                        "  \x1b[33mWarning:\x1b[0m Homebrew CLI target {} is missing or not a regular file; skipping '{}'.",
                        src_file.display(),
                        link.name
                    );
                    false
                }
            },
        };

        if adopted_ok {
            if !adopted_files.iter().any(|f| f == &rel_path) {
                adopted_files.push(rel_path);
            }
            adopted_names.push(link.name.clone());

            if remove_hb_bin_links
                && fs::symlink_metadata(&link.hb_link_path)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
            {
                if let Err(e) = fs::remove_file(&link.hb_link_path) {
                    println!(
                        "  \x1b[33mWarning:\x1b[0m Adopted CLI '{}', but failed to remove Homebrew symlink {}: {}.",
                        link.name,
                        link.hb_link_path.display(),
                        e
                    );
                }
            }
        }
    }

    if !dry_run && !recipe_cli_binaries.is_empty() {
        if let Some(apps_parent) = cask.app_path.parent() {
            let remaining: Vec<CaskBinary> = recipe_cli_binaries
                .into_iter()
                .filter(|b| {
                    let rel = format!("bin/{}", b.target);
                    !adopted_files.iter().any(|f| f == &rel)
                })
                .collect();
            if !remaining.is_empty() {
                let sync_out = installer::sync_app_cli_binaries_in_dirs(
                    &canonical_name,
                    &remaining,
                    &adopted_files,
                    apps_parent,
                    rpm_prefix,
                    cache,
                );
                for w in &sync_out.warnings {
                    println!("  \x1b[33mWarning:\x1b[0m {}", w);
                }
                for f in sync_out.installed_files {
                    if !adopted_files.iter().any(|existing| existing == &f) {
                        adopted_files.push(f);
                    }
                }
                for linked_name in sync_out.linked {
                    if !adopted_names.iter().any(|n| n == &linked_name) {
                        adopted_names.push(linked_name);
                    }
                }
            }
        }
    }

    if !dry_run && !adopted_names.is_empty() {
        println!(
            "  \x1b[90m↳ Adopted CLI:\x1b[0m {}",
            adopted_names.join(", ")
        );
    }

    let update_available = if remote_version.is_empty() {
        false
    } else {
        version::compare(&cask.local_version, &remote_version) == VersionComparison::UpdateAvailable
    };

    // 4. Register in rpm cache BEFORE removing Homebrew Caskroom record
    if !dry_run {
        cache.upsert_by_type(CachedApp {
            name: canonical_name.clone(),
            package_type: PackageType::App,
            local_version: cask.local_version.clone(),
            remote_version,
            download_url,
            update_available,
            managed: true,
            sha256,
            installed_files: adopted_files,
            ..Default::default()
        });
        if stamp_xattr {
            local::set_path_rpm_version(&cask.app_path, &cask.local_version);
        }

        // 5. Disown from Homebrew by removing ONLY the Caskroom receipt folder
        if cask.caskroom_path.exists() {
            fs::remove_dir_all(&cask.caskroom_path).map_err(|e| {
                format!(
                    "Adopted '{}' into rpm cache, but failed removing Homebrew Caskroom record {}: {}",
                    cask.token,
                    cask.caskroom_path.display(),
                    e
                )
            })?;
        }
    }

    Ok(canonical_name)
}

pub(crate) fn select_migration_track(
    requested_track: HomebrewTrack,
    api_returned_404: bool,
    download_url: &str,
) -> HomebrewTrack {
    if api_returned_404
        && regex::Regex::new(r"^https://github\.com/[^/]+/[^/]+/releases")
            .map(|re| re.is_match(download_url.trim()))
            .unwrap_or(false)
    {
        HomebrewTrack::Upstream
    } else {
        requested_track
    }
}

fn prompt_yes_no(prompt: &str) -> bool {
    print!("{}", prompt);
    let _ = std::io::stdout().flush();
    let mut input = String::new();
    if std::io::stdin().read_line(&mut input).is_ok() {
        let t = input.trim().to_ascii_lowercase();
        return t == "y" || t == "yes";
    }
    false
}

/// Interactive `rpm migrate [homebrew]` entrypoint for GUI applications (Homebrew Casks).
pub fn run_homebrew_app_migration(
    verbose: bool,
    dry_run: bool,
    track_override: Option<HomebrewTrack>,
) -> i32 {
    run_homebrew_app_migration_inner(verbose, dry_run, track_override, dry_run)
}

fn run_homebrew_app_migration_inner(
    verbose: bool,
    dry_run: bool,
    track_override: Option<HomebrewTrack>,
    print_dry_banner: bool,
) -> i32 {
    let Some(caskroom_dir) = detect_caskroom_dir() else {
        println!("\x1b[1;34m==>\x1b[0m No Homebrew Caskroom directory found (/opt/homebrew/Caskroom or /usr/local/Caskroom).");
        return 0;
    };

    if print_dry_banner {
        println!("\x1b[33m[Dry Run]\x1b[0m No files, recipes, cache, or Caskroom records will be modified.\n");
    }

    // Optional pre-flight `brew upgrade --cask` so /Applications matches the latest Homebrew API JSON
    if !dry_run
        && Command::new("brew")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    {
        if prompt_yes_no(
            "Run 'brew upgrade --cask' before migrating so installed apps match the latest Homebrew API versions? [y/N]: ",
        ) {
            println!("\x1b[1;34m==>\x1b[0m Running brew upgrade --cask...");
            let status = Command::new("brew").args(["upgrade", "--cask"]).status();
            match status {
                Ok(s) if s.success() => {}
                Ok(s) => {
                    eprintln!(
                        "\x1b[33mWarning:\x1b[0m brew upgrade --cask exited with {}. Continuing discovery...",
                        s
                    );
                }
                Err(e) => {
                    eprintln!(
                        "\x1b[33mWarning:\x1b[0m Failed to run brew upgrade --cask: {}. Continuing discovery...",
                        e
                    );
                }
            }
            println!();
        }
    }

    let existing_recipes = recipe::load_recipes().unwrap_or_default();
    let mut cache = match cache::load_cache_or_empty() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("\x1b[31mFailed to load cache:\x1b[0m {}", e);
            return 1;
        }
    };

    let applications_dir = Path::new("/Applications");
    let discovery = match discover_homebrew_casks(
        &caskroom_dir,
        applications_dir,
        &existing_recipes,
        &cache,
    ) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("\x1b[31mDiscovery failed:\x1b[0m {}", e);
            return 1;
        }
    };

    if discovery.eligible.is_empty() {
        println!("\x1b[1;34m==>\x1b[0m No eligible Homebrew GUI apps (.app) found in {}.", caskroom_dir.display());
        if verbose && !discovery.skipped.is_empty() {
            println!("    Skipped ({}):", discovery.skipped.len());
            for s in &discovery.skipped {
                println!("      • {} — {}", s.token, s.reason);
            }
        }
        return 0;
    }

    println!(
        "\x1b[1;34m==>\x1b[0m \x1b[1mDiscovered {} Homebrew-managed GUI app(s) in {}:\x1b[0m",
        discovery.eligible.len(),
        caskroom_dir.display()
    );
    for (idx, c) in discovery.eligible.iter().enumerate() {
        let mut tags = Vec::new();
        if c.is_suite {
            tags.push("suite".to_string());
        }
        if verbose && c.caskroom_version != c.local_version {
            tags.push(format!("caskroom: {}", c.caskroom_version));
        }
        if let Some(ref nat) = c.native_recipe_name {
            tags.push(format!("native recipe: {}", nat));
        }
        if c.already_managed {
            tags.push("already managed".to_string());
        }
        let suffix = if tags.is_empty() {
            String::new()
        } else {
            format!(" \x1b[90m[{}]\x1b[0m", tags.join(", "))
        };
        let bundle_disp = if c.extra_bundles.is_empty() {
            c.bundle_name.clone()
        } else if verbose {
            format!("{} (+ {})", c.bundle_name, c.extra_bundles.join(", "))
        } else {
            format!("{} (+{} more)", c.bundle_name, c.extra_bundles.len())
        };
        println!(
            "  [{:>2}] \x1b[1m{}\x1b[0m [\x1b[32m{}\x1b[0m] — \x1b[36m{}\x1b[0m{}",
            idx + 1,
            c.token,
            c.local_version,
            bundle_disp,
            suffix
        );
    }

    if !discovery.skipped.is_empty() {
        println!(
            "\n  \x1b[90mSkipped {} non-app/unlisted Caskroom item(s) (fonts, CLI casks, etc.).{}\x1b[0m",
            discovery.skipped.len(),
            if verbose { "" } else { " Run with -v to view." }
        );
        if verbose {
            for s in &discovery.skipped {
                println!("    \x1b[90m• {} — {}\x1b[0m", s.token, s.reason);
            }
        }
    }

    print!("\nSelect apps to migrate (e.g. 1, 3-5, 'all', or 'q' to cancel): ");
    let _ = std::io::stdout().flush();
    let mut selection_raw = String::new();
    if std::io::stdin().read_line(&mut selection_raw).is_err() {
        eprintln!("\x1b[31mFailed to read selection input.\x1b[0m");
        return 1;
    }

    let indices = match parse_selection_input(&selection_raw, discovery.eligible.len()) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("\x1b[31mError:\x1b[0m {}", e);
            return 1;
        }
    };

    if indices.is_empty() {
        println!("Migration cancelled.");
        return 0;
    }

    let effective_track = track_override.unwrap_or_else(|| {
        let cfg = config::Config::load_or_default();
        match cfg.homebrew.track {
            HomebrewTrack::Request => cli::prompt_user_for_track("migrated Homebrew casks"),
            other => other,
        }
    });

    let recipes_dir = paths::recipes_dir();
    let mut outcome = MigrationOutcome {
        dry_run,
        ..Default::default()
    };

    println!();
    for idx in indices {
        let cask = &discovery.eligible[idx];
        let native_recipe = cask.native_recipe_name.as_deref().and_then(|nat_name| {
            existing_recipes
                .iter()
                .find(|r| r.package_type == PackageType::App && r.name == nat_name)
        });

        let (cask_info, api_returned_404) = if native_recipe.is_some() {
            (None, false)
        } else {
            fetch_cask_info_for_migration(&cask.token, &cask.caskroom_path, verbose)
        };

        let cask_track = cask_info
            .as_ref()
            .map(|info| {
                select_migration_track(effective_track, api_returned_404, &info.download_url)
            })
            .unwrap_or(effective_track);
        if api_returned_404
            && cask_track == HomebrewTrack::Upstream
            && effective_track != HomebrewTrack::Upstream
        {
            println!(
                "  \x1b[33mNotice:\x1b[0m '{}' was removed from Homebrew (404); switching recipe to GitHub releases upstream.",
                cask.token
            );
        }

        match migrate_cask_in_dirs(
            cask,
            cask_info.as_ref(),
            native_recipe,
            cask_track,
            &recipes_dir,
            &paths::tool_prefix_abs(),
            !paths::is_dev_mode(),
            &mut cache,
            dry_run,
            true,
        ) {
            Ok(name) => {
                if !dry_run {
                    if let Err(e) = cache::save_cache(&cache) {
                        outcome.failed.push((cask.token.clone(), e));
                        continue;
                    }
                }
                println!(
                    "  \x1b[32m✓\x1b[0m {} \x1b[1m{}\x1b[0m [{}]",
                    if dry_run { "Would migrate" } else { "Migrated" },
                    name,
                    cask.local_version
                );
                outcome.migrated.push(name);
            }
            Err(e) => {
                println!("  \x1b[31m✗\x1b[0m {}: {}", cask.token, e);
                outcome.failed.push((cask.token.clone(), e));
            }
        }
    }

    println!();
    if outcome.dry_run {
        println!(
            "\x1b[1;34m==>\x1b[0m Dry run complete: {} app(s) ready to migrate, {} error(s).",
            outcome.migrated.len(),
            outcome.failed.len()
        );
    } else {
        println!(
            "\x1b[1;34m==>\x1b[0m \x1b[32mMigrated {} app(s)\x1b[0m ({} error(s)). Run \x1b[1m{} list\x1b[0m or \x1b[1m{} update\x1b[0m to verify.",
            outcome.migrated.len(),
            outcome.failed.len(),
            paths::runner_cmd(),
            paths::runner_cmd()
        );
    }

    if outcome.failed.is_empty() { 0 } else { 1 }
}

// ============================================================================
// Phase 2: Homebrew Formulae (CLI Tools) Migration
// ============================================================================

struct RawCellarEntry {
    name: String,
    cellar_path: PathBuf,
    version: String,
    installed_on_request: bool,
    poured_from_bottle: bool,
    tap: String,
    spec: String,
    has_service_plist: bool,
    has_etc: bool,
    has_var: bool,
    runtime_deps: Vec<String>,
}

/// Queries `brew info --installed --json=v2` offline (`HOMEBREW_NO_AUTO_UPDATE=1`) to identify
/// any installed bottle whose `cellar` is hardcoded instead of `:any` / `:any_skip_relocation`.
fn fetch_homebrew_non_relocatable_formulae() -> HashSet<String> {
    let mut set = HashSet::new();
    let Ok(out) = Command::new("brew")
        .args(["info", "--installed", "--json=v2"])
        .env("HOMEBREW_NO_AUTO_UPDATE", "1")
        .output()
    else {
        return set;
    };
    if !out.status.success() {
        return set;
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return set;
    };
    let Some(formulae) = val.get("formulae").and_then(|v| v.as_array()) else {
        return set;
    };

    let macos_major = formula::detect_host_macos_major();
    let arch = network::detect_mac_architecture();

    for f in formulae {
        let Some(name) = f.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(files) = f
            .get("bottle")
            .and_then(|b| b.get("stable"))
            .and_then(|s| s.get("files"))
            .and_then(|fs| fs.as_object())
        else {
            continue;
        };

        let mut chosen_cellar: Option<&str> = None;
        for &(codename, os_ver) in formula::MACOS_RELEASES {
            if os_ver > macos_major {
                continue;
            }
            let tag = if arch == "arm64" {
                format!("arm64_{}", codename)
            } else {
                codename.to_string()
            };
            if let Some(c) = files.get(&tag).and_then(|e| e.get("cellar")).and_then(|v| v.as_str()) {
                chosen_cellar = Some(c);
                break;
            }
        }
        if chosen_cellar.is_none() {
            chosen_cellar = files
                .get("all")
                .and_then(|e| e.get("cellar"))
                .and_then(|v| v.as_str())
                .or_else(|| {
                    files
                        .values()
                        .next()
                        .and_then(|e| e.get("cellar"))
                        .and_then(|v| v.as_str())
                });
        }

        if let Some(cellar) = chosen_cellar {
            if cellar != ":any" && cellar != ":any_skip_relocation" {
                set.insert(name.to_lowercase());
            }
        }
    }

    set
}

/// Scans `<cellar_dir>/*/*/INSTALL_RECEIPT.json` and classifies requested formulae,
/// skipping auto-installed dependencies while preserving reverse-dependency edges.
pub fn discover_homebrew_formulae(
    cellar_dir: &Path,
    homebrew_prefix: &Path,
    cache: &UpdateCache,
) -> Result<FormulaDiscoveryResult, String> {
    discover_homebrew_formulae_with_non_relocatable(cellar_dir, homebrew_prefix, cache, None)
}

pub fn discover_homebrew_formulae_with_non_relocatable(
    cellar_dir: &Path,
    homebrew_prefix: &Path,
    cache: &UpdateCache,
    extra_non_relocatable: Option<&HashSet<String>>,
) -> Result<FormulaDiscoveryResult, String> {
    if !cellar_dir.is_dir() {
        return Err(format!(
            "Homebrew Cellar directory not found at {}",
            cellar_dir.display()
        ));
    }

    let entries = fs::read_dir(cellar_dir).map_err(|e| {
        format!(
            "Failed to read Homebrew Cellar {}: {}",
            cellar_dir.display(),
            e
        )
    })?;

    let mut raw_entries: Vec<RawCellarEntry> = Vec::new();
    let mut reverse_deps_map: HashMap<String, Vec<String>> = HashMap::new();
    let mut skipped: Vec<SkippedFormula> = Vec::new();
    let mut non_reloc_set: HashSet<String> = extra_non_relocatable.cloned().unwrap_or_default();

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let cellar_path = entry.path();
        if !cellar_path.is_dir() {
            continue;
        }

        let Some((ver, ver_dir)) = find_latest_version_dir(&cellar_path) else {
            continue;
        };

        let receipt_path = ver_dir.join("INSTALL_RECEIPT.json");
        let Ok(raw_json) = fs::read_to_string(&receipt_path) else {
            skipped.push(SkippedFormula {
                name,
                reason: "Missing INSTALL_RECEIPT.json".to_string(),
            });
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw_json) else {
            skipped.push(SkippedFormula {
                name,
                reason: "Unparseable INSTALL_RECEIPT.json".to_string(),
            });
            continue;
        };

        let installed_on_request = val
            .get("installed_on_request")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let poured_from_bottle = val
            .get("poured_from_bottle")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let tap = val
            .get("source")
            .and_then(|s| s.get("tap"))
            .and_then(|v| v.as_str())
            .unwrap_or("homebrew/core")
            .to_string();
        let spec = val
            .get("source")
            .and_then(|s| s.get("spec"))
            .and_then(|v| v.as_str())
            .unwrap_or("stable")
            .to_string();

        if val
            .get("binary_relocation_files")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false)
        {
            non_reloc_set.insert(name.to_lowercase());
        }

        let mut runtime_deps = Vec::new();
        if let Some(rdeps) = val.get("runtime_dependencies").and_then(|v| v.as_array()) {
            for dep in rdeps {
                let raw_dep = dep
                    .get("full_name")
                    .or_else(|| dep.get("name"))
                    .and_then(|v| v.as_str());
                if let Some(dep_str) = raw_dep {
                    let leaf = dep_str.rsplit('/').next().unwrap_or(dep_str).trim();
                    if !leaf.is_empty() {
                        runtime_deps.push(leaf.to_string());
                        reverse_deps_map
                            .entry(leaf.to_lowercase())
                            .or_default()
                            .push(name.clone());
                    }
                }
            }
        }

        let has_service_plist = fs::read_dir(&ver_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                e.file_name()
                    .to_str()
                    .map(|s| s.ends_with(".plist"))
                    .unwrap_or(false)
            });

        let has_etc = homebrew_prefix.join("etc").join(&name).exists();
        let has_var = homebrew_prefix.join("var").join(&name).exists();

        raw_entries.push(RawCellarEntry {
            name,
            cellar_path,
            version: ver,
            installed_on_request,
            poured_from_bottle,
            tap,
            spec,
            has_service_plist,
            has_etc,
            has_var,
            runtime_deps,
        });
    }

    let mut eligible: Vec<MigrableFormula> = Vec::new();
    let mut dependency_count = 0usize;

    for item in raw_entries {
        if !item.installed_on_request {
            dependency_count += 1;
            continue;
        }
        if !item.tap.eq_ignore_ascii_case("homebrew/core") {
            skipped.push(SkippedFormula {
                name: item.name,
                reason: format!("Third-party tap '{}' (only homebrew/core is supported)", item.tap),
            });
            continue;
        }
        if item.spec.eq_ignore_ascii_case("head") {
            skipped.push(SkippedFormula {
                name: item.name,
                reason: "Installed from --HEAD (not a stable bottle)".to_string(),
            });
            continue;
        }
        if !item.poured_from_bottle {
            skipped.push(SkippedFormula {
                name: item.name,
                reason: "Built from source (not poured from a Homebrew bottle)".to_string(),
            });
            continue;
        }

        let mut reverse_dependents = reverse_deps_map
            .remove(&item.name.to_lowercase())
            .unwrap_or_default();
        reverse_dependents.sort_by_key(|a| a.to_lowercase());
        reverse_dependents.dedup_by(|a, b| a.eq_ignore_ascii_case(b));

        let mut non_relocatable_components = Vec::new();
        if non_reloc_set.contains(&item.name.to_lowercase()) {
            non_relocatable_components.push(item.name.clone());
        }
        for dep in &item.runtime_deps {
            if non_reloc_set.contains(&dep.to_lowercase())
                && !non_relocatable_components
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(dep))
            {
                non_relocatable_components.push(dep.clone());
            }
        }

        let already_managed = cache
            .find_by_type(&item.name, PackageType::Tool)
            .map(|c| c.managed)
            .unwrap_or(false);

        eligible.push(MigrableFormula {
            name: item.name,
            cellar_path: item.cellar_path,
            version: item.version,
            tap: item.tap,
            poured_from_bottle: item.poured_from_bottle,
            has_etc: item.has_etc,
            has_var: item.has_var,
            has_service_plist: item.has_service_plist,
            reverse_dependents,
            non_relocatable_components,
            already_managed,
        });
    }

    eligible.sort_by_key(|f| f.name.to_lowercase());
    skipped.sort_by_key(|s| s.name.to_lowercase());

    Ok(FormulaDiscoveryResult {
        eligible,
        skipped,
        dependency_count,
    })
}

/// Evaluates whether Homebrew's formula copy can be safely removed after `rpm` installs its own copy.
pub fn decide_homebrew_cutover(
    is_dev_mode: bool,
    dry_run: bool,
    verified: bool,
    reverse_dependents: &[String],
    migrated_names: &[String],
) -> CutoverDecision {
    if dry_run {
        return CutoverDecision::SkipDryRun;
    }
    if is_dev_mode {
        return CutoverDecision::SkipDevMode;
    }
    if !verified {
        return CutoverDecision::SkipUnverified;
    }
    let remaining: Vec<String> = reverse_dependents
        .iter()
        .filter(|dep| !migrated_names.iter().any(|m| m.eq_ignore_ascii_case(dep)))
        .cloned()
        .collect();
    if !remaining.is_empty() {
        return CutoverDecision::SkipDependents(remaining);
    }
    CutoverDecision::RunUninstall
}

fn collect_regular_files_rel(root: &Path, base: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_regular_files_rel(&p, base, out);
        } else if meta.is_file() {
            if let Ok(rel) = p.strip_prefix(base) {
                out.push(rel.to_path_buf());
            }
        }
    }
}

/// Copies user-customized files from `<homebrew_prefix>/etc/<formula>` and `<homebrew_prefix>/var/<formula>`
/// into `<rpm_prefix>` without modifying Homebrew's copies. Conflicting stock `etc/` files are preserved as `.rpmnew`.
pub fn carryover_homebrew_configs(
    formula_name: &str,
    homebrew_prefix: &Path,
    rpm_prefix: &Path,
    dry_run: bool,
) -> Result<Vec<String>, String> {
    let mut copied = Vec::new();

    // 1. etc/<formula>
    let hb_etc = homebrew_prefix.join("etc").join(formula_name);
    let rpm_etc_base = rpm_prefix.join("etc").join(formula_name);
    if hb_etc.exists() {
        let rel_files: Vec<PathBuf> = if hb_etc.is_file() {
            vec![PathBuf::new()]
        } else if hb_etc.is_dir() {
            let mut list = Vec::new();
            collect_regular_files_rel(&hb_etc, &hb_etc, &mut list);
            list.sort();
            list
        } else {
            Vec::new()
        };

        for rel in rel_files {
            let src = if rel.as_os_str().is_empty() {
                hb_etc.clone()
            } else {
                hb_etc.join(&rel)
            };
            let dst = if rel.as_os_str().is_empty() {
                rpm_etc_base.clone()
            } else {
                rpm_etc_base.join(&rel)
            };
            let display_rel = if rel.as_os_str().is_empty() {
                format!("etc/{}", formula_name)
            } else {
                format!("etc/{}/{}", formula_name, rel.display())
            };

            let src_bytes = fs::read(&src)
                .map_err(|e| format!("Failed reading Homebrew config {}: {}", src.display(), e))?;

            if dst.exists() {
                let dst_bytes = fs::read(&dst).unwrap_or_default();
                if src_bytes == dst_bytes {
                    continue;
                }
                if !dry_run {
                    if let Some(fname) = dst.file_name().and_then(|s| s.to_str()) {
                        let rpmnew = dst.with_file_name(format!("{}.rpmnew", fname));
                        if !rpmnew.exists() {
                            fs::rename(&dst, &rpmnew).map_err(|e| {
                                format!("Failed saving {}: {}", rpmnew.display(), e)
                            })?;
                        }
                    }
                    fs::write(&dst, &src_bytes).map_err(|e| {
                        format!("Failed writing carried config {}: {}", dst.display(), e)
                    })?;
                }
                copied.push(display_rel);
            } else {
                if !dry_run {
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent).map_err(|e| {
                            format!("Failed creating {}: {}", parent.display(), e)
                        })?;
                    }
                    fs::write(&dst, &src_bytes).map_err(|e| {
                        format!("Failed writing carried config {}: {}", dst.display(), e)
                    })?;
                }
                copied.push(display_rel);
            }
        }
    }

    // 2. var/<formula> (only copy missing files; never overwrite existing rpm var data)
    let hb_var = homebrew_prefix.join("var").join(formula_name);
    let rpm_var_base = rpm_prefix.join("var").join(formula_name);
    if hb_var.exists() {
        let rel_files: Vec<PathBuf> = if hb_var.is_file() {
            vec![PathBuf::new()]
        } else if hb_var.is_dir() {
            let mut list = Vec::new();
            collect_regular_files_rel(&hb_var, &hb_var, &mut list);
            list.sort();
            list
        } else {
            Vec::new()
        };

        for rel in rel_files {
            let src = if rel.as_os_str().is_empty() {
                hb_var.clone()
            } else {
                hb_var.join(&rel)
            };
            let dst = if rel.as_os_str().is_empty() {
                rpm_var_base.clone()
            } else {
                rpm_var_base.join(&rel)
            };
            if dst.exists() {
                continue;
            }
            let display_rel = if rel.as_os_str().is_empty() {
                format!("var/{}", formula_name)
            } else {
                format!("var/{}/{}", formula_name, rel.display())
            };
            if !dry_run {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("Failed creating {}: {}", parent.display(), e))?;
                }
                fs::copy(&src, &dst).map_err(|e| {
                    format!("Failed copying var file {} → {}: {}", src.display(), dst.display(), e)
                })?;
            }
            copied.push(display_rel);
        }
    }

    Ok(copied)
}

fn line_references_homebrew_prefix(lower_line: &str, lower_prefix: &str) -> bool {
    lower_line.contains(lower_prefix)
        || lower_line.contains("brew --prefix")
        || lower_line.contains("$homebrew_prefix")
        || lower_line.contains("${homebrew_prefix}")
        || lower_line.contains("$homebrew_cellar")
        || lower_line.contains("${homebrew_cellar}")
}

fn line_mentions_tool_path(line: &str, prefix_str: &str, tool: &str) -> bool {
    let lower_line = line.to_ascii_lowercase();
    let lower_prefix = prefix_str.to_ascii_lowercase();
    let lower_tool = tool.to_ascii_lowercase();
    if !line_references_homebrew_prefix(&lower_line, &lower_prefix) {
        return false;
    }
    let bytes = lower_line.as_bytes();
    let pat = lower_tool.as_bytes();
    if pat.is_empty() || bytes.len() < pat.len() {
        return false;
    }
    let is_boundary = |b: u8| !b.is_ascii_alphanumeric() && b != b'_' && b != b'-' && b != b'@';
    for (idx, window) in bytes.windows(pat.len()).enumerate() {
        if window == pat {
            let left_ok = idx == 0 || is_boundary(bytes[idx - 1]);
            let right_idx = idx + pat.len();
            let right_ok = right_idx == bytes.len() || is_boundary(bytes[right_idx]);
            if left_ok && right_ok {
                return true;
            }
        }
    }
    false
}

/// Scans shell rc/profile files for active lines referencing `<homebrew_prefix>` paths
/// or dynamic Homebrew prefix lookups (`$(brew --prefix)`, `$HOMEBREW_PREFIX`, etc.) of migrated tools.
pub fn scan_shell_configs_for_homebrew_refs(
    config_paths: &[PathBuf],
    migrated_tools: &[String],
    homebrew_prefix: &Path,
) -> Vec<ShellConfigMatch> {
    let prefix_str = homebrew_prefix.to_string_lossy();
    let mut matches = Vec::new();
    for path in config_paths {
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        for (idx, raw_line) in content.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            for tool in migrated_tools {
                if line_mentions_tool_path(trimmed, &prefix_str, tool) {
                    matches.push(ShellConfigMatch {
                        file: path.clone(),
                        line_number: idx + 1,
                        line: trimmed.to_string(),
                        tool: tool.clone(),
                    });
                    break;
                }
            }
        }
    }
    matches
}

/// Scans shell rc/profile files for active lines invoking `brew shellenv`.
pub fn scan_shell_configs_for_brew_shellenv(config_paths: &[PathBuf]) -> Vec<ShellConfigMatch> {
    let mut matches = Vec::new();
    for path in config_paths {
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        for (idx, raw_line) in content.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed.to_ascii_lowercase().contains("brew shellenv") {
                matches.push(ShellConfigMatch {
                    file: path.clone(),
                    line_number: idx + 1,
                    line: trimmed.to_string(),
                    tool: "brew shellenv".to_string(),
                });
            }
        }
    }
    matches
}

fn default_shell_config_paths() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    vec![
        home.join(".zshrc"),
        home.join(".zprofile"),
        home.join(".bashrc"),
        home.join(".bash_profile"),
        home.join(".config/fish/config.fish"),
    ]
}

/// Interactive `rpm migrate --tools` entrypoint for Homebrew Formulae (CLI tools).
pub fn run_homebrew_formula_migration(
    verbose: bool,
    dry_run: bool,
    force_quarantine_strip: bool,
) -> i32 {
    run_homebrew_formula_migration_inner(verbose, dry_run, force_quarantine_strip, dry_run)
}

fn run_homebrew_formula_migration_inner(
    verbose: bool,
    dry_run: bool,
    force_quarantine_strip: bool,
    print_dry_banner: bool,
) -> i32 {
    let Some(cellar_dir) = detect_cellar_dir() else {
        println!("\x1b[1;34m==>\x1b[0m No Homebrew Cellar directory found (/opt/homebrew/Cellar or /usr/local/Cellar).");
        return 0;
    };
    let homebrew_prefix = cellar_dir
        .parent()
        .unwrap_or_else(|| Path::new("/opt/homebrew"))
        .to_path_buf();
    let is_dev = paths::is_dev_mode();

    if print_dry_banner {
        println!("\x1b[33m[Dry Run]\x1b[0m No files, recipes, cache, or Homebrew records will be modified.\n");
    }
    if is_dev {
        println!(
            "\x1b[33m[Dev Mode]\x1b[0m Tools will install into ./local/ (not in $PATH). \
             'brew uninstall' and 'brew autoremove' will be skipped to protect your global $PATH.\n"
        );
    }

    let existing_recipes = recipe::load_recipes().unwrap_or_default();
    let mut cache = match cache::load_cache_or_empty() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("\x1b[31mFailed to load cache:\x1b[0m {}", e);
            return 1;
        }
    };

    let brew_non_reloc = fetch_homebrew_non_relocatable_formulae();
    let discovery = match discover_homebrew_formulae_with_non_relocatable(
        &cellar_dir,
        &homebrew_prefix,
        &cache,
        Some(&brew_non_reloc),
    ) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("\x1b[31mDiscovery failed:\x1b[0m {}", e);
            return 1;
        }
    };

    if discovery.eligible.is_empty() {
        println!(
            "\x1b[1;34m==>\x1b[0m No eligible requested Homebrew formulae found in {} ({} dependencies hidden).",
            cellar_dir.display(),
            discovery.dependency_count
        );
        if verbose && !discovery.skipped.is_empty() {
            println!("    Skipped ({}):", discovery.skipped.len());
            for s in &discovery.skipped {
                println!("      • {} — {}", s.name, s.reason);
            }
        }
        return 0;
    }

    println!(
        "\x1b[1;34m==>\x1b[0m \x1b[1mDiscovered {} requested Homebrew CLI tool(s) in {}\x1b[0m \x1b[90m({} auto-installed dependencies handled automatically):\x1b[0m",
        discovery.eligible.len(),
        cellar_dir.display(),
        discovery.dependency_count
    );
    let mut non_reloc_warnings: Vec<(&str, &[String])> = Vec::new();
    for (idx, f) in discovery.eligible.iter().enumerate() {
        let mut tags = Vec::new();
        if f.already_managed {
            tags.push("already managed".to_string());
        }
        if f.has_etc {
            tags.push("has etc/".to_string());
        }
        if f.has_var {
            tags.push("has var/".to_string());
        }
        if f.has_service_plist {
            tags.push("service plist".to_string());
        }
        if !f.reverse_dependents.is_empty() {
            tags.push(format!("used by: {}", f.reverse_dependents.join(", ")));
        }
        let warn_badge = if !f.non_relocatable_components.is_empty() {
            non_reloc_warnings.push((&f.name, &f.non_relocatable_components));
            " \x1b[33m[non-relocatable prefix]\x1b[0m"
        } else {
            ""
        };
        let suffix = if tags.is_empty() {
            String::new()
        } else {
            format!(" \x1b[90m[{}]\x1b[0m", tags.join(", "))
        };
        println!(
            "  [{:>2}] \x1b[1m{}\x1b[0m [\x1b[32m{}\x1b[0m]{}{}",
            idx + 1,
            f.name,
            f.version,
            warn_badge,
            suffix
        );
    }

    if !non_reloc_warnings.is_empty() {
        let how_handled = if tool_installer::can_patch_binary_prefix(&paths::tool_prefix_abs()) {
            "If you select any of these, rpm will ask whether to patch Mach-O __cstring prefixes to '/opt//////rpm' (exact byte length + re-sign), skip them, or keep them unpatched:"
        } else {
            "In Dev Mode, binary patching is unavailable because './local/' is longer than '/opt/homebrew'; rpm will ask whether to install them unpatched (Homebrew stays untouched) or skip them:"
        };
        println!(
            "\n  \x1b[33mNote:\x1b[0m \x1b[33m[non-relocatable prefix]\x1b[0m means Homebrew compiled literal '/opt/homebrew/...'\n\
             \x20       paths into the binary or its dependencies (e.g. certs, data dirs, or helpers).\n\
             \x20       {}",
            how_handled
        );
        for (tool_name, comps) in &non_reloc_warnings {
            println!("    \x1b[90m• {} — {}\x1b[0m", tool_name, comps.join(", "));
        }
    }

    if !discovery.skipped.is_empty() {
        println!(
            "\n  \x1b[90mSkipped {} formula(e) (non-core tap, source build, or missing receipt).{}\x1b[0m",
            discovery.skipped.len(),
            if verbose { "" } else { " Run with -v to view." }
        );
        if verbose {
            for s in &discovery.skipped {
                println!("    \x1b[90m• {} — {}\x1b[0m", s.name, s.reason);
            }
        }
    }

    print!("\nSelect CLI tools to migrate (e.g. 1, 3-5, 'all', or 'q' to cancel): ");
    let _ = std::io::stdout().flush();
    let mut selection_raw = String::new();
    if std::io::stdin().read_line(&mut selection_raw).is_err() {
        eprintln!("\x1b[31mFailed to read selection input.\x1b[0m");
        return 1;
    }

    let indices = match parse_selection_input(&selection_raw, discovery.eligible.len()) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("\x1b[31mError:\x1b[0m {}", e);
            return 1;
        }
    };

    if indices.is_empty() {
        println!("Migration cancelled.");
        return 0;
    }

    let mut selected: Vec<&MigrableFormula> =
        indices.iter().map(|&i| &discovery.eligible[i]).collect();
    let rpm_prefix = paths::tool_prefix_abs();

    let selected_non_reloc: Vec<&str> = selected
        .iter()
        .filter(|f| !f.non_relocatable_components.is_empty())
        .map(|f| f.name.as_str())
        .collect();
    let mut enable_binary_patch = false;

    if !selected_non_reloc.is_empty() {
        if !tool_installer::can_patch_binary_prefix(&rpm_prefix) {
            println!(
                "\n  \x1b[33mNotice:\x1b[0m Selected tool(s) with [non-relocatable prefix]: {}",
                selected_non_reloc.join(", ")
            );
            println!(
                "  Binary prefix patching requires a short install prefix (<= 13 chars, e.g. /opt/rpm); active prefix is {}.",
                rpm_prefix.display()
            );
            if !prompt_yes_no(
                "Install these without binary patching (Homebrew copies stay untouched in Dev Mode)? [y/N]: ",
            ) {
                selected.retain(|f| f.non_relocatable_components.is_empty());
            }
        } else {
            println!(
                "\n  \x1b[33mSelected tool(s) with [non-relocatable prefix]:\x1b[0m {}",
                selected_non_reloc.join(", ")
            );
            println!("  How would you like to handle them?");
            println!(
                "    [1] Patch Mach-O __cstring prefixes to {} & re-sign (Recommended)",
                rpm_prefix.display()
            );
            println!("    [2] Skip these tools (keep in Homebrew, migrate only clean tools)");
            println!("    [3] Install without binary patching (may still read /opt/homebrew paths)");
            print!("  Choose [1/2/3] (default: 2): ");
            let _ = std::io::stdout().flush();

            let mut choice_raw = String::new();
            if std::io::stdin().read_line(&mut choice_raw).is_err() {
                eprintln!("\x1b[31mFailed to read input.\x1b[0m");
                return 1;
            }
            match parse_non_relocatable_choice(&choice_raw) {
                Ok(NonRelocatableAction::Patch) => {
                    enable_binary_patch = true;
                }
                Ok(NonRelocatableAction::Skip) => {
                    selected.retain(|f| f.non_relocatable_components.is_empty());
                }
                Ok(NonRelocatableAction::InstallUnpatched) => {
                    enable_binary_patch = false;
                }
                Err(e) => {
                    eprintln!("\x1b[31mError:\x1b[0m {}", e);
                    return 1;
                }
            }
        }
    }

    if selected.is_empty() {
        println!("No tools remaining to migrate.");
        return 0;
    }

    let macos_major = formula::detect_host_macos_major();
    let arch = network::detect_mac_architecture();

    // Resolve live formula metadata and dependency graphs for each selected tool
    let mut resolved_tools: Vec<(&MigrableFormula, Vec<formula::ResolvedFormulaNode>)> = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();
    let mut live_formula_cache: HashMap<String, Recipe> = HashMap::new();

    println!();
    for item in &selected {
        let root_res = formula::fetch_homebrew_formula(&item.name);
        let root_recipe = match root_res {
            Ok(mut r) => {
                if force_quarantine_strip {
                    r.quarantine_strip = true;
                }
                live_formula_cache.insert(r.name.to_lowercase(), r.clone());
                r
            }
            Err(e) => {
                println!("  \x1b[31m✗\x1b[0m {}: {}", item.name, e);
                failed.push((item.name.clone(), e));
                continue;
            }
        };

        let graph_res = formula::resolve_dependency_graph(
            &[root_recipe],
            macos_major,
            arch,
            |dep_name| {
                let key = dep_name.to_lowercase();
                if let Some(cached_r) = live_formula_cache.get(&key) {
                    return Ok(cached_r.clone());
                }
                let fetched = formula::fetch_homebrew_formula(dep_name)?;
                live_formula_cache.insert(key, fetched.clone());
                Ok(fetched)
            },
        );

        match graph_res {
            Ok(nodes) => {
                let mut conflict_err = None;
                for node in &nodes {
                    if let Err(e) = installer::check_conflicting_apps(&node.recipe, &existing_recipes) {
                        conflict_err = Some(e);
                        break;
                    }
                }
                if let Some(err) = conflict_err {
                    println!("  \x1b[31m✗\x1b[0m {}: {}", item.name, err);
                    failed.push((item.name.clone(), err));
                    continue;
                }
                resolved_tools.push((item, nodes));
            }
            Err(e) => {
                println!("  \x1b[31m✗\x1b[0m {}: {}", item.name, e);
                failed.push((item.name.clone(), e));
            }
        }
    }

    if resolved_tools.is_empty() {
        println!("\n\x1b[1;34m==>\x1b[0m No tools left to migrate ({} error(s)).", failed.len());
        return 1;
    }

    let selected_names: Vec<String> = resolved_tools
        .iter()
        .map(|(f, _)| f.name.clone())
        .collect();

    if dry_run {
        let mut ready_count = 0usize;
        for (item, nodes) in &resolved_tools {
            let root_node = nodes
                .iter()
                .find(|n| n.recipe.name.eq_ignore_ascii_case(&item.name))
                .or_else(|| nodes.last());
            let target_ver = root_node
                .map(|n| n.pkg_version.as_str())
                .unwrap_or(&item.version);
            let dep_count = nodes.len().saturating_sub(1);
            let carried = carryover_homebrew_configs(&item.name, &homebrew_prefix, &rpm_prefix, true)
                .unwrap_or_default();
            let mut notes = Vec::new();
            if enable_binary_patch && !item.non_relocatable_components.is_empty() {
                notes.push(format!("binary prefix patch -> {}", rpm_prefix.display()));
            }
            if !carried.is_empty() {
                notes.push(format!("carry over: {}", carried.join(", ")));
            }
            let extra_notes = if notes.is_empty() {
                String::new()
            } else {
                format!(", {}", notes.join(", "))
            };
            println!(
                "  \x1b[32m✓\x1b[0m Would migrate \x1b[1m{}\x1b[0m [{} → {}] ({} dep(s){})",
                item.name, item.version, target_ver, dep_count, extra_notes
            );
            let dec = decide_homebrew_cutover(
                is_dev,
                true,
                true,
                &item.reverse_dependents,
                &selected_names,
            );
            if verbose {
                println!("    \x1b[90mCutover preview: {:?}\x1b[0m", dec);
            }
            ready_count += 1;
        }
        let shell_paths = default_shell_config_paths();
        let shell_hits = scan_shell_configs_for_homebrew_refs(
            &shell_paths,
            &selected_names,
            &homebrew_prefix,
        );
        let shellenv_hits = if selected_names.is_empty() {
            Vec::new()
        } else {
            scan_shell_configs_for_brew_shellenv(&shell_paths)
        };
        print_shell_audit_notices(&shell_hits, &shellenv_hits, &homebrew_prefix, &rpm_prefix);
        println!(
            "\n\x1b[1;34m==>\x1b[0m Dry run complete: {} CLI tool(s) ready to migrate, {} error(s).",
            ready_count,
            failed.len()
        );
        return if failed.is_empty() { 0 } else { 1 };
    }

    // Save all resolved formula recipes and build deduplicated topological BatchInstallTask list
    let mut seen_nodes: HashMap<String, usize> = HashMap::new();
    let mut batch: Vec<installer::BatchInstallTask> = Vec::new();
    let mut caveats_notices: Vec<(String, Option<String>, bool)> = Vec::new();
    let mut cache_dirty = false;

    for (item, nodes) in &resolved_tools {
        for node in nodes {
            let mut rec = node.recipe.clone();
            if force_quarantine_strip {
                rec.quarantine_strip = true;
            }
            if let Ok(p) = formula::save_formula_recipe(&rec) {
                rec.recipe_path = Some(p);
            }

            if node.requested {
                if let Some(ref meta) = rec.homebrew_formula {
                    let missing_post_steps =
                        meta.post_install_defined && meta.post_install_steps.is_empty();
                    if meta.caveats.is_some() || missing_post_steps {
                        caveats_notices.push((
                            rec.name.clone(),
                            meta.caveats.clone(),
                            missing_post_steps,
                        ));
                    }
                }
            }

            let key = rec.name.to_lowercase();
            if let Some(&existing_idx) = seen_nodes.get(&key) {
                for parent in &node.required_by {
                    if !batch[existing_idx]
                        .required_by
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case(parent))
                    {
                        batch[existing_idx].required_by.push(parent.clone());
                    }
                }
                if node.requested {
                    batch[existing_idx].is_requested = true;
                }
                continue;
            }

            let existing_cache = cache.find_by_type(&rec.name, PackageType::Tool).cloned();
            let local_version = local::get_recipe_local_version(&rec)
                .unwrap_or_else(|| "Not Installed".to_string());
            let is_managed = cache::was_managed_by_type(&rec.name, PackageType::Tool);
            if version::compare(&local_version, &node.pkg_version) == VersionComparison::UpToDate
                && is_managed
            {
                for parent in &node.required_by {
                    tool_installer::record_dependency_edge(&mut cache, &rec.name, parent);
                    cache_dirty = true;
                }
                if node.requested && tool_installer::promote_dependency(&mut cache, &rec.name) {
                    cache_dirty = true;
                }
                continue;
            }

            let idx = batch.len();
            seen_nodes.insert(key, idx);
            let q_strip = rec.quarantine_strip;
            batch.push(installer::BatchInstallTask {
                name: rec.name.clone(),
                package_type: PackageType::Tool,
                bundle_name: String::new(),
                suite_dir: None,
                extra_bundles: Vec::new(),
                font_files: Vec::new(),
                local_version: existing_cache.filter(|e| e.managed).map(|e| e.local_version),
                remote_version: node.pkg_version.clone(),
                download_url: node.bottle_file.url.clone(),
                expected_sha256: if node.bottle_file.sha256.is_empty() {
                    None
                } else {
                    Some(node.bottle_file.sha256.clone())
                },
                quarantine_strip: q_strip,
                origin_badge: format!(" {}", rec.origin().colored_badge()),
                recipe: Some(rec),
                cellar: node.bottle_file.cellar.clone(),
                is_requested: node.requested || item.name.eq_ignore_ascii_case(&node.recipe.name),
                required_by: node.required_by.clone(),
                patch_binary_prefixes: enable_binary_patch,
            });
        }
    }

    if cache_dirty {
        if let Err(e) = cache::save_cache(&cache) {
            eprintln!("\x1b[31mFailed to update cache:\x1b[0m {}", e);
            return 1;
        }
    }

    if !batch.is_empty() {
        if let Err(e) = installer::execute_batch_pipeline(&batch, false, verbose, false) {
            eprintln!("\x1b[31mMigration install failed:\x1b[0m {}", e);
            return 1;
        }
    }

    // Verify installation in rpm prefix & carry over configs before Homebrew cutover
    let updated_cache = cache::load_cache_or_empty().unwrap_or(cache);
    let mut verified_tools: Vec<(&MigrableFormula, Vec<String>)> = Vec::new();

    for (item, _) in &resolved_tools {
        let entry_opt = updated_cache.find_by_type(&item.name, PackageType::Tool);
        let is_verified = entry_opt
            .map(|e| {
                e.managed
                    && (e
                        .install_root
                        .as_ref()
                        .map(|r| rpm_prefix.join(r).exists())
                        .unwrap_or(false)
                        || e.installed_files
                            .iter()
                            .any(|f| fs::symlink_metadata(rpm_prefix.join(f)).is_ok()))
            })
            .unwrap_or(false);

        if is_verified {
            let carried = match carryover_homebrew_configs(
                &item.name,
                &homebrew_prefix,
                &rpm_prefix,
                false,
            ) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!(
                        "  \x1b[33mWarning:\x1b[0m Config carryover for {} failed: {}",
                        item.name, e
                    );
                    Vec::new()
                }
            };
            verified_tools.push((item, carried));
        } else {
            failed.push((
                item.name.clone(),
                "Tool failed post-install verification in rpm prefix; keeping Homebrew copy".to_string(),
            ));
        }
    }

    let verified_names: Vec<String> = verified_tools
        .iter()
        .map(|(f, _)| f.name.clone())
        .collect();
    let mut uninstalled_from_brew = 0usize;
    let mut skipped_dev_cutover = false;

    println!();
    for (item, carried) in &verified_tools {
        if !carried.is_empty() {
            println!(
                "  \x1b[32m✓\x1b[0m {} — carried over config/data: {}",
                item.name,
                carried.join(", ")
            );
        }

        match decide_homebrew_cutover(
            is_dev,
            false,
            true,
            &item.reverse_dependents,
            &verified_names,
        ) {
            CutoverDecision::RunUninstall => {
                println!(
                    "  \x1b[1;34m==>\x1b[0m Removing '{}' from Homebrew...",
                    item.name
                );
                let out = Command::new("brew")
                    .args(["uninstall", "--formula", &item.name])
                    .output();
                match out {
                    Ok(o) if o.status.success() => {
                        uninstalled_from_brew += 1;
                    }
                    Ok(o) => {
                        let stderr = String::from_utf8_lossy(&o.stderr);
                        eprintln!(
                            "  \x1b[33mNotice:\x1b[0m 'brew uninstall --formula {}' did not complete ({}); kept Homebrew copy.",
                            item.name,
                            stderr.trim()
                        );
                    }
                    Err(e) => {
                        eprintln!(
                            "  \x1b[33mNotice:\x1b[0m Failed invoking brew for {}: {}; kept Homebrew copy.",
                            item.name, e
                        );
                    }
                }
            }
            CutoverDecision::SkipDevMode => {
                skipped_dev_cutover = true;
            }
            CutoverDecision::SkipDependents(rem) => {
                println!(
                    "  \x1b[33mNotice:\x1b[0m '{}' kept in Homebrew because unmigrated formula(e) still depend on it: {}.",
                    item.name,
                    rem.join(", ")
                );
            }
            CutoverDecision::SkipUnverified | CutoverDecision::SkipDryRun => {}
        }
    }

    if skipped_dev_cutover {
        println!(
            "\n  \x1b[33m[Dev Mode]\x1b[0m Kept existing Homebrew formulae intact because tools installed to ./local/bin (not in $PATH)."
        );
    }

    if !is_dev && uninstalled_from_brew > 0 {
        if prompt_yes_no(
            "\nRun 'brew autoremove' to clean up orphaned Homebrew dependencies? [y/N]: ",
        ) {
            let _ = Command::new("brew").arg("autoremove").status();
        }
    }

    for (pkg_name, caveats_opt, missing_post_steps) in caveats_notices {
        if let Some(caveats) = caveats_opt {
            println!("\n\x1b[1;34m==>\x1b[0m \x1b[1mCaveats ({}):\x1b[0m", pkg_name);
            for line in caveats.lines() {
                println!("    {}", line);
            }
        }
        if missing_post_steps {
            println!(
                "\x1b[33mNotice:\x1b[0m '{}' defines a Ruby post_install hook without declarative post_install_steps.",
                pkg_name
            );
        }
    }

    let shell_paths = default_shell_config_paths();
    let shell_hits = scan_shell_configs_for_homebrew_refs(
        &shell_paths,
        &verified_names,
        &homebrew_prefix,
    );
    let shellenv_hits = if verified_names.is_empty() {
        Vec::new()
    } else {
        scan_shell_configs_for_brew_shellenv(&shell_paths)
    };
    print_shell_audit_notices(&shell_hits, &shellenv_hits, &homebrew_prefix, &rpm_prefix);

    println!(
        "\n\x1b[1;34m==>\x1b[0m \x1b[32mMigrated {} CLI tool(s)\x1b[0m ({} error(s)). Run \x1b[1m{} list\x1b[0m to inspect.",
        verified_tools.len(),
        failed.len(),
        paths::runner_cmd()
    );

    if failed.is_empty() { 0 } else { 1 }
}

fn print_shell_audit_notices(
    hits: &[ShellConfigMatch],
    shellenv_hits: &[ShellConfigMatch],
    homebrew_prefix: &Path,
    rpm_prefix: &Path,
) {
    if !hits.is_empty() {
        println!(
            "\n\x1b[33mShell Config Audit:\x1b[0m Found Homebrew references for migrated tool(s):"
        );
        for h in hits {
            println!(
                "  • {}:{} [{}] -> {}",
                h.file.display(),
                h.line_number,
                h.tool,
                h.line
            );
        }
        println!(
            "  \x1b[90mReplace Homebrew prefix references (e.g. {}, $(brew --prefix), $HOMEBREW_PREFIX) with {} if needed.\x1b[0m",
            homebrew_prefix.display(),
            rpm_prefix.display()
        );
    }

    if !shellenv_hits.is_empty() {
        println!(
            "\n\x1b[33mShell Environment Note:\x1b[0m Found Homebrew shellenv setup:"
        );
        for h in shellenv_hits {
            println!(
                "  • {}:{} -> {}",
                h.file.display(),
                h.line_number,
                h.line
            );
        }
        println!(
            "  \x1b[90mrpm registers {}/bin via /etc/paths.d/rpm; remove or guard brew shellenv if uninstalling Homebrew, or prepend {}/bin to PATH to prioritize rpm tools.\x1b[0m",
            rpm_prefix.display(),
            rpm_prefix.display()
        );
    }
}

/// Top-level `rpm migrate [homebrew]` dispatcher supporting `--apps`, `--tools`, both, or interactive scope selection.
pub fn run_homebrew_migration(
    scope: MigrateScope,
    verbose: bool,
    dry_run: bool,
    track_override: Option<HomebrewTrack>,
    force_quarantine_strip: bool,
) -> i32 {
    match scope {
        MigrateScope::Apps => run_homebrew_app_migration(verbose, dry_run, track_override),
        MigrateScope::Tools => run_homebrew_formula_migration(verbose, dry_run, force_quarantine_strip),
        MigrateScope::Fonts => run_homebrew_font_migration(verbose, dry_run, track_override),
        MigrateScope::Both => {
            if dry_run {
                println!("\x1b[33m[Dry Run]\x1b[0m No files, recipes, cache, or Homebrew records will be modified.\n");
            }
            let rc1 = run_homebrew_app_migration_inner(verbose, dry_run, track_override, false);
            println!();
            let rc2 =
                run_homebrew_formula_migration_inner(verbose, dry_run, force_quarantine_strip, false);
            if rc1 != 0 { rc1 } else { rc2 }
        }
        MigrateScope::All => {
            if dry_run {
                println!("\x1b[33m[Dry Run]\x1b[0m No files, recipes, cache, or Homebrew records will be modified.\n");
            }
            let rc1 = run_homebrew_app_migration_inner(verbose, dry_run, track_override, false);
            println!();
            let rc2 =
                run_homebrew_formula_migration_inner(verbose, dry_run, force_quarantine_strip, false);
            println!();
            let rc3 = run_homebrew_font_migration_inner(verbose, dry_run, track_override, false);
            if rc1 != 0 {
                rc1
            } else if rc2 != 0 {
                rc2
            } else {
                rc3
            }
        }
        MigrateScope::Prompt => {
            let cache = cache::load_cache_or_empty().unwrap_or_else(|_| UpdateCache::new(vec![]));
            let existing_recipes = recipe::load_recipes().unwrap_or_default();

            let cask_count = detect_caskroom_dir()
                .and_then(|cr| {
                    discover_homebrew_casks(&cr, Path::new("/Applications"), &existing_recipes, &cache).ok()
                })
                .map(|d| d.eligible.len())
                .unwrap_or(0);
            let tool_count = detect_cellar_dir()
                .and_then(|cellar| {
                    let pfx = cellar.parent().unwrap_or_else(|| Path::new("/opt/homebrew"));
                    discover_homebrew_formulae(&cellar, pfx, &cache).ok()
                })
                .map(|d| d.eligible.len())
                .unwrap_or(0);
            let font_count = detect_caskroom_dir()
                .and_then(|cr| {
                    discover_homebrew_fonts(&cr, &paths::fonts_dir(), &existing_recipes, &cache).ok()
                })
                .map(|d| d.eligible.len())
                .unwrap_or(0);

            if cask_count == 0
                && tool_count == 0
                && font_count == 0
                && detect_caskroom_dir().is_none()
                && detect_cellar_dir().is_none()
            {
                println!("\x1b[1;34m==>\x1b[0m No Homebrew Caskroom or Cellar found on this Mac.");
                return 0;
            }

            if dry_run {
                println!("\x1b[33m[Dry Run]\x1b[0m No files, recipes, cache, or Homebrew records will be modified.\n");
            }
            println!("\x1b[1;34m==>\x1b[0m \x1b[1mWhat would you like to migrate from Homebrew?\x1b[0m");
            println!("  [1] GUI Apps ({} found)", cask_count);
            println!("  [2] CLI Tools ({} found)", tool_count);
            println!("  [3] Fonts ({} found)", font_count);
            println!("  [4] All (Apps, CLI Tools, and Fonts)");
            println!("  [q] Cancel");
            print!("Choose [1/2/3/4/q]: ");
            let _ = std::io::stdout().flush();

            let mut choice = String::new();
            if std::io::stdin().read_line(&mut choice).is_err() {
                eprintln!("\x1b[31mFailed to read choice.\x1b[0m");
                return 1;
            }

            match choice.trim().to_ascii_lowercase().as_str() {
                "1" | "app" | "apps" | "cask" | "casks" => {
                    run_homebrew_app_migration_inner(verbose, dry_run, track_override, false)
                }
                "2" | "tool" | "tools" | "formula" | "formulae" => {
                    run_homebrew_formula_migration_inner(verbose, dry_run, force_quarantine_strip, false)
                }
                "3" | "font" | "fonts" => {
                    run_homebrew_font_migration_inner(verbose, dry_run, track_override, false)
                }
                "4" | "all" | "both" => {
                    let rc1 =
                        run_homebrew_app_migration_inner(verbose, dry_run, track_override, false);
                    println!();
                    let rc2 = run_homebrew_formula_migration_inner(
                        verbose,
                        dry_run,
                        force_quarantine_strip,
                        false,
                    );
                    println!();
                    let rc3 =
                        run_homebrew_font_migration_inner(verbose, dry_run, track_override, false);
                    if rc1 != 0 {
                        rc1
                    } else if rc2 != 0 {
                        rc2
                    } else {
                        rc3
                    }
                }
                "" | "q" | "quit" | "c" | "cancel" => {
                    println!("Migration cancelled.");
                    0
                }
                other => {
                    eprintln!(
                        "\x1b[31mInvalid choice '{}'.\x1b[0m Expected 1, 2, 3, 4, or q.",
                        other
                    );
                    1
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn make_mock_app(apps_dir: &Path, bundle: &str, version: &str) -> PathBuf {
        let app = apps_dir.join(bundle);
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        let plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\"><dict>\n\
             <key>CFBundleShortVersionString</key><string>{}</string>\n\
             </dict></plist>\n",
            version
        );
        fs::write(app.join("Contents/Info.plist"), plist).unwrap();
        fs::write(app.join("Contents/MacOS/appbin"), b"binary-data").unwrap();
        app
    }

    fn make_cask_info(token: &str, name: &str, bundle: &str, ver: &str) -> HomebrewCaskInfo {
        HomebrewCaskInfo {
            token: token.to_string(),
            name: name.to_string(),
            desc: Some("Test app".to_string()),
            homepage: Some("https://example.com".to_string()),
            version: ver.to_string(),
            bundle_name: bundle.to_string(),
            suite_dir: None,
            extra_bundles: vec![],
            cli_binaries: vec![],
            font_files: vec![],
            download_url: "https://example.com/app.dmg".to_string(),
            sha256: Some("abc123".to_string()),
            conflicts: vec![],
            disabled: false,
            disable_reason: None,
        }
    }

    #[test]
    fn test_parse_selection_input() {
        assert_eq!(parse_selection_input("all", 3).unwrap(), vec![0, 1, 2]);
        assert_eq!(parse_selection_input("A", 2).unwrap(), vec![0, 1]);
        assert_eq!(parse_selection_input("q", 4).unwrap(), Vec::<usize>::new());
        assert_eq!(parse_selection_input("", 4).unwrap(), Vec::<usize>::new());
        assert_eq!(
            parse_selection_input("1, 3-5, 3", 6).unwrap(),
            vec![0, 2, 3, 4]
        );
        assert!(parse_selection_input("0", 3).is_err());
        assert!(parse_selection_input("4", 3).is_err());
        assert!(parse_selection_input("5-2", 6).is_err());
        assert!(parse_selection_input("abc", 3).is_err());
    }

    #[test]
    fn test_discover_homebrew_casks_classifies_apps_non_apps_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let caskroom = tmp.path().join("Caskroom");
        let apps = tmp.path().join("Applications");
        fs::create_dir_all(&caskroom).unwrap();
        fs::create_dir_all(&apps).unwrap();

        // 1. Eligible normal app cask
        make_mock_app(&apps, "Discord.app", "0.0.425");
        let discord_ver = caskroom.join("discord/0.0.425");
        fs::create_dir_all(&discord_ver).unwrap();
        symlink(apps.join("Discord.app"), discord_ver.join("Discord.app")).unwrap();

        // 2. Non-.app font cask -> skipped
        let font_ver = caskroom.join("font-0xproto/3.5.1");
        fs::create_dir_all(&font_ver).unwrap();
        fs::write(font_ver.join("0xProto.ttf"), b"font").unwrap();

        // 3. Missing from /Applications -> skipped
        let missing_ver = caskroom.join("missingapp/1.0");
        fs::create_dir_all(&missing_ver).unwrap();
        symlink(apps.join("Missing.app"), missing_ver.join("Missing.app")).unwrap();

        // 4. Symlink inside /Applications -> skipped for safety
        let real_target = tmp.path().join("Elsewhere.app");
        fs::create_dir_all(&real_target).unwrap();
        symlink(&real_target, apps.join("SymApp.app")).unwrap();
        let sym_ver = caskroom.join("symapp/1.0");
        fs::create_dir_all(&sym_ver).unwrap();
        symlink(apps.join("SymApp.app"), sym_ver.join("SymApp.app")).unwrap();

        let cache = UpdateCache::new(vec![]);
        let res = discover_homebrew_casks(&caskroom, &apps, &[], &cache).unwrap();

        assert_eq!(res.eligible.len(), 1);
        assert_eq!(res.eligible[0].token, "discord");
        assert_eq!(res.eligible[0].bundle_name, "Discord.app");
        assert_eq!(res.eligible[0].local_version, "0.0.425");

        assert_eq!(res.skipped.len(), 3);
        let skipped_tokens: Vec<&str> = res.skipped.iter().map(|s| s.token.as_str()).collect();
        assert_eq!(skipped_tokens, vec!["font-0xproto", "missingapp", "symapp"]);
    }

    #[test]
    fn test_migrate_cask_adopts_without_touching_app_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let caskroom = tmp.path().join("Caskroom");
        let apps = tmp.path().join("Applications");
        let recipes_dir = tmp.path().join("recipes");
        fs::create_dir_all(&caskroom).unwrap();
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&recipes_dir).unwrap();

        let app_path = make_mock_app(&apps, "Ghostty.app", "1.4.0");
        let cr_token = caskroom.join("ghostty");
        fs::create_dir_all(cr_token.join("1.4.0")).unwrap();
        symlink(&app_path, cr_token.join("1.4.0/Ghostty.app")).unwrap();

        let mut cache = UpdateCache::new(vec![]);
        let discovered = discover_homebrew_casks(&caskroom, &apps, &[], &cache).unwrap();
        assert_eq!(discovered.eligible.len(), 1);

        let rpm_prefix = tmp.path().join("rpm");
        let info = make_cask_info("ghostty", "Ghostty", "Ghostty.app", "1.4.1");
        let name = migrate_cask_in_dirs(
            &discovered.eligible[0],
            Some(&info),
            None,
            HomebrewTrack::Default,
            &recipes_dir,
            &rpm_prefix,
            true,
            &mut cache,
            false,
            false,
        )
        .unwrap();

        assert_eq!(name, "Ghostty");
        // /Applications bundle and sentinel binary remain completely untouched
        assert_eq!(
            fs::read(app_path.join("Contents/MacOS/appbin")).unwrap(),
            b"binary-data"
        );
        // Caskroom receipt removed (Homebrew disowned)
        assert!(!cr_token.exists());
        // Recipe written with quarantine_strip = false
        let recipe_path = recipes_dir.join("homebrew/cask/ghostty.toml");
        assert!(recipe_path.exists());
        let parsed: Recipe = toml::from_str(&fs::read_to_string(&recipe_path).unwrap()).unwrap();
        assert!(!parsed.quarantine_strip);
        // Cache registered managed = true and detected 1.4.0 -> 1.4.1 update_available
        let cached = cache.find_by_type("Ghostty", PackageType::App).unwrap();
        assert!(cached.managed);
        assert_eq!(cached.local_version, "1.4.0");
        assert_eq!(cached.remote_version, "1.4.1");
        assert!(cached.update_available);
    }

    #[test]
    fn test_migrate_cask_dry_run_modifies_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let caskroom = tmp.path().join("Caskroom");
        let apps = tmp.path().join("Applications");
        let recipes_dir = tmp.path().join("recipes");
        fs::create_dir_all(&caskroom).unwrap();
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&recipes_dir).unwrap();

        let app_path = make_mock_app(&apps, "VLC.app", "3.0.21");
        let cr_token = caskroom.join("vlc");
        fs::create_dir_all(cr_token.join("3.0.21")).unwrap();
        symlink(&app_path, cr_token.join("3.0.21/VLC.app")).unwrap();

        let mut cache = UpdateCache::new(vec![]);
        let discovered = discover_homebrew_casks(&caskroom, &apps, &[], &cache).unwrap();
        let info = make_cask_info("vlc", "VLC", "VLC.app", "3.0.21");

        let rpm_prefix = tmp.path().join("rpm");
        migrate_cask_in_dirs(
            &discovered.eligible[0],
            Some(&info),
            None,
            HomebrewTrack::Default,
            &recipes_dir,
            &rpm_prefix,
            true,
            &mut cache,
            true,
            false,
        )
        .unwrap();

        assert!(cr_token.exists());
        assert!(!recipes_dir.join("homebrew/cask/vlc.toml").exists());
        assert!(cache.apps.is_empty());
    }

    #[test]
    fn test_migrate_cask_refuses_symlinked_app_and_uses_native_recipe() {
        let tmp = tempfile::tempdir().unwrap();
        let caskroom = tmp.path().join("Caskroom");
        let apps = tmp.path().join("Applications");
        let recipes_dir = tmp.path().join("recipes");
        fs::create_dir_all(&caskroom).unwrap();
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&recipes_dir).unwrap();

        // 1. Symlinked bundle in /Applications refused
        let real_app = tmp.path().join("Real.app");
        fs::create_dir_all(&real_app).unwrap();
        let symlink_app = apps.join("Evil.app");
        symlink(&real_app, &symlink_app).unwrap();
        let bad_cask = MigrableCask {
            token: "evil".to_string(),
            caskroom_path: caskroom.join("evil"),
            caskroom_version: "1.0".to_string(),
            bundle_name: "Evil.app".to_string(),
            extra_bundles: vec![],
            is_suite: false,
            app_path: symlink_app,
            local_version: "1.0".to_string(),
            already_managed: false,
            native_recipe_name: None,
        };
        let rpm_prefix = tmp.path().join("rpm");
        let mut cache = UpdateCache::new(vec![]);
        let err = migrate_cask_in_dirs(
            &bad_cask,
            None,
            None,
            HomebrewTrack::Default,
            &recipes_dir,
            &rpm_prefix,
            true,
            &mut cache,
            false,
            false,
        )
        .unwrap_err();
        assert!(err.contains("symlink"));

        // 2. Native rpm recipe matches -> does NOT create duplicate homebrew/cask/*.toml
        let qbt_app = make_mock_app(&apps, "qBittorrent.app", "5.0.0");
        let cr_qbt = caskroom.join("qbittorrent");
        fs::create_dir_all(cr_qbt.join("5.0.0")).unwrap();
        symlink(&qbt_app, cr_qbt.join("5.0.0/qBittorrent.app")).unwrap();

        let native_rec: Recipe = toml::from_str(
            r#"
name = "qBittorrent"
aliases = ["qbittorrent", "qbt"]
bundle_name = "qBittorrent.app"
[source]
type = "github_release"
locator = "qbittorrent/qBittorrent"
[livecheck]
strategy = "github_latest_release"
"#,
        )
        .unwrap();
        let disc = discover_homebrew_casks(&caskroom, &apps, &[native_rec.clone()], &cache).unwrap();
        assert_eq!(
            disc.eligible[0].native_recipe_name.as_deref(),
            Some("qBittorrent")
        );
        migrate_cask_in_dirs(
            &disc.eligible[0],
            None,
            Some(&native_rec),
            HomebrewTrack::Default,
            &recipes_dir,
            &rpm_prefix,
            true,
            &mut cache,
            false,
            false,
        )
        .unwrap();

        assert!(!recipes_dir.join("homebrew/cask/qbittorrent.toml").exists());
        assert!(!cr_qbt.exists());
        assert!(cache.find_by_type("qBittorrent", PackageType::App).unwrap().managed);
    }

    #[test]
    fn test_discover_and_migrate_suite_cask() {
        let tmp = tempfile::tempdir().unwrap();
        let caskroom = tmp.path().join("Caskroom");
        let apps = tmp.path().join("Applications");
        let demos_target = tmp.path().join("Library/Application Support/kicad/demos");
        let recipes_dir = tmp.path().join("recipes");
        fs::create_dir_all(&caskroom).unwrap();
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&demos_target).unwrap();
        fs::write(demos_target.join("demo.kicad_pro"), b"demo").unwrap();

        // Build /Applications/KiCad/ with real KiCad.app + internal symlink PCB Editor.app
        let suite_dir = apps.join("KiCad");
        fs::create_dir_all(&suite_dir).unwrap();
        let main_app = make_mock_app(&suite_dir, "KiCad.app", "10.0.8");
        fs::create_dir_all(main_app.join("Contents/Applications/pcbnew.app/Contents/MacOS"))
            .unwrap();
        symlink(
            "KiCad.app/Contents/Applications/pcbnew.app",
            suite_dir.join("PCB Editor.app"),
        )
        .unwrap();

        // Caskroom/kicad/10.0.8/ contains KiCad -> Applications/KiCad and demos -> Library/...
        let cr_ver = caskroom.join("kicad/10.0.8");
        fs::create_dir_all(&cr_ver).unwrap();
        symlink(&suite_dir, cr_ver.join("KiCad")).unwrap();
        symlink(&demos_target, cr_ver.join("demos")).unwrap();

        let mut cache = UpdateCache::new(vec![]);
        let disc = discover_homebrew_casks(&caskroom, &apps, &[], &cache).unwrap();
        assert_eq!(disc.eligible.len(), 1);
        assert!(disc.eligible[0].is_suite);
        assert_eq!(disc.eligible[0].token, "kicad");
        assert_eq!(disc.eligible[0].bundle_name, "KiCad");
        assert_eq!(disc.eligible[0].local_version, "10.0.8");

        let mut info = make_cask_info("kicad", "KiCad", "", "10.0.9");
        info.suite_dir = Some("KiCad".to_string());

        let rpm_prefix = tmp.path().join("rpm");
        migrate_cask_in_dirs(
            &disc.eligible[0],
            Some(&info),
            None,
            HomebrewTrack::Default,
            &recipes_dir,
            &rpm_prefix,
            true,
            &mut cache,
            false,
            false,
        )
        .unwrap();

        // Suite folder & auxiliary demos folder are untouched; only Caskroom/kicad removed
        assert!(suite_dir.join("KiCad.app/Contents/MacOS/appbin").exists());
        assert!(demos_target.join("demo.kicad_pro").exists());
        assert!(!caskroom.join("kicad").exists());

        let parsed: Recipe = toml::from_str(
            &fs::read_to_string(recipes_dir.join("homebrew/cask/kicad.toml")).unwrap(),
        )
        .unwrap();
        assert!(parsed.is_suite());
        assert_eq!(parsed.suite_dir.as_deref(), Some("KiCad"));
        assert!(parsed.bundle_name.is_empty());

        let cached = cache.find_by_type("KiCad", PackageType::App).unwrap();
        assert!(cached.managed);
        assert!(cached.update_available);
    }

    #[test]
    fn test_discover_and_migrate_multi_app_cask() {
        let tmp = tempfile::tempdir().unwrap();
        let caskroom = tmp.path().join("Caskroom");
        let apps = tmp.path().join("Applications");
        let recipes_dir = tmp.path().join("recipes");
        fs::create_dir_all(&caskroom).unwrap();
        fs::create_dir_all(&apps).unwrap();

        let app1 = make_mock_app(&apps, "Alpha.app", "2.0.0");
        let app2 = make_mock_app(&apps, "Beta.app", "2.0.0");
        let cr_ver = caskroom.join("multitool/2.0.0");
        fs::create_dir_all(&cr_ver).unwrap();
        symlink(&app1, cr_ver.join("Alpha.app")).unwrap();
        symlink(&app2, cr_ver.join("Beta.app")).unwrap();

        let mut cache = UpdateCache::new(vec![]);
        let disc = discover_homebrew_casks(&caskroom, &apps, &[], &cache).unwrap();
        assert_eq!(disc.eligible.len(), 1);
        assert!(!disc.eligible[0].is_suite);
        assert_eq!(disc.eligible[0].bundle_name, "Alpha.app");
        assert_eq!(disc.eligible[0].extra_bundles, vec!["Beta.app"]);

        let mut info = make_cask_info("multitool", "MultiTool", "Alpha.app", "2.0.0");
        info.extra_bundles = vec!["Beta.app".to_string()];

        let rpm_prefix = tmp.path().join("rpm");
        migrate_cask_in_dirs(
            &disc.eligible[0],
            Some(&info),
            None,
            HomebrewTrack::Default,
            &recipes_dir,
            &rpm_prefix,
            true,
            &mut cache,
            false,
            false,
        )
        .unwrap();

        assert!(app1.join("Contents/MacOS/appbin").exists());
        assert!(app2.join("Contents/MacOS/appbin").exists());
        assert!(!caskroom.join("multitool").exists());

        let parsed: Recipe = toml::from_str(
            &fs::read_to_string(recipes_dir.join("homebrew/cask/multitool.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(parsed.bundle_name, "Alpha.app");
        assert_eq!(parsed.extra_bundles, vec!["Beta.app"]);
    }

    #[test]
    fn test_discover_homebrew_formulae_filters_requested_deps_taps_and_reverse_deps() {
        let tmp = tempfile::tempdir().unwrap();
        let hb_prefix = tmp.path().join("homebrew");
        let cellar = hb_prefix.join("Cellar");
        fs::create_dir_all(&cellar).unwrap();
        fs::create_dir_all(hb_prefix.join("etc/gh")).unwrap();
        fs::create_dir_all(hb_prefix.join("var/postgres")).unwrap();

        let write_receipt = |name: &str, ver: &str, on_req: bool, poured: bool, tap: &str, deps: &[&str]| {
            let ver_dir = cellar.join(name).join(ver);
            fs::create_dir_all(&ver_dir).unwrap();
            let dep_objs: Vec<serde_json::Value> = deps
                .iter()
                .map(|d| serde_json::json!({ "full_name": d }))
                .collect();
            let receipt = serde_json::json!({
                "installed_on_request": on_req,
                "poured_from_bottle": poured,
                "source": { "tap": tap, "spec": "stable" },
                "runtime_dependencies": dep_objs
            });
            fs::write(ver_dir.join("INSTALL_RECEIPT.json"), receipt.to_string()).unwrap();
            ver_dir
        };

        // Requested core formula with etc/
        write_receipt("gh", "2.106.0", true, true, "homebrew/core", &["openssl@3"]);
        // Requested core library also depended on by another unmigrated formula (`node`)
        write_receipt("python-setuptools", "84.2.1", true, true, "homebrew/core", &[]);
        write_receipt(
            "node",
            "26.14.0",
            true,
            true,
            "homebrew/core",
            &["homebrew/core/python-setuptools"],
        );
        // Auto-installed dep -> hidden from eligible, counted in dependency_count
        write_receipt("openssl@3", "3.4.0", false, true, "homebrew/core", &[]);
        // Third-party tap -> skipped
        write_receipt("custom-tool", "1.0.0", true, true, "user/tap", &[]);
        // Source-built formula -> skipped
        write_receipt("src-tool", "0.5.0", true, false, "homebrew/core", &[]);

        let cache = UpdateCache::new(vec![]);
        let res = discover_homebrew_formulae(&cellar, &hb_prefix, &cache).unwrap();

        assert_eq!(res.dependency_count, 1);
        let names: Vec<&str> = res.eligible.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["gh", "node", "python-setuptools"]);

        assert!(res.eligible[0].has_etc);
        assert!(res.eligible[2].reverse_dependents == vec!["node"]);

        let skipped: Vec<&str> = res.skipped.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(skipped, vec!["custom-tool", "src-tool"]);
    }

    #[test]
    fn test_discover_homebrew_formulae_flags_non_relocatable_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let hb_prefix = tmp.path().join("homebrew");
        let cellar = hb_prefix.join("Cellar");
        fs::create_dir_all(&cellar).unwrap();

        let write_rec = |name: &str, on_req: bool, reloc_files: &[&str], deps: &[&str]| {
            let ver_dir = cellar.join(name).join("1.0.0");
            fs::create_dir_all(&ver_dir).unwrap();
            let dep_objs: Vec<serde_json::Value> = deps
                .iter()
                .map(|d| serde_json::json!({ "full_name": d }))
                .collect();
            let receipt = serde_json::json!({
                "installed_on_request": on_req,
                "poured_from_bottle": true,
                "source": { "tap": "homebrew/core", "spec": "stable" },
                "binary_relocation_files": reloc_files,
                "runtime_dependencies": dep_objs
            });
            fs::write(ver_dir.join("INSTALL_RECEIPT.json"), receipt.to_string()).unwrap();
        };

        // Clean relocatable tool
        write_rec("gh", true, &[], &[]);
        // Direct non-relocatable via binary_relocation_files + dep flagged via extra_non_relocatable
        write_rec("git", true, &["bin/git"], &["gettext", "openssl@4"]);
        write_rec("openssl@4", false, &["lib/libssl.4.dylib"], &[]);
        write_rec("gettext", false, &[], &[]);

        let mut extra = HashSet::new();
        extra.insert("gettext".to_string());

        let cache = UpdateCache::new(vec![]);
        let res = discover_homebrew_formulae_with_non_relocatable(
            &cellar,
            &hb_prefix,
            &cache,
            Some(&extra),
        )
        .unwrap();

        assert_eq!(res.eligible.len(), 2);
        assert!(res.eligible[0].non_relocatable_components.is_empty()); // gh
        assert_eq!(
            res.eligible[1].non_relocatable_components,
            vec!["git", "gettext", "openssl@4"]
        );
    }

    #[test]
    fn test_carryover_homebrew_configs_preserves_custom_and_saves_rpmnew() {
        let tmp = tempfile::tempdir().unwrap();
        let hb_prefix = tmp.path().join("homebrew");
        let rpm_prefix = tmp.path().join("rpm");

        fs::create_dir_all(hb_prefix.join("etc/mytool/conf.d")).unwrap();
        fs::create_dir_all(hb_prefix.join("var/mytool")).unwrap();
        fs::create_dir_all(rpm_prefix.join("etc/mytool")).unwrap();

        // Homebrew has modified config.toml and identical same.conf and extra conf.d/user.conf
        fs::write(hb_prefix.join("etc/mytool/config.toml"), "user_custom = true\n").unwrap();
        fs::write(hb_prefix.join("etc/mytool/same.conf"), "same\n").unwrap();
        fs::write(hb_prefix.join("etc/mytool/conf.d/user.conf"), "custom\n").unwrap();
        fs::write(hb_prefix.join("var/mytool/state.db"), "sqlite-bytes").unwrap();

        // rpm has stock config.toml and identical same.conf
        fs::write(rpm_prefix.join("etc/mytool/config.toml"), "stock_default = true\n").unwrap();
        fs::write(rpm_prefix.join("etc/mytool/same.conf"), "same\n").unwrap();

        let copied = carryover_homebrew_configs("mytool", &hb_prefix, &rpm_prefix, false).unwrap();
        assert_eq!(
            copied,
            vec![
                "etc/mytool/conf.d/user.conf",
                "etc/mytool/config.toml",
                "var/mytool/state.db"
            ]
        );
        // User custom config won at destination, stock saved as .rpmnew
        assert_eq!(
            fs::read_to_string(rpm_prefix.join("etc/mytool/config.toml")).unwrap(),
            "user_custom = true\n"
        );
        assert_eq!(
            fs::read_to_string(rpm_prefix.join("etc/mytool/config.toml.rpmnew")).unwrap(),
            "stock_default = true\n"
        );
        assert_eq!(
            fs::read_to_string(rpm_prefix.join("etc/mytool/conf.d/user.conf")).unwrap(),
            "custom\n"
        );
        assert_eq!(
            fs::read_to_string(rpm_prefix.join("var/mytool/state.db")).unwrap(),
            "sqlite-bytes"
        );
    }

    #[test]
    fn test_scan_shell_configs_for_homebrew_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let zshrc = tmp.path().join(".zshrc");
        fs::write(
            &zshrc,
            "# commented out /opt/homebrew/share/zsh-autosuggestions/zsh-autosuggestions.zsh\n\
             source /opt/homebrew/share/zsh-autosuggestions/zsh-autosuggestions.zsh\n\
             export PATH=\"/opt/homebrew/opt/node/bin:$PATH\"\n\
             export PATH=\"/opt/rpm/bin:$PATH\"\n",
        )
        .unwrap();

        let hits = scan_shell_configs_for_homebrew_refs(
            &[zshrc.clone(), tmp.path().join("missing.rc")],
            &["zsh-autosuggestions".to_string(), "gh".to_string()],
            Path::new("/opt/homebrew"),
        );

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file, zshrc);
        assert_eq!(hits[0].line_number, 2);
        assert_eq!(hits[0].tool, "zsh-autosuggestions");
    }

    #[test]
    fn test_scan_shell_configs_dynamic_homebrew_prefix_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let zshrc = tmp.path().join(".zshrc");
        let fish = tmp.path().join("config.fish");
        fs::write(
            &zshrc,
            "# source $(brew --prefix)/share/zsh-autosuggestions/zsh-autosuggestions.zsh\n\
             source $(brew --prefix)/share/zsh-autosuggestions/zsh-autosuggestions.zsh\n\
             source $(brew --prefix zsh-autosuggestions)/share/zsh-autosuggestions/zsh-autosuggestions.zsh\n\
             source `brew --prefix`/share/zsh-autosuggestions/zsh-autosuggestions.zsh\n\
             source \"$HOMEBREW_PREFIX/share/zsh-autosuggestions/zsh-autosuggestions.zsh\"\n\
             source \"${HOMEBREW_PREFIX}/share/zsh-autosuggestions/zsh-autosuggestions.zsh\"\n\
             export PATH=\"$HOMEBREW_CELLAR/gh/2.0/bin:$PATH\"\n\
             source /opt/rpm/share/zsh-autosuggestions/zsh-autosuggestions.zsh\n\
             source $(brew --prefix)/share/zsh-syntax-highlighting/zsh-syntax-highlighting.zsh\n",
        )
        .unwrap();
        fs::write(
            &fish,
            "source (brew --prefix)/share/zsh-autosuggestions/zsh-autosuggestions.zsh\n",
        )
        .unwrap();

        let hits = scan_shell_configs_for_homebrew_refs(
            &[zshrc.clone(), fish.clone()],
            &["zsh-autosuggestions".to_string(), "gh".to_string()],
            Path::new("/opt/homebrew"),
        );

        assert_eq!(hits.len(), 7);
        assert_eq!(hits[0].file, zshrc);
        assert_eq!(hits[0].line_number, 2);
        assert_eq!(hits[0].tool, "zsh-autosuggestions");
        assert_eq!(hits[1].line_number, 3);
        assert_eq!(hits[2].line_number, 4);
        assert_eq!(hits[3].line_number, 5);
        assert_eq!(hits[4].line_number, 6);
        assert_eq!(hits[5].line_number, 7);
        assert_eq!(hits[5].tool, "gh");
        assert_eq!(hits[6].file, fish);
        assert_eq!(hits[6].line_number, 1);
        assert_eq!(hits[6].tool, "zsh-autosuggestions");
    }

    #[test]
    fn test_scan_shell_configs_for_brew_shellenv() {
        let tmp = tempfile::tempdir().unwrap();
        let zprofile = tmp.path().join(".zprofile");
        let fish = tmp.path().join("config.fish");
        fs::write(
            &zprofile,
            "# eval \"$(/opt/homebrew/bin/brew shellenv)\"\n\
             eval \"$(/opt/homebrew/bin/brew shellenv)\"\n\
             export PATH=\"/opt/rpm/bin:$PATH\"\n",
        )
        .unwrap();
        fs::write(
            &fish,
            "/opt/homebrew/bin/brew shellenv | source\n",
        )
        .unwrap();

        let hits = scan_shell_configs_for_brew_shellenv(&[
            zprofile.clone(),
            fish.clone(),
            tmp.path().join("missing.rc"),
        ]);

        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].file, zprofile);
        assert_eq!(hits[0].line_number, 2);
        assert_eq!(hits[0].tool, "brew shellenv");
        assert_eq!(hits[1].file, fish);
        assert_eq!(hits[1].line_number, 1);
        assert_eq!(hits[1].tool, "brew shellenv");
    }

    #[test]
    fn test_decide_homebrew_cutover_all_guards() {
        assert_eq!(
            decide_homebrew_cutover(false, true, true, &[], &[]),
            CutoverDecision::SkipDryRun
        );
        assert_eq!(
            decide_homebrew_cutover(true, false, true, &[], &[]),
            CutoverDecision::SkipDevMode
        );
        assert_eq!(
            decide_homebrew_cutover(false, false, false, &[], &[]),
            CutoverDecision::SkipUnverified
        );
        assert_eq!(
            decide_homebrew_cutover(
                false,
                false,
                true,
                &["node".to_string(), "gh".to_string()],
                &["gh".to_string()]
            ),
            CutoverDecision::SkipDependents(vec!["node".to_string()])
        );
        assert_eq!(
            decide_homebrew_cutover(
                false,
                false,
                true,
                &["gh".to_string()],
                &["GH".to_string()]
            ),
            CutoverDecision::RunUninstall
        );
    }

    #[test]
    fn test_parse_non_relocatable_choice() {
        assert_eq!(
            parse_non_relocatable_choice("1").unwrap(),
            NonRelocatableAction::Patch
        );
        assert_eq!(
            parse_non_relocatable_choice("patch").unwrap(),
            NonRelocatableAction::Patch
        );
        assert_eq!(
            parse_non_relocatable_choice("").unwrap(),
            NonRelocatableAction::Skip
        );
        assert_eq!(
            parse_non_relocatable_choice("2").unwrap(),
            NonRelocatableAction::Skip
        );
        assert_eq!(
            parse_non_relocatable_choice("3").unwrap(),
            NonRelocatableAction::InstallUnpatched
        );
        assert!(parse_non_relocatable_choice("9").is_err());
    }

    #[test]
    fn test_migrate_cask_adopts_caskroom_wrapper_script_and_removes_hb_link() {
        let tmp = tempfile::tempdir().unwrap();
        let hb_prefix = tmp.path().join("homebrew");
        let caskroom = hb_prefix.join("Caskroom");
        let hb_bin = hb_prefix.join("bin");
        let apps = tmp.path().join("Applications");
        let recipes_dir = tmp.path().join("recipes");
        let rpm_prefix = tmp.path().join("rpm");
        fs::create_dir_all(&caskroom).unwrap();
        fs::create_dir_all(&hb_bin).unwrap();
        fs::create_dir_all(&apps).unwrap();

        let app_path = make_mock_app(&apps, "BetterDisplay.app", "5.3.3");
        let cr_ver = caskroom.join("betterdisplay/5.3.3");
        fs::create_dir_all(&cr_ver).unwrap();
        symlink(&app_path, cr_ver.join("BetterDisplay.app")).unwrap();

        let wrapper_script = cr_ver.join("betterdisplaycli.wrapper.sh");
        fs::write(
            &wrapper_script,
            "#!/bin/sh\nexec '/Applications/BetterDisplay.app/Contents/MacOS/BetterDisplay' \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&wrapper_script, fs::Permissions::from_mode(0o755)).unwrap();

        // Relative symlink like Homebrew creates: ../Caskroom/betterdisplay/5.3.3/betterdisplaycli.wrapper.sh
        let hb_link = hb_bin.join("betterdisplaycli");
        symlink(
            "../Caskroom/betterdisplay/5.3.3/betterdisplaycli.wrapper.sh",
            &hb_link,
        )
        .unwrap();

        let mut cache = UpdateCache::new(vec![]);
        let disc = discover_homebrew_casks(&caskroom, &apps, &[], &cache).unwrap();
        assert_eq!(disc.eligible.len(), 1);

        let info = make_cask_info("betterdisplay", "BetterDisplay", "BetterDisplay.app", "5.3.3");
        migrate_cask_in_dirs(
            &disc.eligible[0],
            Some(&info),
            None,
            HomebrewTrack::Default,
            &recipes_dir,
            &rpm_prefix,
            true,
            &mut cache,
            false,
            false,
        )
        .unwrap();

        // Wrapper copied as an executable file into rpm_prefix/bin/betterdisplaycli
        let adopted = rpm_prefix.join("bin/betterdisplaycli");
        let meta = fs::symlink_metadata(&adopted).unwrap();
        assert!(!meta.file_type().is_symlink());
        assert!(meta.is_file());
        assert_ne!(meta.permissions().mode() & 0o111, 0);
        assert!(fs::read_to_string(&adopted)
            .unwrap()
            .contains("/Applications/BetterDisplay.app"));

        // Old Homebrew symlink and Caskroom receipt removed
        assert!(fs::symlink_metadata(&hb_link).is_err());
        assert!(!caskroom.join("betterdisplay").exists());

        // Cache tracks bin/betterdisplaycli in installed_files
        let cached = cache.find_by_type("BetterDisplay", PackageType::App).unwrap();
        assert_eq!(cached.installed_files, vec!["bin/betterdisplaycli"]);
    }

    #[test]
    fn test_migrate_cask_adopts_app_bundle_symlink_and_preserves_hb_link_in_dev_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let hb_prefix = tmp.path().join("homebrew");
        let caskroom = hb_prefix.join("Caskroom");
        let hb_bin = hb_prefix.join("bin");
        let apps = tmp.path().join("Applications");
        let recipes_dir = tmp.path().join("recipes");
        let rpm_prefix = tmp.path().join("rpm");
        fs::create_dir_all(&caskroom).unwrap();
        fs::create_dir_all(&hb_bin).unwrap();
        fs::create_dir_all(&apps).unwrap();

        let app_path = make_mock_app(&apps, "Ghostty.app", "1.4.0");
        let in_bundle_cli = app_path.join("Contents/MacOS/ghostty");
        fs::write(&in_bundle_cli, b"ghostty-cli").unwrap();

        let cr_ver = caskroom.join("ghostty/1.4.0");
        fs::create_dir_all(&cr_ver).unwrap();
        symlink(&app_path, cr_ver.join("Ghostty.app")).unwrap();

        let hb_link = hb_bin.join("ghostty");
        symlink(&in_bundle_cli, &hb_link).unwrap();

        let mut cache = UpdateCache::new(vec![]);
        let disc = discover_homebrew_casks(&caskroom, &apps, &[], &cache).unwrap();

        let mut info = make_cask_info("ghostty", "Ghostty", "Ghostty.app", "1.4.0");
        info.cli_binaries = vec![CaskBinary {
            source: "Ghostty.app/Contents/MacOS/ghostty".to_string(),
            target: "ghostty".to_string(),
        }];

        migrate_cask_in_dirs(
            &disc.eligible[0],
            Some(&info),
            None,
            HomebrewTrack::Default,
            &recipes_dir,
            &rpm_prefix,
            false, // Dev Mode: preserve Homebrew symlink
            &mut cache,
            false,
            false,
        )
        .unwrap();

        // rpm_prefix/bin/ghostty created as symlink into Ghostty.app
        let rpm_link = rpm_prefix.join("bin/ghostty");
        assert_eq!(fs::read_link(&rpm_link).unwrap(), in_bundle_cli);
        // Homebrew symlink preserved when remove_hb_bin_links = false
        assert!(fs::symlink_metadata(&hb_link).unwrap().file_type().is_symlink());
        assert_eq!(
            cache.find_by_type("Ghostty", PackageType::App).unwrap().installed_files,
            vec!["bin/ghostty"]
        );
    }

    #[test]
    fn test_migrate_cask_refuses_to_overwrite_unmanaged_cli_in_rpm_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let hb_prefix = tmp.path().join("homebrew");
        let caskroom = hb_prefix.join("Caskroom");
        let hb_bin = hb_prefix.join("bin");
        let apps = tmp.path().join("Applications");
        let recipes_dir = tmp.path().join("recipes");
        let rpm_prefix = tmp.path().join("rpm");
        fs::create_dir_all(&caskroom).unwrap();
        fs::create_dir_all(&hb_bin).unwrap();
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(rpm_prefix.join("bin")).unwrap();

        let app_path = make_mock_app(&apps, "CustomApp.app", "1.0.0");
        let cr_ver = caskroom.join("customapp/1.0.0");
        fs::create_dir_all(&cr_ver).unwrap();
        symlink(&app_path, cr_ver.join("CustomApp.app")).unwrap();

        let wrapper = cr_ver.join("customcli.wrapper.sh");
        fs::write(&wrapper, b"#!/bin/sh\necho hb\n").unwrap();
        let hb_link = hb_bin.join("customcli");
        symlink(&wrapper, &hb_link).unwrap();

        // Existing unmanaged file at rpm_prefix/bin/customcli
        let existing_unmanaged = rpm_prefix.join("bin/customcli");
        fs::write(&existing_unmanaged, b"user-script").unwrap();

        let mut cache = UpdateCache::new(vec![]);
        let disc = discover_homebrew_casks(&caskroom, &apps, &[], &cache).unwrap();
        let info = make_cask_info("customapp", "CustomApp", "CustomApp.app", "1.0.0");

        migrate_cask_in_dirs(
            &disc.eligible[0],
            Some(&info),
            None,
            HomebrewTrack::Default,
            &recipes_dir,
            &rpm_prefix,
            true,
            &mut cache,
            false,
            false,
        )
        .unwrap();

        // Unmanaged file untouched, HB symlink untouched, not claimed in installed_files
        assert_eq!(fs::read_to_string(&existing_unmanaged).unwrap(), "user-script");
        assert!(fs::symlink_metadata(&hb_link).unwrap().file_type().is_symlink());
        assert!(cache
            .find_by_type("CustomApp", PackageType::App)
            .unwrap()
            .installed_files
            .is_empty());
    }

    #[test]
    fn test_select_migration_track_switches_dead_404_cask_to_github_upstream() {
        let gh_url =
            "https://github.com/balena-io/etcher/releases/download/v2.1.4/balenaEtcher-2.1.4-arm64.dmg";
        let track = select_migration_track(HomebrewTrack::Default, true, gh_url);
        assert_eq!(track, HomebrewTrack::Upstream);

        let mut info = make_cask_info("balenaetcher", "Etcher", "balenaEtcher.app", "2.1.4");
        info.download_url = gh_url.to_string();
        let toml_str = cli::generate_cask_recipe_toml(&info, track, false);
        let parsed: Recipe = toml::from_str(&toml_str).unwrap();
        assert!(matches!(
            parsed.source,
            crate::recipe::SourceConfig::GithubRelease { ref locator, .. } if locator == "balena-io/etcher"
        ));
        assert!(matches!(
            parsed.livecheck,
            crate::recipe::LivecheckConfig::GithubLatestRelease
        ));

        // Live cask (not 404) preserves Default verified track
        assert_eq!(
            select_migration_track(HomebrewTrack::Default, false, gh_url),
            HomebrewTrack::Default
        );
        // Dead 404 cask with non-GitHub URL preserves Default track
        assert_eq!(
            select_migration_track(
                HomebrewTrack::Default,
                true,
                "https://example.com/downloads/app.dmg"
            ),
            HomebrewTrack::Default
        );
    }

    #[test]
    fn test_discover_and_migrate_font_cask_adopts_without_touching_fonts() {
        let tmp = tempfile::tempdir().unwrap();
        let caskroom = tmp.path().join("Caskroom");
        let fonts_dir = tmp.path().join("Fonts");
        let recipes_dir = tmp.path().join("recipes");
        let ver_dir = caskroom.join("font-0xproto-nerd-font/3.5.1");
        fs::create_dir_all(&ver_dir).unwrap();
        fs::create_dir_all(&fonts_dir).unwrap();
        fs::create_dir_all(&recipes_dir).unwrap();

        let reg = fonts_dir.join("0xProtoNerdFont-Regular.ttf");
        let bold = fonts_dir.join("0xProtoNerdFont-Bold.ttf");
        fs::write(&reg, b"reg-bytes").unwrap();
        fs::write(&bold, b"bold-bytes").unwrap();
        symlink(&reg, ver_dir.join("0xProtoNerdFont-Regular.ttf")).unwrap();
        symlink(&bold, ver_dir.join("0xProtoNerdFont-Bold.ttf")).unwrap();

        let mut cache = UpdateCache::new(vec![]);
        let disc = discover_homebrew_fonts(&caskroom, &fonts_dir, &[], &cache).unwrap();
        assert_eq!(disc.eligible.len(), 1);
        assert_eq!(disc.eligible[0].token, "font-0xproto-nerd-font");
        assert_eq!(
            disc.eligible[0].font_files,
            vec!["0xProtoNerdFont-Bold.ttf", "0xProtoNerdFont-Regular.ttf"]
        );

        // Also ensure discover_homebrew_casks skips it with a font hint
        let apps_dir = tmp.path().join("Applications");
        fs::create_dir_all(&apps_dir).unwrap();
        let app_disc = discover_homebrew_casks(&caskroom, &apps_dir, &[], &cache).unwrap();
        assert!(app_disc.eligible.is_empty());
        assert_eq!(app_disc.skipped.len(), 1);
        assert!(app_disc.skipped[0].reason.contains("--fonts"));

        let mut info = make_cask_info(
            "font-0xproto-nerd-font",
            "0xProto Nerd Font",
            "",
            "3.5.1",
        );
        info.font_files = disc.eligible[0].font_files.clone();
        info.download_url =
            "https://github.com/ryanoasis/nerd-fonts/releases/download/v3.5.1/0xProto.tar.xz"
                .to_string();

        // Dry run modifies nothing
        migrate_font_in_dirs(
            &disc.eligible[0],
            Some(&info),
            None,
            HomebrewTrack::Default,
            &recipes_dir,
            &fonts_dir,
            &mut cache,
            true,
        )
        .unwrap();
        assert!(caskroom.join("font-0xproto-nerd-font").exists());
        assert!(!recipes_dir.join("homebrew/font/font-0xproto-nerd-font.toml").exists());

        // Real migration adopts into cache, writes recipe, removes Caskroom entry, preserves fonts
        let migrated_name = migrate_font_in_dirs(
            &disc.eligible[0],
            Some(&info),
            None,
            HomebrewTrack::Default,
            &recipes_dir,
            &fonts_dir,
            &mut cache,
            false,
        )
        .unwrap();
        assert_eq!(migrated_name, "0xProto Nerd Font");
        assert!(!caskroom.join("font-0xproto-nerd-font").exists());
        assert_eq!(fs::read(&reg).unwrap(), b"reg-bytes");
        assert_eq!(fs::read(&bold).unwrap(), b"bold-bytes");

        let recipe_toml =
            fs::read_to_string(recipes_dir.join("homebrew/font/font-0xproto-nerd-font.toml"))
                .unwrap();
        let parsed: Recipe = toml::from_str(&recipe_toml).unwrap();
        assert_eq!(parsed.package_type, PackageType::Font);
        assert_eq!(parsed.font_files, disc.eligible[0].font_files);

        let entry = cache
            .find_by_type("0xProto Nerd Font", PackageType::Font)
            .unwrap();
        assert!(entry.managed);
        assert_eq!(entry.installed_files, disc.eligible[0].font_files);
    }
}
