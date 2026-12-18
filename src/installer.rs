use crate::cache::{self, CachedApp, UpdateCache};
use crate::formula;
use crate::local;
use crate::network;
use crate::progress::{
    self, ActiveDownloadSlot, InstallProgress, MultiDownloadDisplay, TreeTranscript,
    TREE_LAST_INDENT, TREE_TRUNK_INDENT,
};
use crate::recipe::{self, CaskBinary, PackageType, Recipe, SourceConfig};
use crate::tool_installer;
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

pub const MAX_CONCURRENT_DOWNLOADS: usize = 3;

use crate::paths;

/// Reads the update cache that `update` wrote to `local/cache.toml`.
pub fn load_update_cache() -> Result<UpdateCache, String> {
    cache::load_cache()
}

/// Returns only apps marked update_available with a non-empty download URL.
pub fn apps_ready_to_upgrade() -> Result<Vec<CachedApp>, String> {
    let cache = load_update_cache()?;
    Ok(cache::pending_upgrades(&cache)
        .into_iter()
        .cloned()
        .collect())
}

/// Formats the package name, version transition, and optional origin badge for a tree branch.
pub fn format_tree_branch_suffix(
    task: &BatchInstallTask,
    is_upgrade: bool,
    include_origin: bool,
) -> String {
    let ver_display = match (&task.local_version, is_upgrade) {
        (Some(local_ver), true) => format!("([{}] → [{}])", local_ver, task.remote_version),
        _ => format!("[{}]", task.remote_version),
    };
    let origin = if include_origin {
        task.origin_badge.as_str()
    } else {
        ""
    };
    format!("\x1b[1m{}\x1b[0m {}{}", task.name, ver_display, origin)
}

/// Formats a package branch header line inside the Download or Install tree (`├─` / `└─`).
pub fn format_tree_branch_header(
    branch: &str,
    task: &BatchInstallTask,
    is_upgrade: bool,
    include_origin: bool,
) -> String {
    format!(
        "  \x1b[38;2;90;90;90m{}\x1b[0m {}",
        branch,
        format_tree_branch_suffix(task, is_upgrade, include_origin)
    )
}
/// Represents a single resolved application or CLI tool ready for the two-phase Download → Install tree pipeline.
#[derive(Clone, Debug)]
pub struct BatchInstallTask {
    pub name: String,
    pub package_type: PackageType,
    pub bundle_name: String,
    pub suite_dir: Option<String>,
    pub extra_bundles: Vec<String>,
    pub font_files: Vec<String>,
    pub local_version: Option<String>,
    pub remote_version: String,
    pub download_url: String,
    pub expected_sha256: Option<String>,
    pub quarantine_strip: bool,
    pub origin_badge: String,
    pub recipe: Option<Recipe>,
    pub cellar: String,
    pub is_requested: bool,
    pub required_by: Vec<String>,
    pub patch_binary_prefixes: bool,
}

impl Default for BatchInstallTask {
    fn default() -> Self {
        Self {
            name: String::new(),
            package_type: PackageType::App,
            bundle_name: String::new(),
            suite_dir: None,
            extra_bundles: Vec::new(),
            font_files: Vec::new(),
            local_version: None,
            remote_version: String::new(),
            download_url: String::new(),
            expected_sha256: None,
            quarantine_strip: true,
            origin_badge: String::new(),
            recipe: None,
            cellar: String::new(),
            is_requested: true,
            required_by: Vec::new(),
            patch_binary_prefixes: false,
        }
    }
}

fn ensure_app_suffix(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.ends_with(".app") {
        trimmed.to_string()
    } else {
        format!("{}.app", trimmed)
    }
}

impl BatchInstallTask {
    pub fn target_names(&self) -> Vec<String> {
        if self.package_type == PackageType::Tool {
            return Vec::new();
        }
        if let Some(ref suite) = self.suite_dir {
            let trimmed = suite.trim();
            if !trimmed.is_empty() {
                return vec![trimmed.to_string()];
            }
        }
        let mut names = Vec::new();
        let mut push_unique = |name: String| {
            if !names
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(&name))
            {
                names.push(name);
            }
        };
        if !self.bundle_name.trim().is_empty() {
            push_unique(ensure_app_suffix(&self.bundle_name));
        } else if !self.name.trim().is_empty() {
            push_unique(ensure_app_suffix(&self.name));
        }
        for extra in &self.extra_bundles {
            if !extra.trim().is_empty() {
                push_unique(ensure_app_suffix(extra));
            }
        }
        names
    }

    pub fn target_paths(&self) -> Vec<PathBuf> {
        self.target_names()
            .into_iter()
            .map(|n| PathBuf::from("/Applications").join(n))
            .collect()
    }

    pub fn primary_target_path(&self) -> PathBuf {
        self.target_paths()
            .into_iter()
            .next()
            .unwrap_or_else(|| PathBuf::from("/Applications").join(&self.name))
    }
}

/// Upgrades all pending apps and CLI tools using the unified two-phase Download → Install tree pipeline.
pub fn upgrade_pending(
    verbose: bool,
    clean: bool,
    force_quarantine_strip: bool,
) -> Result<usize, String> {
    let pending = apps_ready_to_upgrade().map_err(|e| {
        format!(
            "{}\nRun \x1b[1m{} update\x1b[0m first to refresh the cache.",
            e,
            paths::runner_cmd()
        )
    })?;

    if pending.is_empty() {
        return Ok(0);
    }

    ensure_staging()?;
    let recipes = recipe::load_recipes().unwrap_or_default();
    let current_cache = cache::load_cache_or_empty()?;
    let macos_major = formula::detect_host_macos_major();
    let arch = network::detect_mac_architecture();

    let mut tasks: Vec<BatchInstallTask> = Vec::new();
    let mut seen_tool_names: Vec<String> = Vec::new();

    for app in &pending {
        if !app.managed {
            println!(
                "  \x1b[33mSkipping unmanaged app\x1b[0m '{}'. Only rpm-managed packages can be upgraded.",
                app.name
            );
            continue;
        }

        if app.package_type == PackageType::Tool {
            let tool_recipe = match recipe::find_recipe_by_type(&app.name, &recipes, PackageType::Tool)
                .cloned()
                .or_else(|| formula::fetch_homebrew_formula(&app.name).ok())
            {
                Some(r) => {
                    // Refresh stored formula metadata from upstream so bottle/deps are current
                    let refreshed = formula::fetch_homebrew_formula(&r.name).unwrap_or(r);
                    let _ = formula::save_formula_recipe(&refreshed);
                    refreshed
                }
                None => {
                    return Err(format!(
                        "Could not resolve formula recipe for pending tool upgrade '{}'.",
                        app.name
                    ));
                }
            };

            let graph = formula::resolve_dependency_graph(
                &[tool_recipe],
                macos_major,
                arch,
                |dep_name| {
                    if let Some(local_r) =
                        recipe::find_recipe_by_type(dep_name, &recipes, PackageType::Tool)
                    {
                        if let Ok(live) = formula::fetch_homebrew_formula(&local_r.name) {
                            let _ = formula::save_formula_recipe(&live);
                            return Ok(live);
                        }
                        return Ok(local_r.clone());
                    }
                    let fetched = formula::fetch_homebrew_formula(dep_name)?;
                    let _ = formula::save_formula_recipe(&fetched);
                    Ok(fetched)
                },
            )?;

            for node in graph {
                if seen_tool_names
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(&node.recipe.name))
                {
                    continue;
                }
                let existing = current_cache.find_by_type(&node.recipe.name, PackageType::Tool);
                let is_self = node.recipe.name.eq_ignore_ascii_case(&app.name);

                // If dependency is already installed & managed at the right version, just ensure edge
                if !is_self {
                    if let Some(ex) = existing {
                        if ex.managed && ex.local_version == node.pkg_version {
                            let mut c = cache::load_cache_or_empty()?;
                            for parent in &node.required_by {
                                tool_installer::record_dependency_edge(&mut c, &node.recipe.name, parent);
                            }
                            let _ = cache::save_cache(&c);
                            continue;
                        }
                    }
                }

                seen_tool_names.push(node.recipe.name.clone());
                let mut tool_rec = node.recipe;
                if force_quarantine_strip {
                    tool_rec.quarantine_strip = true;
                }
                let q_strip = tool_rec.quarantine_strip;
                tasks.push(BatchInstallTask {
                    name: tool_rec.name.clone(),
                    package_type: PackageType::Tool,
                    bundle_name: String::new(),
                    suite_dir: None,
                    extra_bundles: Vec::new(),
                    font_files: Vec::new(),
                    local_version: existing.filter(|e| e.managed).map(|e| e.local_version.clone()),
                    remote_version: node.pkg_version,
                    download_url: node.bottle_file.url,
                    expected_sha256: if node.bottle_file.sha256.is_empty() {
                        None
                    } else {
                        Some(node.bottle_file.sha256)
                    },
                    quarantine_strip: q_strip,
                    origin_badge: format!(" {}", tool_rec.origin().colored_badge()),
                    recipe: Some(tool_rec),
                    cellar: node.bottle_file.cellar,
                    is_requested: existing
                        .map(|e| e.installed_on_request)
                        .unwrap_or(is_self && app.installed_on_request),
                    required_by: node.required_by,
                    patch_binary_prefixes: false,
                });
            }
            continue;
        }

        if app.package_type == PackageType::Font {
            let matching_recipe =
                recipe::find_recipe_by_type(&app.name, &recipes, PackageType::Font)
                    .or_else(|| recipe::find_recipe(&app.name, &recipes));
            let font_files = matching_recipe
                .map(|r| r.font_files.clone())
                .filter(|f| !f.is_empty())
                .unwrap_or_else(|| app.installed_files.clone());
            let quarantine_strip = matching_recipe
                .map(|r| r.quarantine_strip)
                .unwrap_or(true)
                || force_quarantine_strip;
            let expected_sha256 = matching_recipe
                .and_then(|r| r.sha256.clone())
                .or_else(|| app.sha256.clone());
            let origin_badge = matching_recipe
                .map(|r| format!(" {}", r.origin().colored_badge()))
                .unwrap_or_default();

            tasks.push(BatchInstallTask {
                name: app.name.clone(),
                package_type: PackageType::Font,
                font_files,
                local_version: Some(app.local_version.clone()),
                remote_version: app.remote_version.clone(),
                download_url: app.download_url.clone(),
                expected_sha256,
                quarantine_strip,
                origin_badge,
                recipe: matching_recipe.cloned(),
                ..Default::default()
            });
            continue;
        }

        let matching_recipe = recipe::find_recipe_by_type(&app.name, &recipes, PackageType::App)
            .or_else(|| recipe::find_recipe(&app.name, &recipes));
        let bundle_name = matching_recipe
            .map(|r| r.bundle_name.clone())
            .unwrap_or_else(|| app.name.clone());
        let suite_dir = matching_recipe.and_then(|r| r.suite_dir.clone());
        let extra_bundles = matching_recipe
            .map(|r| r.extra_bundles.clone())
            .unwrap_or_default();
        let quarantine_strip =
            matching_recipe.map(|r| r.quarantine_strip).unwrap_or(true) || force_quarantine_strip;
        let expected_sha256 = matching_recipe
            .and_then(|r| r.sha256.clone())
            .or_else(|| app.sha256.clone());
        let origin_badge = matching_recipe
            .map(|r| format!(" {}", r.origin().colored_badge()))
            .unwrap_or_default();

        tasks.push(BatchInstallTask {
            name: app.name.clone(),
            package_type: PackageType::App,
            bundle_name,
            suite_dir,
            extra_bundles,
            local_version: Some(app.local_version.clone()),
            remote_version: app.remote_version.clone(),
            download_url: app.download_url.clone(),
            expected_sha256,
            quarantine_strip,
            origin_badge,
            recipe: matching_recipe.cloned(),
            ..Default::default()
        });
    }

    if tasks.is_empty() {
        return Ok(0);
    }

    let count = execute_batch_pipeline(&tasks, true, verbose, clean)?;

    // Post-upgrade orphan cleanup for tools
    if let Ok(mut post_cache) = cache::load_cache_or_empty() {
        let cleaned = tool_installer::cleanup_orphaned_dependencies_in_prefix(
            &paths::tool_prefix_abs(),
            &mut post_cache,
            &paths::recipes_dir(),
        );
        if !cleaned.is_empty() {
            let _ = cache::save_cache(&post_cache);
            println!(
                "  \x1b[90mAuto-removed unused dependencies: {}\x1b[0m",
                cleaned.join(", ")
            );
        }
    }

    Ok(count)
}

pub(crate) fn check_unmanaged_app_targets(
    pkg_name: &str,
    install_hint: &str,
    targets: &[PathBuf],
    extra_managed_keys: &[&str],
) -> Result<(), String> {
    let mut keys: Vec<String> = vec![pkg_name.to_string()];
    for k in extra_managed_keys {
        if !k.trim().is_empty() {
            keys.push((*k).to_string());
        }
    }
    for target in targets {
        if let Some(fname) = target.file_name().and_then(|s| s.to_str()) {
            keys.push(fname.to_string());
            if let Some(stem) = fname.strip_suffix(".app") {
                keys.push(stem.to_string());
            }
        }
        let is_managed = keys.iter().any(|k| cache::was_managed(k));
        if target.exists() && !is_managed {
            let target_disp = target.display();
            return Err(format!(
                "'{}' is already installed at {} but is not managed by rpm.\n\
                 For security and system integrity, rpm will not overwrite applications installed outside this package manager.\n\
                 To manage '{}' with rpm:\n  \
                 1. Uninstall or remove '{}' (e.g. drag to Trash or run: rm -rf '{}')\n  \
                 2. Reinstall via rpm: {} install {}",
                pkg_name,
                target_disp,
                pkg_name,
                target_disp,
                target_disp,
                paths::runner_cmd(),
                install_hint
            ));
        }
    }
    Ok(())
}

/// Installs a batch of resolved recipes using the unified two-phase Download → Install tree pipeline.
pub fn install_recipes_batch(
    items: &[(Recipe, String, String)],
    verbose: bool,
    clean: bool,
) -> Result<usize, String> {
    if items.is_empty() {
        return Ok(0);
    }

    let all_recipes = recipe::load_recipes().unwrap_or_default();
    let mut tasks: Vec<BatchInstallTask> = Vec::new();

    for (recipe, remote_version, download_url) in items {
        check_conflicting_apps(recipe, &all_recipes)?;

        let alias = recipe
            .aliases
            .first()
            .map(|s| s.as_str())
            .unwrap_or(&recipe.name);
        let targets = recipe.install_target_paths();
        check_unmanaged_app_targets(&recipe.name, alias, &targets, &[&recipe.bundle_name])?;

        let dynamic_cask_sha = if recipe.sha256.is_none() {
            if let SourceConfig::HomebrewCask { cask } = &recipe.source {
                network::fetch_homebrew_cask_info(cask)
                    .ok()
                    .and_then(|i| i.sha256)
            } else {
                None
            }
        } else {
            None
        };
        let effective_sha = recipe.sha256.clone().or(dynamic_cask_sha);

        tasks.push(BatchInstallTask {
            name: recipe.name.clone(),
            package_type: recipe.package_type,
            bundle_name: recipe.bundle_name.clone(),
            suite_dir: recipe.suite_dir.clone(),
            extra_bundles: recipe.extra_bundles.clone(),
            local_version: None,
            remote_version: remote_version.clone(),
            download_url: download_url.clone(),
            expected_sha256: effective_sha,
            quarantine_strip: recipe.quarantine_strip,
            origin_badge: format!(" {}", recipe.origin().colored_badge()),
            recipe: Some(recipe.clone()),
            ..Default::default()
        });
    }

    execute_batch_pipeline(&tasks, false, verbose, clean)
}

/// Core two-phase tree pipeline:
/// 1. Downloads all packages in `tasks` under `==> Downloading N package(s)...`
/// 2. Connects via `│` trunk into `==> Installing N package(s)...`
/// 3. Installs `.app` bundles into `/Applications` or CLI tools into `tool_prefix`.
pub fn execute_batch_pipeline(
    tasks: &[BatchInstallTask],
    is_upgrade: bool,
    verbose: bool,
    clean: bool,
) -> Result<usize, String> {
    if tasks.is_empty() {
        return Ok(0);
    }

    ensure_staging()?;

    // Pre-flight unmanaged check for all app and font tasks
    for task in tasks {
        if task.download_url.is_empty() {
            return Err(format!("No download URL provided for '{}'", task.name));
        }
        if task.package_type == PackageType::Tool {
            continue;
        }
        let alias = task
            .recipe
            .as_ref()
            .and_then(|r| r.aliases.first().map(|s| s.as_str()))
            .unwrap_or(&task.name);
        if task.package_type == PackageType::Font {
            check_unmanaged_font_targets(&task.name, alias, &task.font_files)?;
            continue;
        }
        let targets = task.target_paths();
        check_unmanaged_app_targets(&task.name, alias, &targets, &[&task.bundle_name])?;
    }

    let mut transcript = TreeTranscript::new();
    let dl_pkg_word = if tasks.len() == 1 {
        "package"
    } else {
        "packages"
    };
    transcript.println(format!(
        "\x1b[1;34m==>\x1b[0m \x1b[1mDownloading {} {}...\x1b[0m",
        tasks.len(),
        dl_pkg_word
    ));

    let (downloaded_items, mut errors) = if tasks.len() == 1 {
        let mut items: Vec<(&BatchInstallTask, PathBuf, String)> = Vec::new();
        let mut errs: Vec<String> = Vec::new();
        let task = &tasks[0];
        transcript.println(format_tree_branch_header("└─", task, is_upgrade, true));
        match download_for_app_in_tree(
            &task.name,
            &task.remote_version,
            &task.download_url,
            task.expected_sha256.as_deref(),
            verbose,
            clean,
            TREE_TRUNK_INDENT,
            &mut transcript,
        ) {
            Ok((archive_path, sha256_hash)) => {
                items.push((task, archive_path, sha256_hash));
            }
            Err(e) => {
                transcript.println(format!(
                    "{}\x1b[31m✗\x1b[0m {}: {}",
                    TREE_TRUNK_INDENT, task.name, e
                ));
                errs.push(format!("{}: {}", task.name, e));
            }
        }
        (items, errs)
    } else {
        download_tasks_concurrently(tasks, is_upgrade, verbose, clean, &mut transcript)
    };

    let mut completed_names: Vec<String> = Vec::new();

    if !downloaded_items.is_empty() {
        transcript.println("  \x1b[38;2;90;90;90m│\x1b[0m");
        let inst_pkg_word = if downloaded_items.len() == 1 {
            "package"
        } else {
            "packages"
        };
        transcript.println(format!(
            "\x1b[1;34m==>\x1b[0m \x1b[1mInstalling {} {}...\x1b[0m",
            downloaded_items.len(),
            inst_pkg_word
        ));

        let total_to_install = downloaded_items.len();
        for (idx, (task, archive_path, sha256_hash)) in downloaded_items.into_iter().enumerate() {
            let is_last = idx + 1 == total_to_install;
            let branch = if is_last { "└─" } else { "├─" };
            let bar_indent = if is_last {
                TREE_LAST_INDENT
            } else {
                TREE_TRUNK_INDENT
            };

            transcript.println(format_tree_branch_header(branch, task, is_upgrade, false));

            let install_res = match task.package_type {
                PackageType::App => install_extracted_targets_in_tree(
                    &archive_path,
                    &task.name,
                    &task.bundle_name,
                    task.suite_dir.as_deref(),
                    &task.extra_bundles,
                    task.quarantine_strip,
                    verbose,
                    bar_indent,
                    &mut transcript,
                )
                .map(|()| {
                    local::set_path_rpm_version(&task.primary_target_path(), &task.remote_version);
                    let current_cache =
                        cache::load_cache_or_empty().unwrap_or_else(|_| UpdateCache::new(vec![]));
                    let prev_files = current_cache
                        .find_by_type(&task.name, PackageType::App)
                        .map(|a| a.installed_files.clone())
                        .unwrap_or_default();
                    let cli_binaries = task
                        .recipe
                        .as_ref()
                        .map(|r| r.cli_binaries.as_slice())
                        .unwrap_or(&[]);
                    let sync_outcome = sync_app_cli_binaries_in_dirs(
                        &task.name,
                        cli_binaries,
                        &prev_files,
                        Path::new("/Applications"),
                        &paths::tool_prefix_abs(),
                        &current_cache,
                    );
                    for w in &sync_outcome.warnings {
                        transcript.println(format!(
                            "{}\x1b[33mwarning:\x1b[0m {}",
                            bar_indent, w
                        ));
                    }
                    if verbose && !sync_outcome.linked.is_empty() {
                        transcript.println(format!(
                            "{}\x1b[90m↳ Linked CLI: {}\x1b[0m",
                            bar_indent,
                            sync_outcome.linked.join(", ")
                        ));
                    }
                    if let Err(e) = mark_managed(
                        &task.name,
                        &task.remote_version,
                        &task.remote_version,
                        &task.download_url,
                        Some(sha256_hash.clone()),
                        Some(sync_outcome.installed_files),
                    ) {
                        transcript.println(format!(
                            "{}\x1b[33mwarning:\x1b[0m installed but failed to update cache: {}",
                            bar_indent, e
                        ));
                    }
                }),
                PackageType::Tool => {
                    let est = estimate_archive_uncompressed_size(&archive_path);
                    let mut install_progress =
                        InstallProgress::with_tree(est, bar_indent, Some(&mut transcript));
                    let tool_rec = task.recipe.as_ref().ok_or_else(|| {
                        format!("Missing recipe metadata for CLI tool '{}'", task.name)
                    });
                    let res = tool_rec.and_then(|rec| {
                        tool_installer::install_tool_archive_to_system(
                            &archive_path,
                            rec,
                            &task.remote_version,
                            &task.cellar,
                            &task.download_url,
                            sha256_hash.clone(),
                            task.is_requested,
                            &task.required_by,
                            task.patch_binary_prefixes,
                        )
                    });
                    match res {
                        Ok(()) => {
                            install_progress.finish(est);
                            Ok(())
                        }
                        Err(e) => {
                            install_progress.clear();
                            Err(e)
                        }
                    }
                }
                PackageType::Font => {
                    let est = estimate_archive_uncompressed_size(&archive_path);
                    let mut install_progress =
                        InstallProgress::with_tree(est, bar_indent, Some(&mut transcript));
                    let key = sanitize(&format!("{}-{}", task.name, task.remote_version));
                    let extract_res =
                        extract_font_sources(&archive_path, &key, &task.font_files);
                    let res = match extract_res {
                        Ok((sources, cleanup_dir, mounted_vol)) => {
                            let current_cache = cache::load_cache_or_empty()
                                .unwrap_or_else(|_| UpdateCache::new(vec![]));
                            let prev_files = current_cache
                                .find_by_type(&task.name, PackageType::Font)
                                .map(|a| a.installed_files.clone())
                                .unwrap_or_default();
                            let install_outcome = install_font_files_atomic(
                                &sources,
                                &task.name,
                                &prev_files,
                                task.quarantine_strip,
                                &paths::fonts_dir(),
                                &current_cache,
                            );
                            if let Some(vol) = mounted_vol {
                                let _ = Command::new("hdiutil")
                                    .args(["detach", vol.to_str().unwrap_or_default(), "-force", "-quiet"])
                                    .output();
                                let _ = fs::remove_dir_all(&vol);
                            }
                            if let Some(dir) = cleanup_dir {
                                let _ = fs::remove_dir_all(&dir);
                            }
                            install_outcome
                        }
                        Err(e) => Err(e),
                    };
                    match res {
                        Ok(installed_files) => {
                            install_progress.finish(est);
                            if let Err(e) = mark_font_managed(
                                &task.name,
                                &task.remote_version,
                                &task.remote_version,
                                &task.download_url,
                                Some(sha256_hash.clone()),
                                installed_files,
                            ) {
                                transcript.println(format!(
                                    "{}\x1b[33mwarning:\x1b[0m installed but failed to update cache: {}",
                                    bar_indent, e
                                ));
                            }
                            Ok(())
                        }
                        Err(e) => {
                            install_progress.clear();
                            Err(e)
                        }
                    }
                }
            };

            match install_res {
                Ok(()) => {
                    completed_names.push(task.name.clone());
                }
                Err(e) => {
                    transcript.println(format!(
                        "{}\x1b[31m✗\x1b[0m {}: {}",
                        bar_indent, task.name, e
                    ));
                    errors.push(format!("{}: {}", task.name, e));
                }
            }
        }
    }

    if !completed_names.is_empty() {
        println!(
            "\n\x1b[1;34m==>\x1b[0m \x1b[32m{} {} package(s).\x1b[0m",
            if is_upgrade { "Upgraded" } else { "Installed" },
            completed_names.len()
        );
    }

    if !errors.is_empty() {
        return Err(format!(
            "Finished with {} success(es) and {} failure(s):\n  - {}",
            completed_names.len(),
            errors.len(),
            errors.join("\n  - ")
        ));
    }

    Ok(completed_names.len())
}

/// Compatibility handler: Checks if any application or tool conflicting with `recipe` is currently installed.
/// Returns an error if an installed conflicting package is found.
pub fn check_conflicting_apps(recipe: &Recipe, recipes: &[Recipe]) -> Result<(), String> {
    if recipe.is_tool() {
        let cache = cache::load_cache_or_empty()?;
        return tool_installer::check_tool_conflicts(recipe, recipes, &cache);
    }

    // 1. Direct conflicts listed in this recipe's configuration
    for conflict in &recipe.conflicting_applications {
        if let Some(err) = check_one_conflict(recipe, conflict, recipes) {
            return Err(err);
        }
    }

    // 2. Bidirectional conflicts: check if any already-installed recipe conflicts with this recipe
    for other in recipes {
        if other.name.eq_ignore_ascii_case(&recipe.name) && other.package_type == recipe.package_type {
            continue;
        }
        let conflicts_with_this = other.conflicting_applications.iter().any(|c| {
            recipe.matches(c)
                || (!recipe.bundle_name.is_empty() && c.eq_ignore_ascii_case(&recipe.bundle_name))
                || recipe
                    .suite_dir
                    .as_ref()
                    .map(|s| c.eq_ignore_ascii_case(s))
                    .unwrap_or(false)
                || recipe
                    .extra_bundles
                    .iter()
                    .any(|b| c.eq_ignore_ascii_case(b))
        });
        if conflicts_with_this {
            if other.is_tool() {
                if cache::was_managed_by_type(&other.name, PackageType::Tool) {
                    return Err(format!(
                        "Cannot install '{}' because conflicting tool '{}' is currently installed.\nTo resolve this, uninstall it first:\n  {} uninstall --tool {}",
                        recipe.name,
                        other.name,
                        paths::runner_cmd(),
                        other.name.to_lowercase()
                    ));
                }
                continue;
            }
            let other_targets = other.install_target_paths();
            let other_installed = local::get_recipe_local_version(other).is_some()
                || other_targets.iter().any(|p| p.exists());
            if other_installed {
                let target_path = other.primary_install_path();
                let target_disp = target_path.display().to_string();
                let is_managed = cache::was_managed_by_type(&other.name, other.package_type);
                let type_flag = if other.is_font() { " --font" } else { "" };
                let uninstall_hint = if is_managed {
                    let alias = other
                        .aliases
                        .first()
                        .map(|s| s.as_str())
                        .unwrap_or(&other.name);
                    format!(
                        "To resolve this, uninstall it first:\n  {} uninstall{} {}",
                        paths::runner_cmd(),
                        type_flag,
                        alias
                    )
                } else {
                    format!(
                        "To resolve this, remove it first:\n  rm -rf '{}'",
                        target_disp
                    )
                };
                return Err(format!(
                    "Cannot install '{}' because conflicting application '{}' is currently installed at {}.\n{}",
                    recipe.name, other.name, target_disp, uninstall_hint
                ));
            }
        }
    }

    Ok(())
}

fn check_one_conflict(recipe: &Recipe, conflict: &str, recipes: &[Recipe]) -> Option<String> {
    if let Some(target_recipe) = recipe::find_recipe(conflict, recipes) {
        if target_recipe.is_tool() {
            if cache::was_managed_by_type(&target_recipe.name, PackageType::Tool) {
                return Some(format!(
                    "Cannot install '{}' because conflicting tool '{}' is currently installed.\nTo resolve this, uninstall it first:\n  {} uninstall --tool {}",
                    recipe.name,
                    target_recipe.name,
                    paths::runner_cmd(),
                    target_recipe.name.to_lowercase()
                ));
            }
            return None;
        }
        let target_paths = target_recipe.install_target_paths();
        let is_installed = local::get_recipe_local_version(target_recipe).is_some()
            || target_paths.iter().any(|p| p.exists());
        if is_installed {
            let target_path = target_recipe.primary_install_path();
            let target_disp = target_path.display().to_string();
            let is_managed =
                cache::was_managed_by_type(&target_recipe.name, target_recipe.package_type);
            let type_flag = if target_recipe.is_font() {
                " --font"
            } else {
                ""
            };
            let uninstall_hint = if is_managed {
                let alias = target_recipe
                    .aliases
                    .first()
                    .map(|s| s.as_str())
                    .unwrap_or(&target_recipe.name);
                format!(
                    "To resolve this, uninstall it first:\n  {} uninstall{} {}",
                    paths::runner_cmd(),
                    type_flag,
                    alias
                )
            } else {
                format!(
                    "To resolve this, remove it first:\n  rm -rf '{}'",
                    target_disp
                )
            };
            return Some(format!(
                "Cannot install '{}' because conflicting application '{}' is currently installed at {}.\n{}",
                recipe.name, target_recipe.name, target_disp, uninstall_hint
            ));
        }
    } else {
        // Not a known recipe name: check if bundle or app exists directly in /Applications
        let clean_bundle = if conflict.ends_with(".app") {
            conflict.to_string()
        } else {
            format!("{}.app", conflict)
        };
        let target_path = PathBuf::from(format!("/Applications/{}", clean_bundle));
        if target_path.exists() {
            let is_managed = cache::was_managed(conflict) || cache::was_managed(&clean_bundle);
            let uninstall_hint = if is_managed {
                format!(
                    "To resolve this, uninstall it first:\n  {} uninstall {}",
                    paths::runner_cmd(),
                    conflict
                )
            } else {
                format!(
                    "To resolve this, remove it first:\n  rm -rf '/Applications/{}'",
                    clean_bundle
                )
            };
            return Some(format!(
                "Cannot install '{}' because conflicting application '{}' is currently installed at /Applications/{}.\n{}",
                recipe.name, conflict, clean_bundle, uninstall_hint
            ));
        }
    }
    None
}

/// Install one app by Recipe configuration.
pub fn install_recipe(
    recipe: &Recipe,
    remote_version: &str,
    download_url: &str,
    verbose: bool,
    clean: bool,
) -> Result<(), String> {
    install_recipes_batch(
        &[(
            recipe.clone(),
            remote_version.to_string(),
            download_url.to_string(),
        )],
        verbose,
        clean,
    )
    .map(|_| ())
}

/// Backwards-compatible install helper.
#[allow(dead_code)]
pub fn install_app(name: &str, remote_version: &str, download_url: &str) -> Result<(), String> {
    let recipes = recipe::load_recipes().unwrap_or_default();
    if let Some(r) = recipe::find_recipe(name, &recipes) {
        return install_recipe(r, remote_version, download_url, false, false);
    }

    let bundle_name = format!("{}.app", name);
    println!(
        "\x1b[1;34m==>\x1b[0m Installing \x1b[1m{}\x1b[0m ([{}])",
        name, remote_version
    );

    let calculated_hash = install_bundle_pipeline(
        name,
        &bundle_name,
        remote_version,
        download_url,
        None,
        true,
        false,
        false,
    )?;

    mark_managed(
        name,
        remote_version,
        remote_version,
        download_url,
        Some(calculated_hash),
        None,
    )?;

    println!("  \x1b[32m✓\x1b[0m {} installed successfully.", name);
    Ok(())
}

pub const FONT_EXTENSIONS: &[&str] = &["ttf", "otf", "ttc", "otc", "woff", "woff2", "dfont"];

pub fn is_font_filename(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.starts_with('.') || trimmed.starts_with("._") {
        return false;
    }
    Path::new(trimmed)
        .extension()
        .and_then(|s| s.to_str())
        .map(|ext| {
            FONT_EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
        .unwrap_or(false)
}

fn is_safe_font_basename(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.contains(['/', '\\']) {
        return false;
    }
    let mut comps = Path::new(trimmed).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

pub fn check_unmanaged_font_targets_in_dir(
    pkg_name: &str,
    install_hint: &str,
    font_files: &[String],
    fonts_dir: &Path,
    cache: &UpdateCache,
) -> Result<(), String> {
    for raw in font_files {
        let basename = raw.trim();
        if !is_safe_font_basename(basename) {
            return Err(format!(
                "Invalid font filename '{}' in recipe '{}'",
                raw, pkg_name
            ));
        }
        let target = fonts_dir.join(basename);
        if fs::symlink_metadata(&target).is_ok() {
            if let Some(owner) = cache.font_file_owner(basename) {
                if owner.name.eq_ignore_ascii_case(pkg_name) {
                    continue;
                }
                return Err(format!(
                    "Font file '{}' is already owned by rpm-managed font '{}'.",
                    target.display(),
                    owner.name
                ));
            }
            return Err(format!(
                "'{}' cannot be installed because '{}' already exists at {} and is not managed by rpm.\n\
                 Remove or back up '{}' first (or run '{} migrate --fonts' if installed via Homebrew), then run:\n  \
                 {} install --font {}",
                pkg_name,
                basename,
                target.display(),
                target.display(),
                paths::runner_cmd(),
                paths::runner_cmd(),
                install_hint
            ));
        }
    }
    Ok(())
}

pub fn check_unmanaged_font_targets(
    pkg_name: &str,
    install_hint: &str,
    font_files: &[String],
) -> Result<(), String> {
    let cache = cache::load_cache_or_empty().unwrap_or_else(|_| UpdateCache::new(vec![]));
    check_unmanaged_font_targets_in_dir(
        pkg_name,
        install_hint,
        font_files,
        &paths::fonts_dir(),
        &cache,
    )
}

fn collect_font_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let fname = entry.file_name().to_string_lossy().to_string();
        if fname.starts_with('.') || fname == "__MACOSX" {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_font_files_recursive(&path, out);
        } else if meta.is_file() && is_font_filename(&fname) {
            out.push(path);
        }
    }
}

fn extract_font_sources(
    archive_path: &Path,
    sanitized_key: &str,
    expected_font_files: &[String],
) -> Result<(Vec<(String, PathBuf)>, Option<PathBuf>, Option<PathBuf>), String> {
    let name_lower = archive_path
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("")
        .to_lowercase();

    let (search_root, cleanup_dir, mounted_vol): (PathBuf, Option<PathBuf>, Option<PathBuf>) =
        if is_font_filename(&name_lower) {
            let basename = archive_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("font.ttf")
                .to_string();
            return Ok((vec![(basename, archive_path.to_path_buf())], None, None));
        } else if name_lower.ends_with(".dmg") {
            let mount = staging_path().join(format!("mnt-font-{}", sanitized_key));
            let _ = fs::remove_dir_all(&mount);
            fs::create_dir_all(&mount)
                .map_err(|e| format!("Failed to create font mount point: {}", e))?;
            let output = Command::new("hdiutil")
                .args([
                    "attach",
                    "-nobrowse",
                    "-readonly",
                    "-noverify",
                    "-noautoopen",
                    "-mountpoint",
                    mount.to_str().unwrap_or_default(),
                    archive_path.to_str().unwrap_or_default(),
                ])
                .output()
                .map_err(|e| format!("Failed to run hdiutil attach: {}", e))?;
            if !output.status.success() {
                let _ = fs::remove_dir_all(&mount);
                return Err(format!(
                    "hdiutil attach failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            (mount.clone(), None, Some(mount))
        } else {
            let extract_root = staging_path().join(format!("extract-font-{}", sanitized_key));
            let _ = fs::remove_dir_all(&extract_root);
            fs::create_dir_all(&extract_root)
                .map_err(|e| format!("Failed to create font extract dir: {}", e))?;
            let status = if name_lower.ends_with(".zip") {
                Command::new("ditto")
                    .args([
                        "-x",
                        "-k",
                        archive_path.to_str().unwrap_or_default(),
                        extract_root.to_str().unwrap_or_default(),
                    ])
                    .output()
                    .map_err(|e| format!("Failed to run ditto: {}", e))?
            } else {
                let tar_flag = if name_lower.ends_with(".tar.xz") || name_lower.ends_with(".txz") {
                    "-xJf"
                } else if name_lower.ends_with(".tar.bz2") || name_lower.ends_with(".tbz2") {
                    "-xjf"
                } else if name_lower.ends_with(".tar.gz") || name_lower.ends_with(".tgz") {
                    "-xzf"
                } else if name_lower.ends_with(".tar") {
                    "-xf"
                } else {
                    let _ = fs::remove_dir_all(&extract_root);
                    return Err(format!(
                        "Unsupported font archive type '{}'. Expected font file, .zip, .tar.gz, .tar.xz, or .dmg",
                        name_lower
                    ));
                };
                Command::new("tar")
                    .args([
                        tar_flag,
                        archive_path.to_str().unwrap_or_default(),
                        "-C",
                        extract_root.to_str().unwrap_or_default(),
                    ])
                    .output()
                    .map_err(|e| format!("Failed to run tar: {}", e))?
            };
            if !status.status.success() {
                let _ = fs::remove_dir_all(&extract_root);
                return Err(format!(
                    "Failed to extract font archive {}: {}",
                    archive_path.display(),
                    String::from_utf8_lossy(&status.stderr).trim()
                ));
            }
            (extract_root.clone(), Some(extract_root), None)
        };

    let mut discovered = Vec::new();
    collect_font_files_recursive(&search_root, &mut discovered);

    let filter_set: Vec<String> = expected_font_files
        .iter()
        .map(|f| f.trim().to_lowercase())
        .filter(|f| !f.is_empty())
        .collect();

    let mut matched: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_lower: Vec<String> = Vec::new();
    discovered.sort();
    for path in discovered {
        let Some(fname) = path.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
            continue;
        };
        let lower = fname.to_lowercase();
        if !filter_set.is_empty() && !filter_set.contains(&lower) {
            continue;
        }
        if !seen_lower.contains(&lower) {
            seen_lower.push(lower);
            matched.push((fname, path));
        }
    }

    if matched.is_empty() {
        if let Some(ref vol) = mounted_vol {
            let _ = Command::new("hdiutil")
                .args(["detach", vol.to_str().unwrap_or_default(), "-force", "-quiet"])
                .output();
            let _ = fs::remove_dir_all(vol);
        }
        if let Some(ref dir) = cleanup_dir {
            let _ = fs::remove_dir_all(dir);
        }
        return Err(format!(
            "No matching font files found inside archive {}",
            archive_path.display()
        ));
    }

    matched.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    Ok((matched, cleanup_dir, mounted_vol))
}

pub(crate) fn install_font_files_atomic(
    sources: &[(String, PathBuf)],
    pkg_name: &str,
    prev_installed_files: &[String],
    quarantine_strip: bool,
    fonts_dir: &Path,
    cache: &UpdateCache,
) -> Result<Vec<String>, String> {
    if sources.is_empty() {
        return Err(format!("No font files provided to install for '{}'", pkg_name));
    }

    let names: Vec<String> = sources.iter().map(|(n, _)| n.trim().to_string()).collect();
    check_unmanaged_font_targets_in_dir(pkg_name, pkg_name, &names, fonts_dir, cache)?;

    fs::create_dir_all(fonts_dir).map_err(|e| {
        format!(
            "Failed to create fonts directory {}: {}",
            fonts_dir.display(),
            e
        )
    })?;

    let pid = std::process::id();
    let mut backups: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let mut installed_names: Vec<String> = Vec::with_capacity(sources.len());

    let copy_res = (|| -> Result<(), String> {
        for (idx, (basename, src)) in sources.iter().enumerate() {
            let clean_name = basename.trim();
            let dest = fonts_dir.join(clean_name);
            let bak_opt = if fs::symlink_metadata(&dest).is_ok() {
                let bak = fonts_dir.join(format!(".{}.rpm-bak-{}", clean_name, pid));
                let _ = fs::remove_file(&bak);
                fs::rename(&dest, &bak)
                    .map_err(|e| format!("Failed backing up {}: {}", dest.display(), e))?;
                Some(bak)
            } else {
                None
            };
            backups.push((dest.clone(), bak_opt));

            let tmp_dest = fonts_dir.join(format!(".{}.rpm-tmp-{}-{}", clean_name, pid, idx));
            let _ = fs::remove_file(&tmp_dest);
            fs::copy(src, &tmp_dest).map_err(|e| {
                let _ = fs::remove_file(&tmp_dest);
                format!("Failed copying font {}: {}", clean_name, e)
            })?;
            if quarantine_strip {
                let _ = local::remove_quarantine(&tmp_dest);
            }
            fs::rename(&tmp_dest, &dest).map_err(|e| {
                let _ = fs::remove_file(&tmp_dest);
                format!("Failed installing font {}: {}", dest.display(), e)
            })?;
            installed_names.push(clean_name.to_string());
        }
        Ok(())
    })();

    if let Err(err) = copy_res {
        for (dest, bak_opt) in backups.into_iter().rev() {
            let _ = fs::remove_file(&dest);
            if let Some(bak) = bak_opt {
                let _ = fs::rename(bak, &dest);
            }
        }
        return Err(err);
    }

    for (_, bak_opt) in backups {
        if let Some(bak) = bak_opt {
            let _ = fs::remove_file(bak);
        }
    }

    for old_name in prev_installed_files {
        let trimmed = old_name.trim();
        if !is_safe_font_basename(trimmed) {
            continue;
        }
        let still_present = installed_names
            .iter()
            .any(|cur| cur.eq_ignore_ascii_case(trimmed));
        if !still_present {
            let stale_path = fonts_dir.join(trimmed);
            let _ = fs::remove_file(&stale_path);
        }
    }

    Ok(installed_names)
}

fn mark_font_managed(
    name: &str,
    local_version: &str,
    remote_version: &str,
    download_url: &str,
    sha256: Option<String>,
    installed_files: Vec<String>,
) -> Result<(), String> {
    let mut cache = cache::load_cache_or_empty()?;
    let previous = cache.find_by_type(name, PackageType::Font).cloned();
    cache.upsert_by_type(CachedApp {
        name: previous
            .as_ref()
            .map(|a| a.name.clone())
            .unwrap_or_else(|| name.to_string()),
        package_type: PackageType::Font,
        local_version: local_version.to_string(),
        remote_version: remote_version.to_string(),
        download_url: download_url.to_string(),
        update_available: false,
        managed: true,
        sha256,
        installed_files,
        ..Default::default()
    });
    cache::save_cache(&cache)
}

pub(crate) fn uninstall_font_in_dirs(
    name: &str,
    fonts_dir: &Path,
    recipes_dir: &Path,
    cache: &mut UpdateCache,
) -> Result<Vec<String>, String> {
    let entry = cache
        .find_by_type(name, PackageType::Font)
        .cloned()
        .ok_or_else(|| {
            format!(
                "Font '{}' is not installed or managed by rpm.\nInstall it first with: {} install --font {}",
                name,
                paths::runner_cmd(),
                name.to_lowercase()
            )
        })?;

    if !entry.managed {
        return Err(format!(
            "Font '{}' is in cache but not marked as managed by rpm.",
            name
        ));
    }

    let mut removed = Vec::new();
    for raw in &entry.installed_files {
        let trimmed = raw.trim();
        if !is_safe_font_basename(trimmed) {
            continue;
        }
        let target = fonts_dir.join(trimmed);
        if fs::symlink_metadata(&target).is_ok() {
            fs::remove_file(&target).map_err(|e| {
                format!("Failed removing font file {}: {}", target.display(), e)
            })?;
            removed.push(trimmed.to_string());
        }
    }

    let canonical = entry.name.clone();
    if let Some(cached) = cache.find_by_type_mut(&canonical, PackageType::Font) {
        cached.managed = false;
        cached.local_version = "Not Installed".to_string();
        cached.update_available = !cached.download_url.is_empty() && !cached.remote_version.is_empty();
        cached.installed_files.clear();
    }
    cache.touch();

    let recipes = recipe::load_recipes_from_dir(recipes_dir).unwrap_or_default();
    if let Some(r) = recipe::find_recipe_by_type(&canonical, &recipes, PackageType::Font)
        .or_else(|| recipe::find_recipe_by_type(name, &recipes, PackageType::Font))
    {
        if matches!(r.origin(), recipe::RecipeOrigin::Homebrew { .. }) {
            for sub in ["font", "cask"] {
                for cand in std::iter::once(&r.name).chain(r.aliases.iter()) {
                    let p = recipes_dir
                        .join("homebrew")
                        .join(sub)
                        .join(format!("{}.toml", cand.to_lowercase()));
                    if p.exists() {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
        }
    }

    Ok(removed)
}

/// Safely removes a managed font's files from `fonts_dir()`, updates cache, and removes generated recipe.
pub fn uninstall_font(name: &str) -> Result<(), String> {
    let mut cache = cache::load_cache_or_empty()?;
    let removed = uninstall_font_in_dirs(name, &paths::fonts_dir(), &paths::recipes_dir(), &mut cache)?;
    cache::save_cache(&cache)?;
    println!(
        "  \x1b[32m✓\x1b[0m Uninstalled font '{}' ({} file(s) removed).",
        name,
        removed.len()
    );
    Ok(())
}

/// Remove a managed app from `/Applications` and clear its managed flag in the cache.
pub fn uninstall_app(name: &str) -> Result<(), String> {
    let mut cache = cache::load_cache_or_empty()?;
    let entry = cache
        .find_by_type(name, PackageType::App)
        .or_else(|| cache.find(name))
        .cloned();

    match &entry {
        Some(app) if app.managed => {}
        Some(_) => {
            return Err(format!(
                "{} is in the cache but not marked as managed by this tool.\n\
                 Only apps installed/upgraded via rpm can be uninstalled this way.",
                name
            ));
        }
        None => {
            return Err(format!(
                "{} is not in {} as a managed package.\n\
                 Install it first with \x1b[1m{} install {}\x1b[0m",
                name,
                cache::cache_file_path().display(),
                paths::runner_cmd(),
                name
            ));
        }
    }

    let tracked_files = entry
        .as_ref()
        .map(|a| a.installed_files.clone())
        .unwrap_or_default();

    let recipes = recipe::load_recipes().unwrap_or_default();
    let canonical = entry.as_ref().map(|a| a.name.as_str()).unwrap_or(name);
    let matched_recipe = recipe::find_recipe_by_type(name, &recipes, PackageType::App)
        .or_else(|| recipe::find_recipe_by_type(canonical, &recipes, PackageType::App))
        .or_else(|| recipe::find_recipe(name, &recipes))
        .or_else(|| recipe::find_recipe(canonical, &recipes));

    if let Some(r) = matched_recipe {
        if r.is_suite() {
            let target = r.primary_install_path();
            let running = local::is_suite_running(&target);
            if !running.is_empty() {
                for app in &running {
                    println!("  ⚠️  Warning: {} is currently running.", app);
                    println!("     Requesting application to quit...");
                    let _ = local::request_quit(app);
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            if target.exists() {
                println!(
                    "\x1b[1;34m==>\x1b[0m Removing suite \x1b[1m{}\x1b[0m...",
                    target.display()
                );
                local::unregister_suite_from_system(&target);
                fs::remove_dir_all(&target).map_err(|e| {
                    format!(
                        "Failed to remove {}: {}\n(You may need to quit the app or check permissions.)",
                        target.display(),
                        e
                    )
                })?;
            } else {
                println!(
                    "\x1b[33mwarning:\x1b[0m {} was not present; clearing managed state anyway.",
                    target.display()
                );
            }
        } else {
            let targets = r.install_target_paths();
            for target in &targets {
                let bname = target
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&r.bundle_name);
                if local::is_app_running(bname) {
                    println!("  ⚠️  Warning: {} is currently running.", bname);
                    println!("     Requesting application to quit...");
                    let _ = local::request_quit(bname);
                    std::thread::sleep(Duration::from_millis(500));
                }
                if target.exists() {
                    println!(
                        "\x1b[1;34m==>\x1b[0m Removing \x1b[1m{}\x1b[0m...",
                        target.display()
                    );
                    local::unregister_app_from_system(target);
                    fs::remove_dir_all(target).map_err(|e| {
                        format!(
                            "Failed to remove {}: {}\n(You may need to quit the app or check permissions.)",
                            target.display(),
                            e
                        )
                    })?;
                } else {
                    println!(
                        "\x1b[33mwarning:\x1b[0m {} was not present; clearing managed state anyway.",
                        target.display()
                    );
                }
            }
        }
    } else {
        let legacy_bundle = if canonical.ends_with(".app") {
            canonical.to_string()
        } else {
            format!("{}.app", canonical)
        };
        let target = PathBuf::from(format!("/Applications/{}", legacy_bundle));

        if local::is_app_running(&legacy_bundle) {
            println!("  ⚠️  Warning: {} is currently running.", legacy_bundle);
            println!("     Requesting application to quit...");
            let _ = local::request_quit(&legacy_bundle);
            std::thread::sleep(Duration::from_millis(500));
        }

        if target.exists() {
            println!(
                "\x1b[1;34m==>\x1b[0m Removing \x1b[1m{}\x1b[0m...",
                target.display()
            );
            local::unregister_app_from_system(&target);
            fs::remove_dir_all(&target).map_err(|e| {
                format!(
                    "Failed to remove {}: {}\n(You may need to quit the app or check permissions.)",
                    target.display(),
                    e
                )
            })?;
        } else {
            println!(
                "\x1b[33mwarning:\x1b[0m {} was not present; clearing managed state anyway.",
                target.display()
            );
        }
    }

    let removed_cli =
        remove_app_installed_files_in_prefix(&tracked_files, &paths::tool_prefix_abs());
    if !removed_cli.is_empty() {
        println!(
            "  \x1b[90m↳ Removed CLI link(s): {}\x1b[0m",
            removed_cli.join(", ")
        );
    }

    let app_opt = if cache
        .find_by_type_mut(canonical, PackageType::App)
        .is_some()
    {
        cache.find_by_type_mut(canonical, PackageType::App)
    } else {
        cache.find_mut(canonical)
    };
    if let Some(app) = app_opt {
        app.managed = false;
        app.local_version = "Not Installed".to_string();
        app.update_available = !app.download_url.is_empty() && !app.remote_version.is_empty();
        app.installed_files.clear();
    }
    cache.touch();
    cache::save_cache(&cache)?;

    // If this was an auto-generated Homebrew cask recipe, remove the recipe file from disk
    if let Some(r) = matched_recipe {
        recipe::remove_cask_recipe(r);
    } else {
        for candidate in [name, canonical] {
            let candidate_path = paths::recipes_dir()
                .join("homebrew")
                .join("cask")
                .join(format!("{}.toml", candidate.to_lowercase()));
            if candidate_path.exists() {
                let _ = fs::remove_file(&candidate_path);
            }
        }
    }

    println!("  \x1b[32m✓\x1b[0m {} uninstalled.", canonical);
    Ok(())
}

/// Unpacks a downloaded archive in staging, validates its `.app` / suite structure, strips quarantine,
/// and atomically installs it to `/Applications` while rendering an `InstallProgress` bar in the tree.
#[allow(clippy::too_many_arguments)]
fn install_extracted_targets_in_tree(
    archive_path: &Path,
    pkg_name: &str,
    bundle_name: &str,
    suite_dir: Option<&str>,
    extra_bundles: &[String],
    quarantine_strip: bool,
    verbose: bool,
    bar_indent: &'static str,
    transcript: &mut TreeTranscript,
) -> Result<(), String> {
    let initial_estimate = estimate_archive_uncompressed_size(archive_path);
    let mut install_progress =
        InstallProgress::with_tree(initial_estimate, bar_indent, Some(transcript));

    let extract_key = suite_dir
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            if !bundle_name.trim().is_empty() {
                Some(bundle_name)
            } else {
                None
            }
        })
        .unwrap_or(pkg_name);
    let sanitized_key = sanitize(extract_key);
    let is_suite = suite_dir.map(|s| !s.trim().is_empty()).unwrap_or(false);

    let pipeline_result = (|| -> Result<u64, String> {
        let (staged_items, total_bytes) = extract_app_targets(
            archive_path,
            &sanitized_key,
            bundle_name,
            suite_dir,
            extra_bundles,
            verbose,
            bar_indent,
            &mut install_progress,
        )?;

        if total_bytes > 0 {
            install_progress.set_total(total_bytes);
            install_progress.set_installed_bytes((total_bytes * 96) / 100);
        }

        // Defense-in-depth unmanaged check before touching /Applications
        let apps_dir = Path::new("/Applications");
        for (target_name, _) in &staged_items {
            let target = apps_dir.join(target_name);
            let stem = target_name.strip_suffix(".app").unwrap_or(target_name);
            if target.exists()
                && !cache::was_managed(pkg_name)
                && !cache::was_managed(target_name)
                && !cache::was_managed(stem)
                && !cache::was_managed(bundle_name)
            {
                return Err(format!(
                    "Target /Applications/{} already exists and is not managed by rpm. Refusing to overwrite.",
                    target_name
                ));
            }
        }

        install_staged_targets_atomic_in_dir(
            apps_dir,
            &staged_items,
            is_suite,
            quarantine_strip,
            verbose,
            bar_indent,
            &mut install_progress,
            total_bytes,
            true,
        )?;

        Ok(total_bytes)
    })();

    // Clean extract workspace; keep the downloaded archive in staging for cache/rollback
    let extract_root = staging_path().join(format!("extract-{}", sanitized_key));
    let _ = fs::remove_dir_all(&extract_root);

    match pipeline_result {
        Ok(final_bytes) => {
            install_progress.finish(Some(final_bytes));
            Ok(())
        }
        Err(e) => {
            install_progress.clear();
            Err(e)
        }
    }
}

/// Core pipeline: Download with SHA-256 verification, unpack, inspect, and atomically install.
fn install_bundle_pipeline(
    name: &str,
    bundle_name: &str,
    version: &str,
    download_url: &str,
    expected_sha256: Option<&str>,
    quarantine_strip: bool,
    verbose: bool,
    clean: bool,
) -> Result<String, String> {
    if download_url.is_empty() {
        return Err("No download URL provided".to_string());
    }

    let clean_bundle = ensure_app_suffix(bundle_name);
    let target = PathBuf::from(format!("/Applications/{}", clean_bundle));
    check_unmanaged_app_targets(name, &name.to_lowercase(), &[target], &[bundle_name])?;

    let mut transcript = TreeTranscript::new();
    let (archive_path, sha256_hash) = download_for_app_in_tree(
        name,
        version,
        download_url,
        expected_sha256,
        verbose,
        clean,
        TREE_TRUNK_INDENT,
        &mut transcript,
    )?;

    install_extracted_targets_in_tree(
        &archive_path,
        name,
        bundle_name,
        None,
        &[],
        quarantine_strip,
        verbose,
        TREE_LAST_INDENT,
        &mut transcript,
    )?;

    Ok(sha256_hash)
}

fn staging_path() -> PathBuf {
    paths::staging_dir()
}

fn ensure_staging() -> Result<(), String> {
    let dir = staging_path();
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create staging dir {}: {}", dir.display(), e))
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn filename_from_url(url: &str) -> String {
    url.split('/')
        .next_back()
        .filter(|s| !s.is_empty())
        .unwrap_or("download.bin")
        .split('?')
        .next()
        .unwrap_or("download.bin")
        .to_string()
}

fn calculate_file_sha256(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file =
        fs::File::open(path).map_err(|e| format!("Failed to open {}: {}", path.display(), e))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 32768];

    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("Failed reading {}: {}", path.display(), e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }

    Ok(format!("{:x}", hasher.finalize()))
}

/// Formats a byte count into a human-readable string (B, KB, MB, GB).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

/// Core cleanup logic operating on a given directory.
fn cleanup_dir(dir: &Path, app_query: Option<&str>, verbose: bool) -> Result<(usize, u64), String> {
    cleanup_dir_inner(dir, app_query, true, verbose)
}

fn cleanup_dir_inner(
    dir: &Path,
    app_query: Option<&str>,
    print_files: bool,
    verbose: bool,
) -> Result<(usize, u64), String> {
    if !dir.exists() {
        return Ok((0, 0));
    }

    let entries = fs::read_dir(dir)
        .map_err(|e| format!("Failed to read directory {}: {}", dir.display(), e))?;

    let recipes = recipe::load_recipes().unwrap_or_default();
    let matching_prefixes: Vec<String> = if let Some(q) = app_query {
        if let Some(r) = recipe::find_recipe(q, &recipes) {
            let mut prefixes = vec![format!("{}-", sanitize(&r.name).to_lowercase())];
            for alias in &r.aliases {
                prefixes.push(format!("{}-", sanitize(alias).to_lowercase()));
            }
            prefixes
        } else {
            vec![format!("{}-", sanitize(q).to_lowercase())]
        }
    } else {
        vec![]
    };

    let mut removed_count = 0usize;
    let mut total_bytes = 0u64;

    for entry in entries.flatten() {
        let path = entry.path();
        let file_name = entry.file_name().to_string_lossy().to_string();

        if file_name.starts_with('.') {
            continue;
        }

        let is_match = if matching_prefixes.is_empty() {
            true
        } else {
            matching_prefixes.iter().any(|p| {
                file_name.to_lowercase().starts_with(p) || file_name.to_lowercase().contains(p)
            })
        };

        if !is_match {
            continue;
        }

        if path.is_dir() {
            if let Ok(()) = fs::remove_dir_all(&path) {
                if verbose {
                    println!("  \x1b[32m✓\x1b[0m Removed temp directory {}", file_name);
                }
            }
            continue;
        }

        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        match fs::remove_file(&path) {
            Ok(()) => {
                removed_count += 1;
                total_bytes += size;
                if print_files {
                    println!(
                        "  \x1b[32m✓\x1b[0m Removed {} ({})",
                        file_name,
                        format_bytes(size)
                    );
                }
            }
            Err(e) => {
                eprintln!("  \x1b[31m✗\x1b[0m Failed to remove {}: {}", file_name, e);
            }
        }
    }

    Ok((removed_count, total_bytes))
}

fn auto_cleanup_dir(dir: &Path, verbose: bool) -> Result<(usize, u64), String> {
    if !dir.exists() {
        return Ok((0, 0));
    }

    if verbose {
        println!(
            "\x1b[1;34m==>\x1b[0m Auto-cleaning cached payloads in {}...",
            dir.display()
        );
    }

    let (removed_count, total_bytes) = cleanup_dir_inner(dir, None, verbose, verbose)?;
    if removed_count > 0 {
        println!(
            "\x1b[1;34m==>\x1b[0m Auto-cleaned {} cached file(s), freed {}.",
            removed_count,
            format_bytes(total_bytes)
        );
    }

    Ok((removed_count, total_bytes))
}

/// Automatically removes all cached staging payloads after an install or upgrade.
pub fn auto_cleanup_staging(verbose: bool) -> Result<(usize, u64), String> {
    auto_cleanup_dir(&staging_path(), verbose)
}

/// Removes cached payload archives and staging files.
/// If `app_query` is Some, only removes cached files matching that application.
/// If `app_query` is None, removes all cached payload archives in `local/staging`.
pub fn cleanup_staging(app_query: Option<&str>, verbose: bool) -> Result<(), String> {
    let staging = staging_path();
    if !staging.exists() {
        println!(
            "\x1b[1;34m==>\x1b[0m No cached payloads found in {}.",
            staging.display()
        );
        return Ok(());
    }

    println!(
        "\x1b[1;34m==>\x1b[0m Cleaning cached payloads in {}...",
        staging.display()
    );
    let (removed_count, total_bytes) = cleanup_dir(&staging, app_query, verbose)?;

    if removed_count == 0 {
        if let Some(q) = app_query {
            println!("  No cached payloads found matching '{}'.", q);
        } else {
            println!("  No cached payloads found.");
        }
    } else {
        println!(
            "\x1b[1;34m==>\x1b[0m Cleaned {} file(s), freed {} disk space.",
            removed_count,
            format_bytes(total_bytes)
        );
    }

    Ok(())
}

fn staging_dest_for_task(name: &str, version: &str, download_url: &str) -> PathBuf {
    let filename = filename_from_url(download_url);
    staging_path().join(format!(
        "{}-{}-{}",
        sanitize(name),
        sanitize(version),
        filename
    ))
}

fn purge_cached_payloads_for_app(name: &str, dest: &Path) {
    let prefix = format!("{}-", sanitize(name).to_lowercase());
    if let Ok(entries) = fs::read_dir(staging_path()) {
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().to_string();
            if fname.to_lowercase().starts_with(&prefix) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let _ = fs::remove_file(dest);
}

fn try_reuse_cached_payload(dest: &Path, expected_sha256: Option<&str>) -> Option<String> {
    if !dest.exists() || !dest.is_file() {
        return None;
    }
    let metadata = fs::metadata(dest).ok()?;
    if metadata.len() == 0 {
        return None;
    }
    let hash = calculate_file_sha256(dest).ok()?;
    let is_valid = match expected_sha256 {
        Some(expected) => hash.eq_ignore_ascii_case(expected),
        None => true,
    };
    if is_valid {
        Some(hash)
    } else {
        let _ = fs::remove_file(dest);
        None
    }
}

#[derive(Debug)]
enum DownloadEvent {
    Started {
        task_idx: usize,
    },
    Progress {
        task_idx: usize,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    FinishedCached {
        task_idx: usize,
        dest: PathBuf,
        hash: String,
    },
    FinishedDownload {
        task_idx: usize,
        dest: PathBuf,
        hash: String,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        elapsed: Duration,
    },
    Failed {
        task_idx: usize,
        error: String,
    },
}

fn run_concurrent_download_workers<F, H>(
    task_count: usize,
    max_concurrency: usize,
    worker_fn: F,
    mut on_event: H,
) where
    F: Fn(usize, &mpsc::Sender<DownloadEvent>) + Sync,
    H: FnMut(Option<DownloadEvent>),
{
    if task_count == 0 {
        return;
    }
    let next_idx = AtomicUsize::new(0);
    let worker_count = task_count.min(max_concurrency.max(1));
    let (tx, rx) = mpsc::channel::<DownloadEvent>();

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let worker_tx = tx.clone();
            let queue = &next_idx;
            let f = &worker_fn;
            scope.spawn(move || loop {
                let idx = queue.fetch_add(1, Ordering::Relaxed);
                if idx >= task_count {
                    break;
                }
                f(idx, &worker_tx);
            });
        }
        drop(tx);

        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(ev) => {
                    on_event(Some(ev));
                    while let Ok(queued) = rx.try_recv() {
                        on_event(Some(queued));
                    }
                    on_event(None);
                }
                Err(RecvTimeoutError::Timeout) => {
                    on_event(None);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    on_event(None);
                    break;
                }
            }
        }
    });
}

fn download_tasks_concurrently<'a>(
    tasks: &'a [BatchInstallTask],
    is_upgrade: bool,
    verbose: bool,
    clean: bool,
    transcript: &mut TreeTranscript,
) -> (Vec<(&'a BatchInstallTask, PathBuf, String)>, Vec<String>) {
    let dests: Vec<PathBuf> = tasks
        .iter()
        .map(|t| staging_dest_for_task(&t.name, &t.remote_version, &t.download_url))
        .collect();

    if clean {
        for (task, dest) in tasks.iter().zip(&dests) {
            purge_cached_payloads_for_app(&task.name, dest);
        }
    }

    download_tasks_concurrently_with(
        tasks,
        is_upgrade,
        verbose,
        clean,
        transcript,
        |task_idx, tx| {
            let task = &tasks[task_idx];
            let dest = &dests[task_idx];

            if !clean {
                if let Some(hash) =
                    try_reuse_cached_payload(dest, task.expected_sha256.as_deref())
                {
                    let _ = tx.send(DownloadEvent::FinishedCached {
                        task_idx,
                        dest: dest.clone(),
                        hash,
                    });
                    return;
                }
            }

            let _ = tx.send(DownloadEvent::Started { task_idx });
            let mut last_sent: Option<Instant> = None;
            let res = network::download_file_with_hash_callback(
                &task.download_url,
                dest,
                task.expected_sha256.as_deref(),
                |downloaded_bytes, total_bytes| {
                    let should_send = downloaded_bytes == 0
                        || last_sent
                            .map(|t| t.elapsed() >= Duration::from_millis(40))
                            .unwrap_or(true);
                    if should_send {
                        last_sent = Some(Instant::now());
                        let _ = tx.send(DownloadEvent::Progress {
                            task_idx,
                            downloaded_bytes,
                            total_bytes,
                        });
                    }
                },
            );

            match res {
                Ok((hash, downloaded_bytes, total_bytes, elapsed)) => {
                    let _ = tx.send(DownloadEvent::FinishedDownload {
                        task_idx,
                        dest: dest.clone(),
                        hash,
                        downloaded_bytes,
                        total_bytes,
                        elapsed,
                    });
                }
                Err(error) => {
                    let _ = tx.send(DownloadEvent::Failed { task_idx, error });
                }
            }
        },
    )
}

fn download_tasks_concurrently_with<'a, F>(
    tasks: &'a [BatchInstallTask],
    is_upgrade: bool,
    verbose: bool,
    clean: bool,
    transcript: &mut TreeTranscript,
    worker_fn: F,
) -> (Vec<(&'a BatchInstallTask, PathBuf, String)>, Vec<String>)
where
    F: Fn(usize, &mpsc::Sender<DownloadEvent>) + Sync,
{
    let mut display = MultiDownloadDisplay::new();
    let mut active_slots: Vec<ActiveDownloadSlot> = Vec::new();
    let mut results: Vec<Option<Result<(PathBuf, String), String>>> = vec![None; tasks.len()];
    let mut completed_count: usize = 0;
    let mut dirty = false;
    let mut last_draw = Instant::now()
        .checked_sub(Duration::from_millis(50))
        .unwrap_or_else(Instant::now);
    let total_tasks = tasks.len();
    let is_tty = std::io::stdout().is_terminal();

    run_concurrent_download_workers(
        total_tasks,
        MAX_CONCURRENT_DOWNLOADS,
        worker_fn,
        |maybe_ev| match maybe_ev {
            Some(DownloadEvent::Started { task_idx }) => {
                active_slots.push(ActiveDownloadSlot::new(
                    task_idx,
                    format_tree_branch_suffix(&tasks[task_idx], is_upgrade, true),
                ));
                dirty = true;
            }
            Some(DownloadEvent::Progress {
                task_idx,
                downloaded_bytes,
                total_bytes,
            }) => {
                if let Some(slot) = active_slots.iter_mut().find(|s| s.task_idx == task_idx) {
                    slot.record_progress(downloaded_bytes, total_bytes, Instant::now());
                    dirty = true;
                }
            }
            Some(DownloadEvent::FinishedCached {
                task_idx,
                dest,
                hash,
            }) => {
                active_slots.retain(|s| s.task_idx != task_idx);
                display.clear_active_region();
                completed_count += 1;
                let branch = if completed_count == total_tasks {
                    "└─"
                } else {
                    "├─"
                };
                transcript.println(format_tree_branch_header(
                    branch,
                    &tasks[task_idx],
                    is_upgrade,
                    true,
                ));
                if verbose {
                    transcript.println(format!(
                        "{}📦 Using cached payload: {}",
                        TREE_TRUNK_INDENT,
                        dest.display()
                    ));
                    transcript.println(format!(
                        "{}🔒 SHA-256 Verified: \x1b[32m{}\x1b[0m",
                        TREE_TRUNK_INDENT, hash
                    ));
                } else {
                    transcript.println(format!("{}📦 Using cached payload", TREE_TRUNK_INDENT));
                }
                results[task_idx] = Some(Ok((dest, hash)));
                let has_more_queued = completed_count + active_slots.len() < total_tasks;
                display.redraw_active_slots(&mut active_slots, has_more_queued);
                last_draw = Instant::now();
                dirty = false;
            }
            Some(DownloadEvent::FinishedDownload {
                task_idx,
                dest,
                hash,
                downloaded_bytes,
                total_bytes,
                elapsed,
            }) => {
                active_slots.retain(|s| s.task_idx != task_idx);
                display.clear_active_region();
                completed_count += 1;
                let task = &tasks[task_idx];
                let branch = if completed_count == total_tasks {
                    "└─"
                } else {
                    "├─"
                };
                transcript.println(format_tree_branch_header(branch, task, is_upgrade, true));
                if clean {
                    if verbose {
                        transcript.println(format!(
                            "{}🧹 Clean install requested: removed cached payload(s) for {}",
                            TREE_TRUNK_INDENT, task.name
                        ));
                    } else {
                        transcript.println(format!(
                            "{}🧹 Clean install: purging cached payload",
                            TREE_TRUNK_INDENT
                        ));
                    }
                }
                if verbose {
                    transcript.println(format!(
                        "{}📥 Fetching payload from {}",
                        TREE_TRUNK_INDENT, task.download_url
                    ));
                    transcript.println(format!(
                        "{}📂 Staging path: {}",
                        TREE_TRUNK_INDENT,
                        dest.display()
                    ));
                    if let Some(ref exp) = task.expected_sha256 {
                        transcript.println(format!(
                            "{}🔒 Expected SHA-256: \x1b[90m{}\x1b[0m",
                            TREE_TRUNK_INDENT, exp
                        ));
                    }
                }

                if is_tty {
                    let term_width = progress::get_terminal_width();
                    let speed = if elapsed.as_secs_f64() > 0.0 {
                        downloaded_bytes as f64 / elapsed.as_secs_f64()
                    } else {
                        0.0
                    };
                    let mut marquee = 0;
                    let bar_line = progress::render_colored_progress_line(
                        downloaded_bytes,
                        total_bytes,
                        speed,
                        elapsed,
                        true,
                        &mut marquee,
                        term_width,
                        progress::ORANGE,
                        TREE_TRUNK_INDENT,
                    );
                    let rendered_width = progress::visible_width(&bar_line);
                    println!("{}", bar_line);
                    let _ = std::io::stdout().flush();
                    transcript.push_completed_bar(
                        downloaded_bytes,
                        total_bytes,
                        elapsed,
                        progress::ORANGE,
                        TREE_TRUNK_INDENT,
                        rendered_width,
                        term_width,
                    );
                } else {
                    let elapsed_secs = elapsed.as_secs_f64().max(0.001);
                    let mb = downloaded_bytes as f64 / 1_048_576.0;
                    transcript.println(format!(
                        "{}✓ Downloaded {:.1} MB in {:.1}s",
                        TREE_TRUNK_INDENT, mb, elapsed_secs
                    ));
                }

                if verbose {
                    transcript.println(format!(
                        "{}🔒 Calculated SHA-256: \x1b[32m{}\x1b[0m",
                        TREE_TRUNK_INDENT, hash
                    ));
                }
                results[task_idx] = Some(Ok((dest, hash)));
                let has_more_queued = completed_count + active_slots.len() < total_tasks;
                display.redraw_active_slots(&mut active_slots, has_more_queued);
                last_draw = Instant::now();
                dirty = false;
            }
            Some(DownloadEvent::Failed { task_idx, error }) => {
                active_slots.retain(|s| s.task_idx != task_idx);
                display.clear_active_region();
                completed_count += 1;
                let branch = if completed_count == total_tasks {
                    "└─"
                } else {
                    "├─"
                };
                transcript.println(format_tree_branch_header(
                    branch,
                    &tasks[task_idx],
                    is_upgrade,
                    true,
                ));
                transcript.println(format!(
                    "{}\x1b[31m✗\x1b[0m {}: {}",
                    TREE_TRUNK_INDENT, tasks[task_idx].name, error
                ));
                results[task_idx] = Some(Err(format!("{}: {}", tasks[task_idx].name, error)));
                let has_more_queued = completed_count + active_slots.len() < total_tasks;
                display.redraw_active_slots(&mut active_slots, has_more_queued);
                last_draw = Instant::now();
                dirty = false;
            }
            None => {
                let has_indeterminate = active_slots.iter().any(|s| s.total_bytes.is_none());
                if !active_slots.is_empty()
                    && (dirty || has_indeterminate)
                    && last_draw.elapsed() >= Duration::from_millis(50)
                {
                    let has_more_queued = completed_count + active_slots.len() < total_tasks;
                    display.redraw_active_slots(&mut active_slots, has_more_queued);
                    last_draw = Instant::now();
                    dirty = false;
                }
            }
        },
    );

    display.clear_active_region();

    let mut downloaded_items: Vec<(&'a BatchInstallTask, PathBuf, String)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for (task_idx, outcome_opt) in results.into_iter().enumerate() {
        match outcome_opt {
            Some(Ok((dest, hash))) => downloaded_items.push((&tasks[task_idx], dest, hash)),
            Some(Err(err)) => errors.push(err),
            None => errors.push(format!(
                "{}: download worker exited without result",
                tasks[task_idx].name
            )),
        }
    }
    (downloaded_items, errors)
}

#[allow(clippy::too_many_arguments)]
fn download_for_app_in_tree(
    name: &str,
    version: &str,
    download_url: &str,
    expected_sha256: Option<&str>,
    verbose: bool,
    clean: bool,
    bar_indent: &'static str,
    transcript: &mut TreeTranscript,
) -> Result<(PathBuf, String), String> {
    ensure_staging()?;
    let dest = staging_dest_for_task(name, version, download_url);

    if clean {
        purge_cached_payloads_for_app(name, &dest);
        if verbose {
            transcript.println(format!(
                "{}🧹 Clean install requested: removed cached payload(s) for {}",
                bar_indent, name
            ));
        } else {
            transcript.println(format!(
                "{}🧹 Clean install: purging cached payload",
                bar_indent
            ));
        }
    } else if let Some(hash) = try_reuse_cached_payload(&dest, expected_sha256) {
        if verbose {
            transcript.println(format!(
                "{}📦 Using cached payload: {}",
                bar_indent,
                dest.display()
            ));
            transcript.println(format!(
                "{}🔒 SHA-256 Verified: \x1b[32m{}\x1b[0m",
                bar_indent, hash
            ));
        } else {
            transcript.println(format!("{}📦 Using cached payload", bar_indent));
        }
        return Ok((dest, hash));
    }

    if verbose {
        transcript.println(format!("{}📥 Fetching payload from {}", bar_indent, download_url));
        transcript.println(format!("{}📂 Staging path: {}", bar_indent, dest.display()));
        if let Some(exp) = expected_sha256 {
            transcript.println(format!(
                "{}🔒 Expected SHA-256: \x1b[90m{}\x1b[0m",
                bar_indent, exp
            ));
        }
    }
    let (hash, _summary) = network::download_file_with_hash_in_tree(
        download_url,
        &dest,
        expected_sha256,
        bar_indent,
        Some(transcript),
    )?;
    if verbose {
        transcript.println(format!(
            "{}🔒 Calculated SHA-256: \x1b[32m{}\x1b[0m",
            bar_indent, hash
        ));
    }
    Ok((dest, hash))
}

/// Computes total byte size of regular files inside `dir` without following symlinks
/// (avoiding double-counting macOS `.framework/Versions/Current` symlinks).
pub fn compute_dir_size(dir: &Path) -> u64 {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }

    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return 0,
    };

    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(m) = fs::symlink_metadata(&p) {
            if m.file_type().is_symlink() {
                continue;
            }
            if m.is_file() {
                total = total.saturating_add(m.len());
            } else if m.is_dir() {
                total = total.saturating_add(compute_dir_size(&p));
            }
        }
    }
    total
}

/// Parses the uncompressed byte total from `unzip -Zt` output:
/// e.g. `1432 files, 245891234 bytes uncompressed, 98123456 bytes compressed:  60.1%`
pub fn parse_unzip_zt_total(output: &str) -> Option<u64> {
    for line in output.lines() {
        if let Some(idx) = line.find("bytes uncompressed") {
            let before = line[..idx].trim_end();
            let token = before.split_whitespace().next_back()?;
            let cleaned: String = token.chars().filter(|c| c.is_ascii_digit()).collect();
            if let Ok(val) = cleaned.parse::<u64>() {
                if val > 0 {
                    return Some(val);
                }
            }
        }
    }
    None
}

/// Estimates uncompressed byte size before archive extraction starts.
/// For `.dmg`, returns `None` initially (until mounted, when exact `.app` size is read in milliseconds).
fn estimate_archive_uncompressed_size(archive: &Path) -> Option<u64> {
    let name_lower = archive
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("")
        .to_lowercase();

    if name_lower.ends_with(".dmg") {
        // DMG mounts first; once mounted we measure the exact .app bundle size
        return None;
    }

    if name_lower.ends_with(".zip") {
        if let Ok(out) = Command::new("unzip")
            .args(["-Zt", archive.to_str().unwrap_or_default()])
            .output()
        {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if let Some(bytes) = parse_unzip_zt_total(&stdout) {
                    return Some(bytes);
                }
            }
        }
    } else if name_lower.ends_with(".tar.xz") {
        if let Ok(out) = Command::new("xz")
            .args(["--robot", "-l", archive.to_str().unwrap_or_default()])
            .output()
        {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                for line in stdout.lines() {
                    if line.starts_with("totals\t") {
                        let cols: Vec<&str> = line.split('\t').collect();
                        if let Some(uncomp) = cols.get(4).and_then(|s| s.parse::<u64>().ok()) {
                            if uncomp > 0 {
                                return Some(uncomp);
                            }
                        }
                    }
                }
            }
        }
    }

    // Fallback heuristic for compressed archives (.zip, .tar.gz, .tgz, .tar.xz): ~2.5x archive size
    fs::metadata(archive)
        .ok()
        .map(|m| m.len().saturating_mul(25) / 10)
        .filter(|&b| b > 0)
}

/// Polls a running child extraction process every 40ms, updating `progress` with the size of `watched_dir`
/// scaled up to 95% of the bar (leaving 95%–100% for validation, quarantine strip, and atomic install).
fn wait_child_with_dir_progress(
    mut child: std::process::Child,
    watched_dir: &Path,
    progress: &mut InstallProgress,
    err_context: &str,
) -> Result<(), String> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                } else {
                    return Err(format!("{} failed (exit {})", err_context, status));
                }
            }
            Ok(None) => {
                let current_bytes = compute_dir_size(watched_dir);
                let scaled = (current_bytes.saturating_mul(95)) / 100;
                progress.set_installed_bytes(scaled);
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => return Err(format!("{}: {}", err_context, e)),
        }
    }
}

/// Collects target `.app` bundle names (deduplicated case-insensitively) when not installing a suite.
fn collect_bundle_names(bundle_name: &str, extra_bundles: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    let mut push_unique = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let clean = ensure_app_suffix(trimmed);
        if !names
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(&clean))
        {
            names.push(clean);
        }
    };
    push_unique(bundle_name);
    for extra in extra_bundles {
        push_unique(extra);
    }
    names
}

/// Locates staged suite or `.app` targets inside an extracted archive root.
fn locate_extracted_targets(
    root: &Path,
    bundle_name: &str,
    suite_dir: Option<&str>,
    extra_bundles: &[String],
) -> Result<(Vec<(String, PathBuf)>, u64), String> {
    if let Some(suite) = suite_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let staged = find_suite_dir(root, suite)?;
        let bytes = compute_dir_size(&staged);
        return Ok((vec![(suite.to_string(), staged)], bytes));
    }

    let names = collect_bundle_names(bundle_name, extra_bundles);
    if names.is_empty() {
        return Err("No target bundle or suite_dir specified in recipe".to_string());
    }

    let mut items = Vec::with_capacity(names.len());
    let mut total_bytes = 0u64;
    for target_name in names {
        let staged = find_app_bundle(root, &target_name)?;
        total_bytes = total_bytes.saturating_add(compute_dir_size(&staged));
        items.push((target_name, staged));
    }
    Ok((items, total_bytes))
}

/// Extracts `.dmg`, `.zip`, `.tar.gz`, or `.tar.xz` into staging and returns
/// `([(target_name, staged_path), ...], total_bytes)`.
#[allow(clippy::too_many_arguments)]
fn extract_app_targets(
    archive: &Path,
    sanitized_key: &str,
    bundle_name: &str,
    suite_dir: Option<&str>,
    extra_bundles: &[String],
    verbose: bool,
    bar_indent: &'static str,
    progress: &mut InstallProgress,
) -> Result<(Vec<(String, PathBuf)>, u64), String> {
    let name_lower = archive
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("")
        .to_lowercase();

    if name_lower.ends_with(".dmg") {
        extract_dmg_targets(
            archive,
            sanitized_key,
            bundle_name,
            suite_dir,
            extra_bundles,
            verbose,
            bar_indent,
            progress,
        )
    } else if name_lower.ends_with(".zip") {
        extract_zip_targets(
            archive,
            sanitized_key,
            bundle_name,
            suite_dir,
            extra_bundles,
            verbose,
            bar_indent,
            progress,
        )
    } else if name_lower.ends_with(".tar.gz") || name_lower.ends_with(".tgz") {
        extract_tar_targets(
            archive,
            "-xzf",
            "TAR.GZ",
            sanitized_key,
            bundle_name,
            suite_dir,
            extra_bundles,
            verbose,
            bar_indent,
            progress,
        )
    } else if name_lower.ends_with(".tar.xz") {
        extract_tar_targets(
            archive,
            "-xJf",
            "TAR.XZ",
            sanitized_key,
            bundle_name,
            suite_dir,
            extra_bundles,
            verbose,
            bar_indent,
            progress,
        )
    } else {
        Err(format!(
            "Unsupported archive type in '{}'. Expected .dmg, .zip, .tar.gz, or .tar.xz",
            name_lower
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_dmg_targets(
    dmg: &Path,
    sanitized_key: &str,
    bundle_name: &str,
    suite_dir: Option<&str>,
    extra_bundles: &[String],
    verbose: bool,
    bar_indent: &'static str,
    progress: &mut InstallProgress,
) -> Result<(Vec<(String, PathBuf)>, u64), String> {
    let mount = staging_path().join(format!("mnt-{}", sanitized_key));
    let _ = fs::remove_dir_all(&mount);
    fs::create_dir_all(&mount).map_err(|e| format!("Failed to create mount point: {}", e))?;

    if verbose {
        progress.println(&format!(
            "{}💿 Mounting DMG (unattended): {} → {}...",
            bar_indent,
            dmg.display(),
            mount.display()
        ));
    }
    let mut child = Command::new("hdiutil")
        .args([
            "attach",
            "-nobrowse",
            "-readonly",
            "-noverify",
            "-noautoopen",
            "-mountpoint",
            mount.to_str().unwrap_or_default(),
            dmg.to_str().unwrap_or_default(),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to run hdiutil attach: {}", e))?;

    // Auto-accept any license prompt by streaming 'Y\n'
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"Y\n");
    }

    // Tick the progress bar while hdiutil attaches the DMG
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                progress.tick();
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => {
                let _ = fs::remove_dir_all(&mount);
                return Err(format!("hdiutil attach failed: {}", e));
            }
        }
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("hdiutil attach failed: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = fs::remove_dir_all(&mount);
        return Err(format!("hdiutil attach failed: {}", stderr.trim()));
    }

    let result = (|| {
        let sources: Vec<(String, PathBuf)> =
            if let Some(suite) = suite_dir.map(str::trim).filter(|s| !s.is_empty()) {
                let src = find_suite_dir(&mount, suite)?;
                vec![(suite.to_string(), src)]
            } else {
                let names = collect_bundle_names(bundle_name, extra_bundles);
                if names.is_empty() {
                    return Err("No target bundle or suite_dir specified in recipe".to_string());
                }
                let mut list = Vec::with_capacity(names.len());
                for target_name in names {
                    let src = find_app_bundle(&mount, &target_name)?;
                    list.push((target_name, src));
                }
                list
            };

        let total_src_bytes: u64 = sources
            .iter()
            .map(|(_, p)| compute_dir_size(p))
            .fold(0u64, u64::saturating_add);
        if total_src_bytes > 0 {
            progress.set_total(total_src_bytes);
        }

        let extract_root = staging_path().join(format!("extract-{}", sanitized_key));
        let _ = fs::remove_dir_all(&extract_root);
        fs::create_dir_all(&extract_root)
            .map_err(|e| format!("Failed to create extract dir: {}", e))?;

        let mut staged_items = Vec::with_capacity(sources.len());
        let mut staged_bytes = 0u64;
        for (target_name, src) in sources {
            let staged = extract_root.join(&target_name);
            if verbose {
                progress.println(&format!(
                    "{}📂 Staging {} → {}...",
                    bar_indent,
                    target_name,
                    staged.display()
                ));
            }
            ditto_copy_with_progress(&src, &staged, progress)?;
            staged_bytes = staged_bytes.saturating_add(compute_dir_size(&staged));
            staged_items.push((target_name, staged));
        }

        let final_bytes = if total_src_bytes > 0 {
            total_src_bytes
        } else {
            staged_bytes
        };
        Ok((staged_items, final_bytes))
    })();

    // Always detach cleanly
    let _ = Command::new("hdiutil")
        .args(["detach", mount.to_str().unwrap_or_default(), "-quiet"])
        .status();
    let _ = fs::remove_dir_all(&mount);

    result
}

#[allow(clippy::too_many_arguments)]
fn extract_zip_targets(
    zip: &Path,
    sanitized_key: &str,
    bundle_name: &str,
    suite_dir: Option<&str>,
    extra_bundles: &[String],
    verbose: bool,
    bar_indent: &'static str,
    progress: &mut InstallProgress,
) -> Result<(Vec<(String, PathBuf)>, u64), String> {
    let extract_root = staging_path().join(format!("extract-{}", sanitized_key));
    let _ = fs::remove_dir_all(&extract_root);
    fs::create_dir_all(&extract_root)
        .map_err(|e| format!("Failed to create extract dir: {}", e))?;

    if verbose {
        progress.println(&format!(
            "{}📦 Extracting ZIP archive: {} → {}...",
            bar_indent,
            zip.display(),
            extract_root.display()
        ));
    }
    let child = Command::new("ditto")
        .args([
            "-x",
            "-k",
            zip.to_str().unwrap_or_default(),
            extract_root.to_str().unwrap_or_default(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to run ditto for zip: {}", e))?;

    wait_child_with_dir_progress(child, &extract_root, progress, "ditto failed to extract zip")?;

    locate_extracted_targets(&extract_root, bundle_name, suite_dir, extra_bundles)
}

#[allow(clippy::too_many_arguments)]
fn extract_tar_targets(
    tar: &Path,
    tar_flag: &str,
    label: &str,
    sanitized_key: &str,
    bundle_name: &str,
    suite_dir: Option<&str>,
    extra_bundles: &[String],
    verbose: bool,
    bar_indent: &'static str,
    progress: &mut InstallProgress,
) -> Result<(Vec<(String, PathBuf)>, u64), String> {
    let extract_root = staging_path().join(format!("extract-{}", sanitized_key));
    let _ = fs::remove_dir_all(&extract_root);
    fs::create_dir_all(&extract_root)
        .map_err(|e| format!("Failed to create extract dir: {}", e))?;

    if verbose {
        progress.println(&format!(
            "{}📦 Extracting {} archive: {} → {}...",
            bar_indent,
            label,
            tar.display(),
            extract_root.display()
        ));
    }
    let child = Command::new("tar")
        .args([
            tar_flag,
            tar.to_str().unwrap_or_default(),
            "-C",
            extract_root.to_str().unwrap_or_default(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to run tar for {}: {}", label, e))?;

    wait_child_with_dir_progress(
        child,
        &extract_root,
        progress,
        &format!("tar failed to extract {}", label),
    )?;

    locate_extracted_targets(&extract_root, bundle_name, suite_dir, extra_bundles)
}

/// Finds a non-symlink suite directory (e.g. `KiCad`) under `root`, skipping `.app` bundles.
fn find_suite_dir(root: &Path, suite_name: &str) -> Result<PathBuf, String> {
    let clean = suite_name.trim().trim_matches('/');
    let preferred = root.join(clean);
    if fs::symlink_metadata(&preferred)
        .map(|m| !m.file_type().is_symlink() && m.is_dir())
        .unwrap_or(false)
    {
        return Ok(preferred);
    }

    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if !meta.file_type().is_symlink() && meta.is_dir() {
                    if let Some(fname) = path.file_name().and_then(|s| s.to_str()) {
                        if !fname.ends_with(".app") && fname.eq_ignore_ascii_case(clean) {
                            return Ok(path);
                        }
                    }
                }
            }
        }
    }

    find_suite_dir_walk(root, clean, 0)?
        .ok_or_else(|| format!("Could not find suite directory '{}' inside archive", clean))
}

fn find_suite_dir_walk(
    dir: &Path,
    suite_name: &str,
    depth: usize,
) -> Result<Option<PathBuf>, String> {
    if depth > 4 {
        return Ok(None);
    }

    let entries =
        fs::read_dir(dir).map_err(|e| format!("Failed to read {}: {}", dir.display(), e))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if fname.ends_with(".app") || fname.starts_with('.') {
            continue;
        }
        if fname.eq_ignore_ascii_case(suite_name) {
            return Ok(Some(path));
        }
        if let Some(found) = find_suite_dir_walk(&path, suite_name, depth + 1)? {
            return Ok(Some(found));
        }
    }

    Ok(None)
}

/// Finds the target `.app` bundle under `root`, with shallow recursive search.
fn find_app_bundle(root: &Path, bundle_name: &str) -> Result<PathBuf, String> {
    let clean_name = if bundle_name.ends_with(".app") {
        bundle_name.to_string()
    } else {
        format!("{}.app", bundle_name)
    };

    let preferred = root.join(&clean_name);
    if preferred.is_dir() {
        return Ok(preferred);
    }

    // Top-level case-insensitive match
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("app") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let search_stem = clean_name.strip_suffix(".app").unwrap_or(&clean_name);
                    if stem.eq_ignore_ascii_case(search_stem) {
                        return Ok(path);
                    }
                }
            }
        }
    }

    // Recursive search up to 4 levels deep
    find_app_bundle_walk(root, &clean_name, 0)?
        .ok_or_else(|| format!("Could not find {} inside archive", clean_name))
}

fn find_app_bundle_walk(
    dir: &Path,
    bundle_name: &str,
    depth: usize,
) -> Result<Option<PathBuf>, String> {
    if depth > 4 {
        return Ok(None);
    }

    let entries =
        fs::read_dir(dir).map_err(|e| format!("Failed to read {}: {}", dir.display(), e))?;
    let search_stem = bundle_name.strip_suffix(".app").unwrap_or(bundle_name);

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("app") && path.is_dir() {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if stem.eq_ignore_ascii_case(search_stem) {
                    return Ok(Some(path));
                }
            }
        }
        if path.is_dir() && path.extension().and_then(|e| e.to_str()) != Some("app") {
            if let Some(found) = find_app_bundle_walk(&path, bundle_name, depth + 1)? {
                return Ok(Some(found));
            }
        }
    }

    Ok(None)
}

fn ditto_copy(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create parent: {}", e))?;
    }
    let status = Command::new("ditto")
        .args([
            from.to_str().unwrap_or_default(),
            to.to_str().unwrap_or_default(),
        ])
        .status()
        .map_err(|e| format!("Failed to run ditto: {}", e))?;

    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "ditto failed copying {} → {}",
            from.display(),
            to.display()
        ))
    }
}

fn ditto_copy_with_progress(
    from: &Path,
    to: &Path,
    progress: &mut InstallProgress,
) -> Result<(), String> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create parent: {}", e))?;
    }
    let child = Command::new("ditto")
        .args([
            from.to_str().unwrap_or_default(),
            to.to_str().unwrap_or_default(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to run ditto: {}", e))?;

    wait_child_with_dir_progress(
        child,
        to,
        progress,
        &format!("ditto failed copying {} → {}", from.display(), to.display()),
    )
}

/// Relocates a directory hierarchy via fast filesystem rename (O(1) on same APFS container),
/// falling back to ditto copy + source cleanup if across filesystem boundaries.
fn move_or_copy_bundle(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create parent: {}", e))?;
    }

    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Fallback for cross-device moves
            ditto_copy(from, to)?;
            let _ = fs::remove_dir_all(from);
            Ok(())
        }
    }
}

/// Atomically installs staged `.app` bundles or a suite directory into `applications_dir`,
/// validating all staged items before touching disk and rolling back all backups on any failure.
#[allow(clippy::too_many_arguments)]
fn install_staged_targets_atomic_in_dir(
    applications_dir: &Path,
    staged_items: &[(String, PathBuf)],
    is_suite: bool,
    quarantine_strip: bool,
    verbose: bool,
    bar_indent: &'static str,
    progress: &mut InstallProgress,
    total_bytes: u64,
    register_with_os: bool,
) -> Result<(), String> {
    if staged_items.is_empty() {
        return Err("No staged bundles or suite directory to install".to_string());
    }

    // 1. Pre-flight structure validation across ALL staged items before touching applications_dir
    for (_target_name, staged_path) in staged_items {
        if is_suite {
            local::validate_suite_dir(staged_path)?;
        } else {
            local::validate_app_bundle(staged_path)?;
        }
    }

    // 2. Process active check (for /Applications installs)
    if register_with_os {
        let mut running_apps: Vec<String> = Vec::new();
        for (target_name, _) in staged_items {
            let target = applications_dir.join(target_name);
            if is_suite {
                for app in local::is_suite_running(&target) {
                    if !running_apps.iter().any(|r| r.eq_ignore_ascii_case(&app)) {
                        running_apps.push(app);
                    }
                }
            } else if local::is_app_running(target_name)
                && !running_apps
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(target_name))
            {
                running_apps.push(target_name.clone());
            }
        }
        if !running_apps.is_empty() {
            for app in &running_apps {
                progress.println(&format!(
                    "{}⚠️  Notice: {} is currently running.",
                    bar_indent, app
                ));
                progress.println(&format!(
                    "{}   Attempting graceful quit before upgrade...",
                    bar_indent
                ));
                let _ = local::request_quit(app);
            }
            std::thread::sleep(Duration::from_millis(800));
            for app in &running_apps {
                if local::is_app_running(app) {
                    progress.println(&format!(
                        "{}   {} still active in memory. Utilizing atomic swap to prevent corruption.",
                        bar_indent, app
                    ));
                }
            }
        }
    }

    // 3. Strip quarantine on all staged items before moving into place
    if quarantine_strip {
        if verbose {
            progress.println(&format!(
                "{}🛡️  Stripping Apple Gatekeeper quarantine attribute...",
                bar_indent
            ));
        }
        for (_name, staged_path) in staged_items {
            let _ = local::remove_quarantine(staged_path);
        }
    }

    if total_bytes > 0 {
        progress.set_installed_bytes((total_bytes * 97) / 100);
    }

    // 4. Atomic rename backup of all existing target paths
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut backups: Vec<(PathBuf, Option<PathBuf>)> = Vec::with_capacity(staged_items.len());
    for (target_name, _) in staged_items {
        let target = applications_dir.join(target_name);
        if verbose {
            progress.println(&format!("{}🛠  Installing to {}...", bar_indent, target.display()));
        }
        if target.exists() {
            let backup = applications_dir.join(format!("{}.rpm-backup-{}", target_name, ts));
            if verbose {
                progress.println(&format!(
                    "{}🔄 Backing up current install → {}",
                    bar_indent,
                    backup.display()
                ));
            }
            if let Err(e) = fs::rename(&target, &backup) {
                for (prev_target, prev_backup_opt) in &backups {
                    if let Some(prev_backup) = prev_backup_opt {
                        let _ = fs::rename(prev_backup, prev_target);
                    }
                }
                return Err(format!("Failed to rename old installation: {}", e));
            }
            backups.push((target, Some(backup)));
        } else {
            backups.push((target, None));
        }
    }

    // Helper to roll back any newly installed targets and restore all backups
    let rollback_all = |placed_count: usize, backups: &[(PathBuf, Option<PathBuf>)]| {
        for (target, _) in backups.iter().take(placed_count) {
            let _ = fs::remove_dir_all(target);
        }
        for (target, backup_opt) in backups {
            if let Some(backup) = backup_opt {
                let _ = fs::rename(backup, target);
            }
        }
    };

    // 5. Move staged targets into place and validate each placed target
    for (idx, ((_target_name, staged_path), (target, _))) in
        staged_items.iter().zip(backups.iter()).enumerate()
    {
        if let Err(err) = move_or_copy_bundle(staged_path, target) {
            progress.println(&format!(
                "{}❌ Installation failed. Rolling back to previous install...",
                bar_indent
            ));
            rollback_all(idx + 1, &backups);
            return Err(format!("Installation failed: {}", err));
        }

        let validate_res = if is_suite {
            local::validate_suite_dir(target)
        } else {
            local::validate_app_bundle(target)
        };
        if let Err(e) = validate_res {
            rollback_all(idx + 1, &backups);
            return Err(format!("Installed bundle validation failed: {}", e));
        }
    }

    if total_bytes > 0 {
        progress.set_installed_bytes((total_bytes * 98) / 100);
    }

    // 6. Ensure quarantine is stripped on final targets
    if quarantine_strip {
        if verbose {
            progress.println(&format!(
                "{}🛡️  Stripping Apple Gatekeeper quarantine attribute on target...",
                bar_indent
            ));
        }
        for (target, _) in &backups {
            let _ = local::remove_quarantine(target);
        }
    }

    if total_bytes > 0 {
        progress.set_installed_bytes((total_bytes * 99) / 100);
    }

    // 7. Register with Launch Services & Spotlight
    if register_with_os {
        if verbose {
            progress.println(&format!(
                "{}🔍 Registering application with Launch Services & Spotlight...",
                bar_indent
            ));
        }
        for (target, _) in &backups {
            let reg_res = if is_suite {
                local::register_suite_with_system(target)
            } else {
                local::register_app_with_system(target)
            };
            if let Err(e) = reg_res {
                if verbose {
                    progress.println(&format!(
                        "{}⚠️  Launch Services registration notice: {}",
                        bar_indent, e
                    ));
                }
            }
        }
    }

    // 8. Clean up backups
    for (_target, backup_opt) in backups {
        if let Some(backup) = backup_opt {
            let _ = fs::remove_dir_all(backup);
        }
    }

    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct CliBinarySyncOutcome {
    pub installed_files: Vec<String>,
    pub linked: Vec<String>,
    pub warnings: Vec<String>,
}

fn is_safe_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') {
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

fn is_single_normal_component(name: &str) -> bool {
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// Synchronizes CLI binary symlinks in `<rpm_prefix>/bin/` for an installed/upgraded GUI app
/// and reconciles previously tracked `installed_files`.
pub fn sync_app_cli_binaries_in_dirs(
    app_name: &str,
    cli_binaries: &[CaskBinary],
    prev_installed_files: &[String],
    apps_dir: &Path,
    rpm_prefix: &Path,
    cache: &UpdateCache,
) -> CliBinarySyncOutcome {
    let mut outcome = CliBinarySyncOutcome::default();

    // Phase A: Link declared `cli_binaries`
    for bin in cli_binaries {
        if !is_safe_rel_path(&bin.source) || !is_single_normal_component(&bin.target) {
            outcome.warnings.push(format!(
                "Skipping unsafe CLI binary mapping '{}' -> '{}'",
                bin.source, bin.target
            ));
            continue;
        }

        let src = apps_dir.join(&bin.source);
        if !src.exists() {
            outcome.warnings.push(format!(
                "CLI binary source '{}' not found; skipping link '{}'",
                src.display(),
                bin.target
            ));
            continue;
        }

        let rel = format!("bin/{}", bin.target);
        let dest = rpm_prefix.join(&rel);

        if let Some(owner) = cache.file_owner(&rel) {
            if !owner.name.eq_ignore_ascii_case(app_name) {
                outcome.warnings.push(format!(
                    "CLI link '{}' is already owned by rpm-managed package '{}'; skipping",
                    dest.display(),
                    owner.name
                ));
                continue;
            }
        } else if fs::symlink_metadata(&dest).is_ok()
            && !prev_installed_files.iter().any(|p| p == &rel)
        {
            outcome.warnings.push(format!(
                "Refusing to overwrite unmanaged file '{}'; skipping CLI link for '{}'",
                dest.display(),
                app_name
            ));
            continue;
        }

        let bin_dir = rpm_prefix.join("bin");
        if let Err(e) = fs::create_dir_all(&bin_dir) {
            outcome.warnings.push(format!(
                "Failed to create {}: {}",
                bin_dir.display(),
                e
            ));
            continue;
        }

        if fs::symlink_metadata(&dest).is_ok() {
            if let Err(e) = fs::remove_file(&dest) {
                outcome.warnings.push(format!(
                    "Failed to replace existing CLI link {}: {}",
                    dest.display(),
                    e
                ));
                continue;
            }
        }

        if let Err(e) = std::os::unix::fs::symlink(&src, &dest) {
            outcome.warnings.push(format!(
                "Failed to link {} -> {}: {}",
                dest.display(),
                src.display(),
                e
            ));
            continue;
        }

        if !outcome.installed_files.iter().any(|f| f == &rel) {
            outcome.installed_files.push(rel);
        }
        outcome.linked.push(bin.target.clone());
    }

    // Phase B: Reconcile previously tracked files not re-linked above
    for old_rel in prev_installed_files {
        if outcome.installed_files.iter().any(|f| f == old_rel) || !is_safe_rel_path(old_rel) {
            continue;
        }

        let dest = rpm_prefix.join(old_rel);
        match fs::symlink_metadata(&dest) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                // Preserve migrated Caskroom wrapper scripts / standalone binaries
                outcome.installed_files.push(old_rel.clone());
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                if dest.exists() && cli_binaries.is_empty() {
                    // Preserve alive symlink for migrated app whose recipe lacks explicit `cli_binaries`
                    outcome.installed_files.push(old_rel.clone());
                } else {
                    let _ = fs::remove_file(&dest);
                }
            }
            _ => {}
        }
    }

    outcome
}

/// Safely removes tracked `installed_files` (regular files or symlinks, including dangling symlinks)
/// under `rpm_prefix`, returning the relative paths that were removed.
pub fn remove_app_installed_files_in_prefix(
    installed_files: &[String],
    rpm_prefix: &Path,
) -> Vec<String> {
    let mut removed = Vec::new();
    for rel in installed_files {
        if !is_safe_rel_path(rel) {
            continue;
        }
        let full = rpm_prefix.join(rel);
        if let Ok(meta) = fs::symlink_metadata(&full) {
            if (meta.file_type().is_symlink() || meta.is_file()) && fs::remove_file(&full).is_ok() {
                removed.push(rel.clone());
            }
        }
    }
    removed
}

/// Record that rpm owns this app install in `local/cache.toml`.
fn mark_managed(
    name: &str,
    local_version: &str,
    remote_version: &str,
    download_url: &str,
    sha256: Option<String>,
    installed_files: Option<Vec<String>>,
) -> Result<(), String> {
    let mut cache = cache::load_cache_or_empty()?;
    let previous = cache.find_by_type(name, PackageType::App).cloned();
    let final_installed_files = installed_files.unwrap_or_else(|| {
        previous
            .as_ref()
            .map(|a| a.installed_files.clone())
            .unwrap_or_default()
    });

    cache.upsert_by_type(CachedApp {
        name: previous
            .as_ref()
            .map(|a| a.name.clone())
            .unwrap_or_else(|| name.to_string()),
        package_type: PackageType::App,
        local_version: local_version.to_string(),
        remote_version: remote_version.to_string(),
        download_url: download_url.to_string(),
        update_available: false,
        managed: true,
        sha256,
        installed_files: final_installed_files,
        ..Default::default()
    });
    cache::save_cache(&cache)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::{LivecheckConfig, SourceConfig};

    fn make_test_recipe(name: &str, bundle: &str, conflicts: Vec<&str>) -> Recipe {
        Recipe {
            name: name.to_string(),
            package_type: PackageType::App,
            aliases: vec![name.to_lowercase()],
            bundle_name: bundle.to_string(),
            suite_dir: None,
            extra_bundles: Vec::new(),
            cli_binaries: Vec::new(),
            font_files: Vec::new(),
            homepage: None,
            description: None,
            license: None,
            quarantine_strip: true,
            sha256: None,
            conflicting_applications: conflicts.into_iter().map(String::from).collect(),
            origin: None,
            track: None,
            source: SourceConfig::ChromiumSnapshot {
                channel: "Mac_Arm".to_string(),
            },
            livecheck: LivecheckConfig::GithubLatestRelease,
            homebrew_formula: None,
            recipe_path: None,
        }
    }

    #[test]
    fn test_check_conflicts_no_conflicts() {
        let r1 = make_test_recipe("AppA", "AppA_NonExistent_12345.app", vec![]);
        let r2 = make_test_recipe("AppB", "AppB_NonExistent_12345.app", vec![]);
        let recipes = vec![r1.clone(), r2];

        assert!(check_conflicting_apps(&r1, &recipes).is_ok());
    }

    #[test]
    fn test_check_conflicts_uninstalled_target() {
        let r1 = make_test_recipe("AppA", "AppA_NonExistent_12345.app", vec!["AppB"]);
        let r2 = make_test_recipe("AppB", "AppB_NonExistent_12345.app", vec!["AppA"]);
        let recipes = vec![r1.clone(), r2];

        // Neither is installed in /Applications, so no conflict error
        assert!(check_conflicting_apps(&r1, &recipes).is_ok());
    }

    #[test]
    fn test_calculate_file_sha256() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("rpm_test_sha256_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let file_path = dir.join("test.txt");
        let mut f = fs::File::create(&file_path).unwrap();
        f.write_all(b"hello world\n").unwrap();
        drop(f);

        let hash = calculate_file_sha256(&file_path).unwrap();
        assert_eq!(
            hash,
            "a948904f2f0f479b8f8197694b30184b0d2ed1c1cd2a1ec0fb85d299a192a447"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(500), "500 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(format_bytes(1024 * 1024 * 5), "5.0 MB");
        assert_eq!(format_bytes(1024 * 1024 * 1024 * 2), "2.00 GB");
    }

    #[test]
    fn test_cleanup_dir_all_and_filtered() {
        use std::io::Write;
        let test_dir =
            std::env::temp_dir().join(format!("rpm_test_cleanup_{}", std::process::id()));
        let _ = fs::remove_dir_all(&test_dir);
        fs::create_dir_all(&test_dir).unwrap();

        let file_a = test_dir.join("Chromium-1.0-app.dmg");
        let file_b = test_dir.join("LibreWolf-2.0-app.dmg");
        let file_hidden = test_dir.join(".DS_Store");

        fs::File::create(&file_a)
            .unwrap()
            .write_all(b"12345")
            .unwrap();
        fs::File::create(&file_b)
            .unwrap()
            .write_all(b"1234567890")
            .unwrap();
        fs::File::create(&file_hidden)
            .unwrap()
            .write_all(b"meta")
            .unwrap();

        // 1. Filtered cleanup: only clean "chromium"
        let (count, bytes) = cleanup_dir(&test_dir, Some("chromium"), false).unwrap();
        assert_eq!(count, 1);
        assert_eq!(bytes, 5);
        assert!(!file_a.exists());
        assert!(file_b.exists());
        assert!(file_hidden.exists());

        // 2. Full cleanup: cleans remaining payload files, ignores hidden .DS_Store
        let (count, bytes) = cleanup_dir(&test_dir, None, false).unwrap();
        assert_eq!(count, 1);
        assert_eq!(bytes, 10);
        assert!(!file_b.exists());
        assert!(file_hidden.exists());

        let _ = fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn test_auto_cleanup_dir_states() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does_not_exist");
        assert_eq!(auto_cleanup_dir(&missing, false).unwrap(), (0, 0));

        let empty = tmp.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(auto_cleanup_dir(&empty, false).unwrap(), (0, 0));

        let populated = tmp.path().join("populated");
        fs::create_dir_all(populated.join("extract_tmp")).unwrap();
        fs::File::create(populated.join("extract_tmp/inner.txt"))
            .unwrap()
            .write_all(b"temp")
            .unwrap();
        fs::File::create(populated.join("App-1.0.dmg"))
            .unwrap()
            .write_all(b"1234567")
            .unwrap();
        fs::File::create(populated.join(".keep"))
            .unwrap()
            .write_all(b"keep")
            .unwrap();

        let (count, bytes) = auto_cleanup_dir(&populated, false).unwrap();
        assert_eq!(count, 1);
        assert_eq!(bytes, 7);
        assert!(!populated.join("App-1.0.dmg").exists());
        assert!(!populated.join("extract_tmp").exists());
        assert!(populated.join(".keep").exists());
    }

    #[test]
    fn test_move_or_copy_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("Source.app");
        let dst = tmp.path().join("Destination.app");

        fs::create_dir_all(src.join("Contents")).unwrap();
        fs::write(src.join("Contents/test.txt"), "hello").unwrap();

        assert!(src.exists());
        assert!(!dst.exists());

        move_or_copy_bundle(&src, &dst).unwrap();

        assert!(!src.exists());
        assert!(dst.exists());
        assert!(dst.join("Contents/test.txt").exists());
        assert_eq!(
            fs::read_to_string(dst.join("Contents/test.txt")).unwrap(),
            "hello"
        );
    }

    #[test]
    fn test_format_tree_branch_headers() {
        let mut r_rpm = make_test_recipe("LibreWolf", "LibreWolf.app", vec![]);
        r_rpm.origin = Some("rpm".to_string());
        let task_rpm = BatchInstallTask {
            name: r_rpm.name.clone(),
            bundle_name: r_rpm.bundle_name.clone(),
            remote_version: "135.0-1".to_string(),
            download_url: "https://example.com/lw.dmg".to_string(),
            quarantine_strip: true,
            origin_badge: format!(" {}", r_rpm.origin().colored_badge()),
            ..Default::default()
        };
        let header_rpm = format_tree_branch_header("├─", &task_rpm, false, true);
        assert!(header_rpm.contains("├─"));
        assert!(header_rpm.contains("LibreWolf"));
        assert!(header_rpm.contains("[135.0-1]"));
        assert!(header_rpm.contains("[recipe: \x1b[34mrpm\x1b[0m]"));

        let mut r_hb_up = make_test_recipe("HandBrake", "HandBrake.app", vec![]);
        r_hb_up.origin = Some("homebrew".to_string());
        r_hb_up.track = Some("upstream".to_string());
        let task_upg = BatchInstallTask {
            name: r_hb_up.name.clone(),
            bundle_name: r_hb_up.bundle_name.clone(),
            local_version: Some("1.8.0".to_string()),
            remote_version: "1.8.2".to_string(),
            download_url: "https://example.com/hb.dmg".to_string(),
            quarantine_strip: true,
            origin_badge: format!(" {}", r_hb_up.origin().colored_badge()),
            ..Default::default()
        };
        let upg_header = format_tree_branch_header("└─", &task_upg, true, true);
        assert!(upg_header.contains("└─"));
        assert!(upg_header.contains("([1.8.0] → [1.8.2])"));
        assert!(upg_header.contains("[recipe: \x1b[35mhomebrew (upstream)\x1b[0m]"));
    }

    #[test]
    fn test_compute_dir_size_skips_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let app_dir = tmp.path().join("Sample.app");
        let framework_a = app_dir.join("Contents/Frameworks/Foo.framework/Versions/A");
        fs::create_dir_all(&framework_a).unwrap();
        fs::write(framework_a.join("binary"), vec![0u8; 4096]).unwrap();

        #[cfg(unix)]
        {
            let current_link = app_dir.join("Contents/Frameworks/Foo.framework/Versions/Current");
            std::os::unix::fs::symlink(&framework_a, &current_link).unwrap();
        }

        // Size must equal only the real 4096-byte file, not double-counted via symlink
        assert_eq!(compute_dir_size(&app_dir), 4096);
    }

    #[test]
    fn test_parse_unzip_zt_total() {
        let sample = "1432 files, 245891234 bytes uncompressed, 98123456 bytes compressed:  60.1%\n";
        assert_eq!(parse_unzip_zt_total(sample), Some(245_891_234));
        assert_eq!(parse_unzip_zt_total("invalid output"), None);
    }

    fn build_valid_mock_app(dir: &Path, bundle_name: &str, marker: &str) -> PathBuf {
        let app = dir.join(bundle_name);
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::write(app.join("Contents/Info.plist"), "<plist/>").unwrap();
        fs::write(app.join("Contents/MacOS/bin"), marker).unwrap();
        app
    }

    #[test]
    fn test_find_suite_dir_skips_app_and_finds_nested() {
        let tmp = tempfile::tempdir().unwrap();
        // Should skip KiCad.app even if nested, and find lowercase/mixed suite dir
        let nested = tmp.path().join("MountContent/KiCad");
        fs::create_dir_all(nested.join("KiCad.app/Contents/MacOS")).unwrap();
        let top_app = tmp.path().join("unrelated.app");
        fs::create_dir_all(&top_app).unwrap();

        let found = find_suite_dir(tmp.path(), "kicad").unwrap();
        assert_eq!(found, nested);
    }

    #[test]
    fn test_atomic_suite_install_preserves_symlinks_and_rolls_back() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("Applications");
        let staging = tmp.path().join("Staging");
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&staging).unwrap();

        // 1. Fresh suite install with internal symlink
        let v1_suite = staging.join("v1/KiCad");
        let v1_app = build_valid_mock_app(&v1_suite, "KiCad.app", "v1-bin");
        fs::create_dir_all(v1_app.join("Contents/Applications/pcbnew.app/Contents/MacOS")).unwrap();
        std::os::unix::fs::symlink(
            "KiCad.app/Contents/Applications/pcbnew.app",
            v1_suite.join("PCB Editor.app"),
        )
        .unwrap();

        let mut progress = InstallProgress::with_tree(None, "     ", None);
        install_staged_targets_atomic_in_dir(
            &apps,
            &[("KiCad".to_string(), v1_suite)],
            true,
            false,
            false,
            "     ",
            &mut progress,
            0,
            false,
        )
        .unwrap();

        let installed_suite = apps.join("KiCad");
        assert!(installed_suite.join("KiCad.app").is_dir());
        assert!(fs::symlink_metadata(installed_suite.join("PCB Editor.app"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_to_string(installed_suite.join("KiCad.app/Contents/MacOS/bin")).unwrap(),
            "v1-bin"
        );

        // 2. Upgrade suite atomically -> v2 replaces v1 without leaving backup behind
        let v2_suite = staging.join("v2/KiCad");
        build_valid_mock_app(&v2_suite, "KiCad.app", "v2-bin");
        install_staged_targets_atomic_in_dir(
            &apps,
            &[("KiCad".to_string(), v2_suite)],
            true,
            false,
            false,
            "     ",
            &mut progress,
            0,
            false,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(installed_suite.join("KiCad.app/Contents/MacOS/bin")).unwrap(),
            "v2-bin"
        );

        // 3. Invalid staged suite fails pre-flight validation -> existing v2 stays untouched
        let bad_suite = staging.join("bad/KiCad");
        fs::create_dir_all(&bad_suite).unwrap();
        let err = install_staged_targets_atomic_in_dir(
            &apps,
            &[("KiCad".to_string(), bad_suite)],
            true,
            false,
            false,
            "     ",
            &mut progress,
            0,
            false,
        )
        .unwrap_err();
        assert!(err.contains("no valid .app"));
        assert_eq!(
            fs::read_to_string(installed_suite.join("KiCad.app/Contents/MacOS/bin")).unwrap(),
            "v2-bin"
        );
    }

    #[test]
    fn test_atomic_multi_bundle_install_and_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("Applications");
        let staging = tmp.path().join("Staging");
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&staging).unwrap();

        // Install v1 of both Main.app and Helper.app
        let s1_main = build_valid_mock_app(&staging.join("v1"), "Main.app", "main-v1");
        let s1_help = build_valid_mock_app(&staging.join("v1"), "Helper.app", "help-v1");
        let mut progress = InstallProgress::with_tree(None, "     ", None);
        install_staged_targets_atomic_in_dir(
            &apps,
            &[
                ("Main.app".to_string(), s1_main),
                ("Helper.app".to_string(), s1_help),
            ],
            false,
            false,
            false,
            "     ",
            &mut progress,
            0,
            false,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(apps.join("Main.app/Contents/MacOS/bin")).unwrap(),
            "main-v1"
        );
        assert_eq!(
            fs::read_to_string(apps.join("Helper.app/Contents/MacOS/bin")).unwrap(),
            "help-v1"
        );

        // Attempt upgrade where Main.app is valid but Helper.app is missing -> rolls back safely
        let s2_main = build_valid_mock_app(&staging.join("v2"), "Main.app", "main-v2");
        let s2_missing_help = staging.join("v2/Helper.app");
        let err = install_staged_targets_atomic_in_dir(
            &apps,
            &[
                ("Main.app".to_string(), s2_main),
                ("Helper.app".to_string(), s2_missing_help),
            ],
            false,
            false,
            false,
            "     ",
            &mut progress,
            0,
            false,
        )
        .unwrap_err();
        assert!(err.contains("not a directory"));
        assert_eq!(
            fs::read_to_string(apps.join("Main.app/Contents/MacOS/bin")).unwrap(),
            "main-v1"
        );
        assert_eq!(
            fs::read_to_string(apps.join("Helper.app/Contents/MacOS/bin")).unwrap(),
            "help-v1"
        );
    }

    #[test]
    fn test_sync_app_cli_binaries_links_preserves_wrapper_prunes_stale_and_respects_collisions() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("Applications");
        let rpm_prefix = tmp.path().join("rpm");
        fs::create_dir_all(apps.join("Demo.app/Contents/MacOS")).unwrap();
        fs::create_dir_all(rpm_prefix.join("bin")).unwrap();

        let cli_src = apps.join("Demo.app/Contents/MacOS/demo-cli");
        fs::write(&cli_src, b"#!/bin/sh\necho ok\n").unwrap();

        // Pre-existing migrated wrapper script (regular file)
        let wrapper_path = rpm_prefix.join("bin/demo-wrapper");
        fs::write(&wrapper_path, b"#!/bin/sh\necho wrapper\n").unwrap();

        // Pre-existing stale symlink that is no longer in cli_binaries
        let stale_link = rpm_prefix.join("bin/old-demo");
        std::os::unix::fs::symlink(apps.join("Demo.app/Contents/MacOS/old"), &stale_link).unwrap();

        // Unmanaged file collision in rpm_prefix/bin
        let unmanaged = rpm_prefix.join("bin/unmanaged-cli");
        fs::write(&unmanaged, b"keep-me").unwrap();

        // File owned by another rpm-managed package
        let owned_other = rpm_prefix.join("bin/other-cli");
        fs::write(&owned_other, b"owned-by-other").unwrap();
        let cache = UpdateCache::new(vec![CachedApp {
            name: "OtherPkg".to_string(),
            package_type: PackageType::Tool,
            managed: true,
            installed_files: vec!["bin/other-cli".to_string()],
            ..Default::default()
        }]);

        let bins = vec![
            CaskBinary {
                source: "Demo.app/Contents/MacOS/demo-cli".to_string(),
                target: "demo".to_string(),
            },
            CaskBinary {
                source: "Demo.app/Contents/MacOS/demo-cli".to_string(),
                target: "unmanaged-cli".to_string(),
            },
            CaskBinary {
                source: "Demo.app/Contents/MacOS/demo-cli".to_string(),
                target: "other-cli".to_string(),
            },
        ];

        let prev_files = vec![
            "bin/demo-wrapper".to_string(),
            "bin/old-demo".to_string(),
        ];

        let outcome = sync_app_cli_binaries_in_dirs(
            "Demo",
            &bins,
            &prev_files,
            &apps,
            &rpm_prefix,
            &cache,
        );

        assert_eq!(outcome.linked, vec!["demo"]);
        assert_eq!(
            outcome.installed_files,
            vec!["bin/demo", "bin/demo-wrapper"]
        );
        assert_eq!(outcome.warnings.len(), 2);

        // New symlink created and points to cli_src
        assert_eq!(
            fs::read_link(rpm_prefix.join("bin/demo")).unwrap(),
            cli_src
        );
        // Migrated regular wrapper script preserved
        assert!(wrapper_path.is_file());
        // Stale symlink pruned
        assert!(fs::symlink_metadata(&stale_link).is_err());
        // Unmanaged & other-owned files untouched
        assert_eq!(fs::read_to_string(&unmanaged).unwrap(), "keep-me");
        assert_eq!(fs::read_to_string(&owned_other).unwrap(), "owned-by-other");
    }

    #[test]
    fn test_remove_app_installed_files_handles_files_dangling_symlinks_and_rejects_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let rpm_prefix = tmp.path().join("rpm");
        let outside = tmp.path().join("outside.txt");
        fs::create_dir_all(rpm_prefix.join("bin")).unwrap();
        fs::write(&outside, b"untouched").unwrap();

        let wrapper = rpm_prefix.join("bin/wrapper");
        fs::write(&wrapper, b"wrapper").unwrap();

        let dangling = rpm_prefix.join("bin/dangling");
        std::os::unix::fs::symlink(tmp.path().join("nonexistent-target"), &dangling).unwrap();

        let removed = remove_app_installed_files_in_prefix(
            &[
                "bin/wrapper".to_string(),
                "bin/dangling".to_string(),
                "../outside.txt".to_string(),
                "/etc/passwd".to_string(),
            ],
            &rpm_prefix,
        );

        assert_eq!(removed, vec!["bin/wrapper", "bin/dangling"]);
        assert!(!wrapper.exists());
        assert!(fs::symlink_metadata(&dangling).is_err());
        assert!(outside.exists());
    }

    #[test]
    fn test_concurrent_downloads_bounded_to_three_preserves_order_and_isolates_errors() {
        let in_flight = AtomicUsize::new(0);
        let max_in_flight = AtomicUsize::new(0);
        let mut results: Vec<Option<Result<usize, String>>> = vec![None; 5];

        run_concurrent_download_workers(
            5,
            MAX_CONCURRENT_DOWNLOADS,
            |task_idx, tx| {
                let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(current, Ordering::SeqCst);

                let _ = tx.send(DownloadEvent::Started { task_idx });
                let sleep_ms = match task_idx {
                    0 => 40,
                    1 => 30,
                    2 => 10,
                    3 => 20,
                    _ => 15,
                };
                std::thread::sleep(Duration::from_millis(sleep_ms));

                in_flight.fetch_sub(1, Ordering::SeqCst);
                if task_idx == 3 {
                    let _ = tx.send(DownloadEvent::Failed {
                        task_idx,
                        error: "simulated failure".to_string(),
                    });
                } else {
                    let _ = tx.send(DownloadEvent::FinishedCached {
                        task_idx,
                        dest: PathBuf::from(format!("/tmp/pkg-{}", task_idx)),
                        hash: format!("hash-{}", task_idx),
                    });
                }
            },
            |maybe_ev| match maybe_ev {
                Some(DownloadEvent::FinishedCached { task_idx, .. }) => {
                    results[task_idx] = Some(Ok(task_idx));
                }
                Some(DownloadEvent::Failed { task_idx, error }) => {
                    results[task_idx] = Some(Err(error));
                }
                _ => {}
            },
        );

        let peak = max_in_flight.load(Ordering::SeqCst);
        assert!(peak >= 2 && peak <= MAX_CONCURRENT_DOWNLOADS, "peak was {}", peak);

        let mut ok_indices = Vec::new();
        let mut failed_indices = Vec::new();
        for (idx, outcome) in results.into_iter().enumerate() {
            match outcome.expect("missing worker result") {
                Ok(i) => ok_indices.push(i),
                Err(_) => failed_indices.push(idx),
            }
        }
        assert_eq!(ok_indices, vec![0, 1, 2, 4]);
        assert_eq!(failed_indices, vec![3]);
    }

    fn make_sim_task(
        name: &str,
        local_ver: &str,
        remote_ver: &str,
        badge: &str,
    ) -> BatchInstallTask {
        BatchInstallTask {
            name: name.to_string(),
            local_version: Some(local_ver.to_string()),
            remote_version: remote_ver.to_string(),
            origin_badge: badge.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_concurrent_downloads_fewer_than_three_tasks() {
        // 1 task through coordinator
        let tasks_one = vec![make_sim_task("Zed", "1.31.0", "1.32.0", " [recipe: homebrew (verified)]")];
        let in_flight_1 = AtomicUsize::new(0);
        let peak_1 = AtomicUsize::new(0);
        let mut tr1 = TreeTranscript::new();
        let (ok1, err1) = download_tasks_concurrently_with(
            &tasks_one,
            true,
            false,
            false,
            &mut tr1,
            |task_idx, tx| {
                let cur = in_flight_1.fetch_add(1, Ordering::SeqCst) + 1;
                peak_1.fetch_max(cur, Ordering::SeqCst);
                let _ = tx.send(DownloadEvent::Started { task_idx });
                let _ = tx.send(DownloadEvent::Progress {
                    task_idx,
                    downloaded_bytes: 5_000_000,
                    total_bytes: Some(10_000_000),
                });
                std::thread::sleep(Duration::from_millis(15));
                in_flight_1.fetch_sub(1, Ordering::SeqCst);
                let _ = tx.send(DownloadEvent::FinishedDownload {
                    task_idx,
                    dest: PathBuf::from("/tmp/sim-zed.dmg"),
                    hash: "hash-0".to_string(),
                    downloaded_bytes: 10_000_000,
                    total_bytes: Some(10_000_000),
                    elapsed: Duration::from_millis(15),
                });
            },
        );
        assert_eq!(peak_1.load(Ordering::SeqCst), 1);
        assert!(err1.is_empty());
        assert_eq!(ok1.len(), 1);
        assert_eq!(ok1[0].0.name, "Zed");
        let text1: Vec<&str> = tr1
            .entries
            .iter()
            .filter_map(|e| match e {
                progress::TranscriptEntry::Text { line, .. } => Some(line.as_str()),
                _ => None,
            })
            .collect();
        assert!(text1.iter().any(|l| l.contains("└─")));

        // 2 tasks (< 3) where task 1 completes before task 0
        let tasks_two = vec![
            make_sim_task("Discord", "0.0.425", "0.0.427", " [recipe: homebrew (verified)]"),
            make_sim_task("Zed", "1.31.0", "1.32.0", " [recipe: homebrew (verified)]"),
        ];
        let in_flight_2 = AtomicUsize::new(0);
        let peak_2 = AtomicUsize::new(0);
        let mut tr2 = TreeTranscript::new();
        let (ok2, err2) = download_tasks_concurrently_with(
            &tasks_two,
            true,
            false,
            false,
            &mut tr2,
            |task_idx, tx| {
                let cur = in_flight_2.fetch_add(1, Ordering::SeqCst) + 1;
                peak_2.fetch_max(cur, Ordering::SeqCst);
                let _ = tx.send(DownloadEvent::Started { task_idx });
                let total = if task_idx == 0 { 20_000_000 } else { 10_000_000 };
                let _ = tx.send(DownloadEvent::Progress {
                    task_idx,
                    downloaded_bytes: 0,
                    total_bytes: Some(total),
                });
                std::thread::sleep(Duration::from_millis(if task_idx == 0 { 45 } else { 10 }));
                in_flight_2.fetch_sub(1, Ordering::SeqCst);
                let _ = tx.send(DownloadEvent::FinishedDownload {
                    task_idx,
                    dest: PathBuf::from(format!("/tmp/sim-{}.dmg", task_idx)),
                    hash: format!("hash-{}", task_idx),
                    downloaded_bytes: total,
                    total_bytes: Some(total),
                    elapsed: Duration::from_millis(if task_idx == 0 { 45 } else { 10 }),
                });
            },
        );
        assert!(peak_2.load(Ordering::SeqCst) <= 2);
        assert!(err2.is_empty());
        assert_eq!(ok2.len(), 2);
        assert_eq!(ok2[0].0.name, "Discord");
        assert_eq!(ok2[1].0.name, "Zed");
        let headers2: Vec<&str> = tr2
            .entries
            .iter()
            .filter_map(|e| match e {
                progress::TranscriptEntry::Text { line, .. }
                    if line.contains("Discord") || line.contains("Zed") =>
                {
                    Some(line.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(headers2.len(), 2);
        assert!(headers2[0].contains("├─") && headers2[0].contains("Zed"));
        assert!(headers2[1].contains("└─") && headers2[1].contains("Discord"));
    }

    #[test]
    #[ignore = "Interactive visual simulation for live terminal inspection (-- --ignored --nocapture)"]
    fn test_visual_demo_ui_simulation() {
        println!();

        // Scene 1: rpm update Cyan progress bar
        let sample_names = [
            "Zed",
            "Discord",
            "Mozilla Thunderbird",
            "Android Studio",
            "GitHub Desktop",
            "Spotify",
            "Tor Browser",
            "Obsidian",
        ];
        println!(
            "\x1b[1;34m==>\x1b[0m \x1b[1mChecking {} installed package(s)...\x1b[0m",
            sample_names.len()
        );
        let mut update_bar = progress::UpdateProgress::new(sample_names.len());
        for (idx, name) in sample_names.iter().enumerate() {
            update_bar.set_current(idx, name);
            std::thread::sleep(Duration::from_millis(200));
        }
        update_bar.clear();
        println!("\x1b[1;34m==>\x1b[0m 5 update(s) available (3 up to date).\n");

        let stream_simulated = |task_idx: usize,
                                total_mb: u64,
                                steps: u64,
                                step_delay_ms: u64,
                                tx: &mpsc::Sender<DownloadEvent>| {
            let total_bytes = total_mb * 1_048_576;
            let start = Instant::now();
            let _ = tx.send(DownloadEvent::Started { task_idx });
            let _ = tx.send(DownloadEvent::Progress {
                task_idx,
                downloaded_bytes: 0,
                total_bytes: Some(total_bytes),
            });
            for step in 1..=steps {
                std::thread::sleep(Duration::from_millis(step_delay_ms));
                let dl = (total_bytes * step) / steps;
                let _ = tx.send(DownloadEvent::Progress {
                    task_idx,
                    downloaded_bytes: dl,
                    total_bytes: Some(total_bytes),
                });
            }
            let _ = tx.send(DownloadEvent::FinishedDownload {
                task_idx,
                dest: PathBuf::from(format!("/tmp/sim-{}.dmg", task_idx)),
                hash: format!("sim-sha256-{}", task_idx),
                downloaded_bytes: total_bytes,
                total_bytes: Some(total_bytes),
                elapsed: start.elapsed(),
            });
        };

        // Scene 2: < 3 downloads (2 concurrent orange bars)
        let two_tasks = vec![
            make_sim_task("Discord", "0.0.425", "0.0.427", " \x1b[90m[recipe: homebrew (verified)]\x1b[0m"),
            make_sim_task("Zed", "1.31.0", "1.32.0", " \x1b[90m[recipe: homebrew (verified)]\x1b[0m"),
        ];
        let mut tr_two = TreeTranscript::new();
        tr_two.println("\x1b[1;34m==>\x1b[0m \x1b[1mDownloading 2 packages...\x1b[0m");
        let (ok_two, err_two) = download_tasks_concurrently_with(
            &two_tasks,
            true,
            false,
            false,
            &mut tr_two,
            |task_idx, tx| {
                if task_idx == 0 {
                    stream_simulated(task_idx, 42, 22, 45, tx);
                } else {
                    stream_simulated(task_idx, 85, 32, 50, tx);
                }
            },
        );
        assert!(err_two.is_empty());
        assert_eq!(ok_two.len(), 2);
        println!();

        // Scene 3: 5 packages (1 cached hit + 4 streamed at max 3 concurrent orange bars)
        let five_tasks = vec![
            make_sim_task("Android Studio", "2026.2.2", "2026.2.3", " \x1b[90m[recipe: homebrew (verified)]\x1b[0m"),
            make_sim_task("GitHub Desktop", "3.7.2", "4.0.0", " \x1b[90m[recipe: homebrew (verified)]\x1b[0m"),
            make_sim_task("Mozilla Thunderbird", "161.0", "162.0", " \x1b[90m[recipe: homebrew (verified)]\x1b[0m"),
            make_sim_task("Spotify", "1.3.12", "1.3.13", " \x1b[90m[recipe: homebrew (verified)]\x1b[0m"),
            make_sim_task("Tor Browser", "16.0.3", "16.0.4", " \x1b[90m[recipe: homebrew (verified)]\x1b[0m"),
        ];
        let mut tr_five = TreeTranscript::new();
        tr_five.println("\x1b[1;34m==>\x1b[0m \x1b[1mDownloading 5 packages...\x1b[0m");
        let (ok_five, err_five) = download_tasks_concurrently_with(
            &five_tasks,
            true,
            false,
            false,
            &mut tr_five,
            |task_idx, tx| match task_idx {
                0 => {
                    let _ = tx.send(DownloadEvent::FinishedCached {
                        task_idx,
                        dest: PathBuf::from("/tmp/sim-android-studio.dmg"),
                        hash: "sim-cached-sha256".to_string(),
                    });
                }
                1 => stream_simulated(task_idx, 120, 26, 45, tx),
                2 => stream_simulated(task_idx, 145, 34, 50, tx),
                3 => stream_simulated(task_idx, 96, 18, 45, tx),
                _ => stream_simulated(task_idx, 110, 22, 45, tx),
            },
        );
        assert!(err_five.is_empty());
        assert_eq!(ok_five.len(), 5);
        tr_five.println("  \x1b[38;2;90;90;90m│\x1b[0m");
        tr_five.println("\x1b[1;34m==>\x1b[0m \x1b[1mInstalling 5 packages...\x1b[0m\n");
    }

    #[test]
    fn test_install_upgrade_rollback_and_uninstall_fonts_in_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let fonts_dir = tmp.path().join("Fonts");
        let recipes_dir = tmp.path().join("recipes");
        let src_dir = tmp.path().join("src");
        fs::create_dir_all(&fonts_dir).unwrap();
        fs::create_dir_all(recipes_dir.join("homebrew/font")).unwrap();
        fs::create_dir_all(&src_dir).unwrap();

        let reg_v1 = src_dir.join("Demo-Regular.ttf");
        let bold_v1 = src_dir.join("Demo-Bold.ttf");
        fs::write(&reg_v1, b"font-reg-v1").unwrap();
        fs::write(&bold_v1, b"font-bold-v1").unwrap();

        // 1. Refuse unmanaged existing font file
        let unmanaged_target = fonts_dir.join("Demo-Regular.ttf");
        fs::write(&unmanaged_target, b"unmanaged").unwrap();
        let empty_cache = UpdateCache::new(vec![]);
        let unmanaged_err = install_font_files_atomic(
            &[("Demo-Regular.ttf".to_string(), reg_v1.clone())],
            "font-demo",
            &[],
            false,
            &fonts_dir,
            &empty_cache,
        )
        .unwrap_err();
        assert!(unmanaged_err.contains("not managed by rpm"));
        assert_eq!(fs::read(&unmanaged_target).unwrap(), b"unmanaged");
        fs::remove_file(&unmanaged_target).unwrap();

        // 2. Fresh install of 2 font files
        let installed = install_font_files_atomic(
            &[
                ("Demo-Regular.ttf".to_string(), reg_v1),
                ("Demo-Bold.ttf".to_string(), bold_v1),
            ],
            "font-demo",
            &[],
            false,
            &fonts_dir,
            &empty_cache,
        )
        .unwrap();
        assert_eq!(installed, vec!["Demo-Regular.ttf", "Demo-Bold.ttf"]);
        assert_eq!(fs::read(fonts_dir.join("Demo-Regular.ttf")).unwrap(), b"font-reg-v1");
        assert_eq!(fs::read(fonts_dir.join("Demo-Bold.ttf")).unwrap(), b"font-bold-v1");

        let mut cache = UpdateCache::new(vec![CachedApp {
            name: "font-demo".to_string(),
            package_type: PackageType::Font,
            local_version: "1.0.0".to_string(),
            remote_version: "2.0.0".to_string(),
            managed: true,
            installed_files: installed.clone(),
            ..Default::default()
        }]);

        // 3. Upgrade replacing Demo-Regular.ttf and pruning stale Demo-Bold.ttf
        let reg_v2 = src_dir.join("Demo-Regular-v2.ttf");
        fs::write(&reg_v2, b"font-reg-v2").unwrap();
        let upgraded = install_font_files_atomic(
            &[("Demo-Regular.ttf".to_string(), reg_v2)],
            "font-demo",
            &installed,
            false,
            &fonts_dir,
            &cache,
        )
        .unwrap();
        assert_eq!(upgraded, vec!["Demo-Regular.ttf"]);
        assert_eq!(fs::read(fonts_dir.join("Demo-Regular.ttf")).unwrap(), b"font-reg-v2");
        assert!(!fonts_dir.join("Demo-Bold.ttf").exists());

        if let Some(entry) = cache.find_by_type_mut("font-demo", PackageType::Font) {
            entry.local_version = "2.0.0".to_string();
            entry.installed_files = upgraded.clone();
        }

        // 4. Rollback mid-batch preserves Demo-Regular.ttf v2 when second copy fails
        let reg_v3 = src_dir.join("Demo-Regular-v3.ttf");
        fs::write(&reg_v3, b"font-reg-v3").unwrap();
        let missing_src = src_dir.join("DoesNotExist.ttf");
        let rb_err = install_font_files_atomic(
            &[
                ("Demo-Regular.ttf".to_string(), reg_v3),
                ("Demo-Italic.ttf".to_string(), missing_src),
            ],
            "font-demo",
            &upgraded,
            false,
            &fonts_dir,
            &cache,
        )
        .unwrap_err();
        assert!(rb_err.contains("Failed copying font"));
        assert_eq!(fs::read(fonts_dir.join("Demo-Regular.ttf")).unwrap(), b"font-reg-v2");
        assert!(!fonts_dir.join("Demo-Italic.ttf").exists());

        // 5. Uninstall removes font files, clears cache, and removes generated homebrew font recipe
        let hb_recipe = recipes_dir.join("homebrew/font/font-demo.toml");
        fs::write(
            &hb_recipe,
            r#"
name = "font-demo"
package_type = "font"
font_files = ["Demo-Regular.ttf"]
origin = "homebrew"
track = "verified"
[source]
type = "homebrew_cask"
cask = "font-demo"
[livecheck]
strategy = "homebrew_cask"
cask = "font-demo"
"#,
        )
        .unwrap();
        let removed = uninstall_font_in_dirs("font-demo", &fonts_dir, &recipes_dir, &mut cache).unwrap();
        assert_eq!(removed, vec!["Demo-Regular.ttf"]);
        assert!(!fonts_dir.join("Demo-Regular.ttf").exists());
        assert!(!hb_recipe.exists());
        let entry = cache.find_by_type("font-demo", PackageType::Font).unwrap();
        assert!(!entry.managed);
        assert!(entry.installed_files.is_empty());
    }
}
