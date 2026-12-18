//! CLI command dispatch.
//!
//! `main` stays thin: parse argv → `cli::run`. Commands live here and coordinate
//! `recipe` / `network` / `version` / `cache` / `local` / `installer`.

use crate::cache::{self, CachedApp, UpdateCache};
use crate::config;
use crate::config_tui;
use crate::formula;
use crate::installer;
use crate::local;
use crate::migrate;
use crate::network;
use crate::paths;
use crate::progress;
use crate::recipe::{self, PackageType};
use crate::self_update;
use crate::tool_installer;
use crate::version::{self, VersionComparison};
use std::io::Write;

fn parse_package_type_flag(args: &[String]) -> Result<Option<PackageType>, String> {
    let want_app = args.iter().any(|a| {
        matches!(a.as_str(), "--app" | "-app" | "--cask" | "-cask")
    });
    let want_tool = args.iter().any(|a| {
        matches!(a.as_str(), "--tool" | "-tool" | "--formula" | "-formula")
    });
    let want_font = args.iter().any(|a| {
        matches!(a.as_str(), "--font" | "-font" | "--fonts" | "-fonts")
    });
    let mut selected = Vec::new();
    if want_app {
        selected.push(PackageType::App);
    }
    if want_tool {
        selected.push(PackageType::Tool);
    }
    if want_font {
        selected.push(PackageType::Font);
    }
    match selected.len() {
        0 => Ok(None),
        1 => Ok(Some(selected[0])),
        _ => Err("Cannot combine --app, --tool, and --font flags.".to_string()),
    }
}

fn parse_quarantine_flag(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--no-quarantine" | "-no-quarantine" | "--strip-quarantine" | "-strip-quarantine"
        )
    })
}

fn has_verbose_flag(args: &[String], skip: usize) -> bool {
    args.iter()
        .skip(skip)
        .any(|arg| arg == "-v" || arg == "--verbose" || arg == "-verbose")
}

fn resolve_verbose(args: &[String], skip: usize, default_verbose: bool) -> bool {
    default_verbose || has_verbose_flag(args, skip)
}

fn resolve_no_quarantine(args: &[String], default_no_quarantine: bool) -> bool {
    default_no_quarantine || parse_quarantine_flag(args)
}

fn parse_migrate_scope(args: &[String]) -> migrate::MigrateScope {
    let want_apps = args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--apps" | "-apps" | "--app" | "-app" | "--casks" | "-casks" | "--cask" | "-cask"
        )
    });
    let want_tools = args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--tools"
                | "-tools"
                | "--tool"
                | "-tool"
                | "--formulae"
                | "-formulae"
                | "--formula"
                | "-formula"
        )
    });
    let want_fonts = args.iter().any(|a| {
        matches!(a.as_str(), "--fonts" | "-fonts" | "--font" | "-font")
    });
    let want_all = args.iter().any(|a| matches!(a.as_str(), "--all" | "-all"));
    if want_all {
        return migrate::MigrateScope::All;
    }
    match (want_apps, want_tools, want_fonts) {
        (true, true, true) => migrate::MigrateScope::All,
        (true, true, false) => migrate::MigrateScope::Both,
        (true, false, false) => migrate::MigrateScope::Apps,
        (false, true, false) => migrate::MigrateScope::Tools,
        (false, false, true) => migrate::MigrateScope::Fonts,
        (_, _, true) => migrate::MigrateScope::All,
        (false, false, false) => migrate::MigrateScope::Prompt,
    }
}

fn format_disambiguation_error(cmd_sub: &str, query: &str) -> String {
    format!(
        "\x1b[31mError:\x1b[0m '{}' matches multiple package types (app, tool, or font).\n\
         Please specify which one you want:\n  \
         {} {} --tool {}\n  \
         {} {} --app {}\n  \
         {} {} --font {}",
        query,
        paths::runner_cmd(),
        cmd_sub,
        query,
        paths::runner_cmd(),
        cmd_sub,
        query,
        paths::runner_cmd(),
        cmd_sub,
        query
    )
}

/// Entry point from `main`. Returns a process exit code (0 = success).
pub fn run(args: &[String]) -> i32 {
    let command = args.get(1).map(String::as_str).unwrap_or("help");
    let cfg = config::Config::load_or_default();

    match command {
        "update" => {
            let is_verbose = resolve_verbose(args, 2, cfg.defaults.verbose);
            cmd_update(is_verbose)
        }
        "upgrade" => {
            let is_verbose = resolve_verbose(args, 2, cfg.defaults.verbose);
            let is_clean = args
                .iter()
                .any(|arg| arg == "-c" || arg == "--clean" || arg == "-clean");
            let force_quarantine_strip = resolve_no_quarantine(args, cfg.defaults.no_quarantine);
            cmd_upgrade(
                is_verbose,
                is_clean,
                force_quarantine_strip,
                cfg.cleanup.auto_cleanup_upgrade,
            )
        }
        "install" => {
            let is_verbose = resolve_verbose(args, 2, cfg.defaults.verbose);
            let is_clean = args
                .iter()
                .any(|arg| arg == "-c" || arg == "--clean" || arg == "-clean");
            let force_quarantine_strip = resolve_no_quarantine(args, cfg.defaults.no_quarantine);
            let type_filter = match parse_package_type_flag(args) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("\x1b[31mError:\x1b[0m {}", e);
                    return 1;
                }
            };
            let track_override = if args
                .iter()
                .any(|arg| arg == "--upstream" || arg == "-upstream")
            {
                Some(config::HomebrewTrack::Upstream)
            } else if args.iter().any(|arg| {
                arg == "--verified" || arg == "-verified" || arg == "--default" || arg == "-default"
            }) {
                Some(config::HomebrewTrack::Default)
            } else {
                None
            };
            let apps: Vec<&str> = args
                .iter()
                .skip(2)
                .filter(|arg| !arg.starts_with('-'))
                .map(String::as_str)
                .collect();
            if apps.is_empty() {
                eprintln!(
                    "\x1b[31mUsage:\x1b[0m {} install [-v] [-c] [--app | --tool] [--upstream | --verified] [--no-quarantine] <package>...",
                    paths::runner_cmd()
                );
                1
            } else {
                cmd_install(
                    &apps,
                    is_verbose,
                    is_clean,
                    track_override,
                    type_filter,
                    force_quarantine_strip,
                    cfg.cleanup.auto_cleanup_install,
                )
            }
        }
        "uninstall" | "-uninstall" | "--uninstall" => {
            let type_filter = match parse_package_type_flag(args) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("\x1b[31mError:\x1b[0m {}", e);
                    return 1;
                }
            };
            let target = args.iter().skip(2).find(|arg| !arg.starts_with('-'));
            match target {
                Some(pkg) => cmd_uninstall(pkg, type_filter),
                None => {
                    eprintln!(
                        "\x1b[31mUsage:\x1b[0m {} uninstall [--app | --tool] <package>",
                        paths::runner_cmd()
                    );
                    1
                }
            }
        }
        "cleanup" | "clean" | "autoclean" => {
            let is_verbose = resolve_verbose(args, 2, cfg.defaults.verbose);
            let app = args.iter().skip(2).find(|arg| !arg.starts_with('-'));
            cmd_cleanup(app.map(|s| s.as_str()), is_verbose)
        }
        "config" => {
            let is_verbose = resolve_verbose(args, 2, cfg.defaults.verbose);
            cmd_config(args, is_verbose)
        }
        "migrate" => {
            let is_verbose = resolve_verbose(args, 2, cfg.defaults.verbose);
            let is_dry_run = args
                .iter()
                .any(|arg| arg == "--dry-run" || arg == "-dry-run");
            let scope = parse_migrate_scope(args);
            let force_quarantine_strip = resolve_no_quarantine(args, cfg.defaults.no_quarantine);
            let track_override = if args
                .iter()
                .any(|arg| arg == "--upstream" || arg == "-upstream")
            {
                Some(config::HomebrewTrack::Upstream)
            } else if args.iter().any(|arg| {
                arg == "--verified" || arg == "-verified" || arg == "--default" || arg == "-default"
            }) {
                Some(config::HomebrewTrack::Default)
            } else {
                None
            };
            let positional: Vec<&str> = args
                .iter()
                .skip(2)
                .filter(|arg| !arg.starts_with('-'))
                .map(String::as_str)
                .collect();
            let invalid_arg = match positional.as_slice() {
                [] => None,
                [src] if src.eq_ignore_ascii_case("homebrew") || src.eq_ignore_ascii_case("brew") => {
                    None
                }
                [src] => Some(format!(
                    "Unsupported migration source '{}'. Migration is interactive; run `{} migrate` or `{} migrate homebrew`.",
                    src,
                    paths::runner_cmd(),
                    paths::runner_cmd()
                )),
                _ => Some(format!(
                    "Unexpected arguments `{}`. Migration is interactive; run `{} migrate` or `{} migrate homebrew`.",
                    positional.join(" "),
                    paths::runner_cmd(),
                    paths::runner_cmd()
                )),
            };
            if let Some(err) = invalid_arg {
                eprintln!("\x1b[31mError:\x1b[0m {}", err);
                1
            } else {
                migrate::run_homebrew_migration(
                    scope,
                    is_verbose,
                    is_dry_run,
                    track_override,
                    force_quarantine_strip,
                )
            }
        }
        "list" | "-list" | "--list" => {
            let is_verbose = resolve_verbose(args, 2, cfg.defaults.verbose);
            cmd_list(is_verbose)
        }
        "self-update" | "selfupdate" => {
            let is_verbose = resolve_verbose(args, 2, cfg.defaults.verbose);
            self_update::cmd_self_update(is_verbose)
        }
        "self" if args.get(2).map(String::as_str) == Some("update") => {
            let is_verbose = resolve_verbose(args, 3, cfg.defaults.verbose);
            self_update::cmd_self_update(is_verbose)
        }
        "version" | "--version" | "-v" | "-V" => {
            println!("rpm [{}]", env!("CARGO_PKG_VERSION"));
            0
        }
        "help" | "--help" | "-h" => {
            print_help();
            0
        }
        other => {
            eprintln!("\x1b[31mUnknown command:\x1b[0m {}", other);
            print_help();
            1
        }
    }
}

fn print_help() {
    let recipes = recipe::load_recipes().unwrap_or_default();
    let tracked_names: Vec<String> = recipes
        .iter()
        .map(|r| {
            if r.aliases.is_empty() {
                r.name.clone()
            } else {
                format!("{} ({})", r.name, r.aliases.join(", "))
            }
        })
        .collect();

    let version = env!("CARGO_PKG_VERSION");
    let available_recipes = if tracked_names.is_empty() {
        "None found in recipes/".to_string()
    } else {
        tracked_names.join("\n  ")
    };

    let cmd = paths::runner_cmd();
    let mode_str = if paths::is_dev_mode() {
        " [dev mode]"
    } else {
        ""
    };

    println!(
        "\x1b[1mrorys-package-manager\x1b[0m (v{version}{mode_str}) — macOS app & CLI tool package manager

\x1b[1mUsage:\x1b[0m
  {cmd} <command> [package]

\x1b[1mCommands:\x1b[0m
  update [-v]            Check installed apps & tools against upstream, evaluate versions, and write update cache
  upgrade [-v] [-c] [--no-quarantine]
                         Download, verify SHA-256, and install pending updates (from cache)
  install [-v] [-c] [--app | --tool | --font] [--upstream | --verified] [--no-quarantine] <package>...
                         Install one or more apps, CLI tools, or fonts on-demand (-c for clean install)
  uninstall [--app | --tool | --font] <package>
                         Safely remove a managed app, CLI tool, or font (auto-cleans unused deps)
  cleanup [pkg] [-v]     Remove cached downloads from staging (or for a specific package)
  list [-v]              List installed packages by category (use -v for versions and details)
  config [--show]        Open interactive configuration TUI (auto-cleanup, Homebrew track, default flags)
  migrate [homebrew] [--apps | --tools | --fonts | --all] [--dry-run] [-v] [--upstream | --verified]
                         Interactively adopt Homebrew GUI apps, CLI tools, and/or fonts into rpm
  self-update [-v]       Update rpm itself from GitHub Releases and sync native recipes
  version, -v, --version Show the installed rpm version
  help                   Show this message

\x1b[1mAvailable Recipes:\x1b[0m
  {available_recipes}

\x1b[1mExamples:\x1b[0m
  {cmd} update
  {cmd} update -v
  {cmd} list
  {cmd} list -v
  {cmd} config
  {cmd} install vlc
  {cmd} install jq
  {cmd} install --tool emacs
  {cmd} install -c qbt
  {cmd} cleanup
  {cmd} cleanup librewolf
  {cmd} upgrade
  {cmd} uninstall qbittorrent
"
    );
}

fn print_recipe_entry(
    r: &recipe::Recipe,
    local_ver: &str,
    managed: bool,
    cache_entry: Option<&CachedApp>,
) {
    let aliases_str = if r.aliases.is_empty() {
        String::new()
    } else {
        format!(" [aliases: {}]", r.aliases.join(", "))
    };

    let ver_badge = if local_ver == "Not Installed" {
        "[\x1b[90mNot Installed\x1b[0m]".to_string()
    } else {
        format!("[\x1b[32m{}\x1b[0m]", local_ver)
    };

    let status_suffix = if local_ver == "Not Installed" {
        ""
    } else if managed {
        " [managed]"
    } else {
        " [unmanaged]"
    };

    let type_badge = format!("[{}]", r.package_type);
    let target_label = if r.is_tool() {
        if r.is_keg_only() {
            format!("pkg/{}/{} [keg-only]", r.name, local_ver)
        } else if cache_entry.map(|c| c.is_library_dep).unwrap_or(false) {
            format!("deps/{}/{}", r.name, local_ver)
        } else {
            format!("{}/bin", paths::tool_prefix().display())
        }
    } else if r.is_font() {
        let count = cache_entry
            .map(|c| c.installed_files.len())
            .filter(|&n| n > 0)
            .unwrap_or(r.font_files.len());
        format!("{} ({} font file(s))", paths::fonts_dir().display(), count)
    } else if let Some(ref suite) = r.suite_dir {
        format!("/Applications/{}/ [suite]", suite)
    } else if !r.extra_bundles.is_empty() {
        format!("{} (+ {})", r.bundle_name, r.extra_bundles.join(", "))
    } else {
        r.bundle_name.clone()
    };

    let origin_str = format!(" {}", r.origin().colored_badge());

    println!(
        "  • \x1b[1m{}\x1b[0m {} {}{} — \x1b[36m{}\x1b[0m (Status: {}{}){}",
        r.name,
        type_badge,
        ver_badge,
        aliases_str,
        target_label,
        if local_ver == "Not Installed" {
            "\x1b[90mNot Installed\x1b[0m"
        } else {
            "\x1b[32mInstalled\x1b[0m"
        },
        status_suffix,
        origin_str
    );
    if let Some(entry) = cache_entry {
        if r.is_tool() && !entry.required_by.is_empty() {
            println!(
                "    \x1b[90mRequired by: {}{}\x1b[0m",
                entry.required_by.join(", "),
                if !entry.installed_on_request {
                    " (auto-installed dependency)"
                } else {
                    ""
                }
            );
        }
    }
    if let Some(desc) = &r.description {
        println!("    \x1b[90m{}\x1b[0m", desc);
    }
}

struct InstalledListItem<'a> {
    recipe: &'a recipe::Recipe,
    local_ver: String,
    managed: bool,
    entry: Option<&'a CachedApp>,
}

fn format_list_section_header(title: &str, count: usize) -> String {
    format!("\x1b[1;36m# {}\x1b[0m \x1b[90m({})\x1b[0m", title, count)
}

fn partition_installed_list<'a>(
    items: Vec<InstalledListItem<'a>>,
) -> Vec<(&'static str, Vec<InstalledListItem<'a>>)> {
    let mut apps = Vec::new();
    let mut tools = Vec::new();
    let mut fonts = Vec::new();
    let mut dependencies = Vec::new();

    for item in items {
        if item.recipe.is_font() {
            fonts.push(item);
        } else if !item.recipe.is_tool() {
            apps.push(item);
        } else if item
            .entry
            .map(|e| !e.installed_on_request)
            .unwrap_or(false)
        {
            dependencies.push(item);
        } else {
            tools.push(item);
        }
    }

    [
        ("Apps", apps),
        ("Tools", tools),
        ("Fonts", fonts),
        ("Dependencies", dependencies),
    ]
    .into_iter()
    .filter(|(_, entries)| !entries.is_empty())
    .collect()
}

fn format_compact_list_output(
    sections: &[(&'static str, Vec<InstalledListItem<'_>>)],
    total_count: usize,
    term_width: usize,
) -> Vec<String> {
    const MARGIN: usize = 2;
    const COL_GAP: usize = 4;
    const MIN_COL_WIDTH: usize = 24;

    let mut lines = Vec::new();
    lines.push(format!(
        "\x1b[1;34m==>\x1b[0m \x1b[1mInstalled Packages ({}):\x1b[0m",
        total_count
    ));
    for (title, entries) in sections {
        lines.push(String::new());
        lines.push(format_list_section_header(title, entries.len()));

        let cells: Vec<String> = entries
            .iter()
            .map(|item| format!("• \x1b[1m{}\x1b[0m", item.recipe.name))
            .collect();

        if cells.len() >= 2 {
            let rows = cells.len().div_ceil(2);
            let max_left = cells[..rows]
                .iter()
                .map(|c| progress::visible_width(c))
                .max()
                .unwrap_or(0);
            let max_right = cells[rows..]
                .iter()
                .map(|c| progress::visible_width(c))
                .max()
                .unwrap_or(0);

            if MARGIN + max_left + COL_GAP + max_right <= term_width {
                let col_width =
                    if MARGIN + max_left.max(MIN_COL_WIDTH) + COL_GAP + max_right <= term_width {
                        max_left.max(MIN_COL_WIDTH)
                    } else {
                        max_left
                    };
                for r in 0..rows {
                    let left = &cells[r];
                    if let Some(right) = cells.get(r + rows) {
                        let pad = col_width.saturating_sub(progress::visible_width(left)) + COL_GAP;
                        lines.push(format!("  {}{}{}", left, " ".repeat(pad), right));
                    } else {
                        lines.push(format!("  {}", left));
                    }
                }
                continue;
            }
        }

        for cell in cells {
            lines.push(format!("  {}", cell));
        }
    }
    lines
}

/// Lists only packages that are currently installed locally.
fn cmd_list(verbose: bool) -> i32 {
    let recipes = match recipe::load_recipes() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("\x1b[31mFailed to load recipes: {}\x1b[0m", e);
            return 1;
        }
    };
    let current_cache = cache::load_cache_or_empty().unwrap_or_else(|_| UpdateCache::new(vec![]));

    let installed_recipes: Vec<InstalledListItem<'_>> = recipes
        .iter()
        .filter_map(|r| {
            local::get_recipe_local_version(r).map(|ver| {
                let entry = current_cache.find_by_type(&r.name, r.package_type);
                let managed = entry.map(|e| e.managed).unwrap_or(false);
                InstalledListItem {
                    recipe: r,
                    local_ver: ver,
                    managed,
                    entry,
                }
            })
        })
        .collect();

    if installed_recipes.is_empty() {
        println!("\x1b[1;34m==>\x1b[0m No packages currently installed.");
        println!(
            "    Run \x1b[1m{} install <package>\x1b[0m to install an app or tool.",
            paths::runner_cmd()
        );
        return 0;
    }

    let total_count = installed_recipes.len();
    let sections = partition_installed_list(installed_recipes);

    if verbose {
        println!(
            "\x1b[1;34m==>\x1b[0m \x1b[1mInstalled Packages ({}):\x1b[0m",
            total_count
        );
        for (title, entries) in &sections {
            println!("\n{}", format_list_section_header(title, entries.len()));
            for item in entries {
                print_recipe_entry(item.recipe, &item.local_ver, item.managed, item.entry);
            }
        }
    } else {
        for line in format_compact_list_output(&sections, total_count, progress::get_terminal_width()) {
            println!("{}", line);
        }
    }
    0
}

/// `rpm config [--show]` — interactively configure `rpm` settings or print current settings.
fn cmd_config(args: &[String], is_verbose: bool) -> i32 {
    let extra: Vec<&str> = args
        .iter()
        .skip(2)
        .filter(|arg| !matches!(arg.as_str(), "-v" | "--verbose" | "-verbose"))
        .map(String::as_str)
        .collect();

    match extra.as_slice() {
        [] => config_tui::run_config_tui(is_verbose),
        [flag] if matches!(*flag, "--show" | "-show" | "--list" | "-list") => {
            let cfg = config::Config::load_or_default();
            config_tui::print_config_summary(&cfg, is_verbose);
            0
        }
        _ => {
            eprintln!("\x1b[31mUsage:\x1b[0m {} config [--show]", paths::runner_cmd());
            1
        }
    }
}

/// `rpm upgrade` — read `local/cache.toml`, download + verify + install pending apps.
fn cmd_upgrade(
    verbose: bool,
    clean: bool,
    force_quarantine_strip: bool,
    auto_cleanup: bool,
) -> i32 {
    match installer::upgrade_pending(verbose, clean, force_quarantine_strip) {
        Ok(0) => {
            println!(
                "\x1b[1;34m==>\x1b[0m Nothing to upgrade. Run \x1b[1m{} update\x1b[0m if you expect changes.",
                paths::runner_cmd()
            );
            0
        }
        Ok(_n) => {
            if auto_cleanup {
                if let Err(e) = installer::auto_cleanup_staging(verbose) {
                    eprintln!("\x1b[33mWarning:\x1b[0m auto-cleanup failed: {}", e);
                }
            }
            0
        }
        Err(e) => {
            eprintln!("\x1b[31mupgrade failed:\x1b[0m {}", e);
            1
        }
    }
}

pub(crate) fn prompt_user_for_track(app_name: &str) -> config::HomebrewTrack {
    println!("\nSelect verification track for '{}':", app_name);
    println!("  [1] Homebrew Verified (Recommended)");
    println!("      • Pre-verified SHA-256 checksum vetted by Homebrew CI");
    println!("      • Protection against compromised or modified downloads");
    println!("  [2] Direct Upstream (Zero-Day)");
    println!("      • Direct from developer releases, checksum computed on download");
    println!("      • Instant zero-day updates without waiting for Homebrew vetting");
    print!("Choose [1/2] (default: 1): ");
    let _ = std::io::stdout().flush();

    let mut input = String::new();
    if std::io::stdin().read_line(&mut input).is_ok() {
        let trimmed = input.trim();
        if trimmed == "2" || trimmed.eq_ignore_ascii_case("upstream") {
            return config::HomebrewTrack::Upstream;
        }
    }
    config::HomebrewTrack::Default
}

pub(crate) fn generate_cask_recipe_toml(
    info: &network::HomebrewCaskInfo,
    track: config::HomebrewTrack,
    quarantine_strip: bool,
) -> String {
    let clean_conflicts = info
        .conflicts
        .iter()
        .map(|c| format!("\"{}\"", c))
        .collect::<Vec<_>>()
        .join(", ");

    let conflicts_line = if info.conflicts.is_empty() {
        String::new()
    } else {
        format!("conflicting_applications = [{}]\n", clean_conflicts)
    };

    let homepage_line = match &info.homepage {
        Some(hp) if !hp.is_empty() => format!("homepage = \"{}\"\n", hp),
        _ => String::new(),
    };

    let desc_line = match &info.desc {
        Some(d) if !d.is_empty() => format!("description = \"{}\"\n", d.replace('"', "\\\"")),
        _ => String::new(),
    };

    let mut artifact_lines = String::new();
    let mut cli_binaries_block = String::new();
    if info.is_font_cask() {
        artifact_lines.push_str("package_type = \"font\"\n");
        let fonts = info
            .font_files
            .iter()
            .map(|f| format!("\"{}\"", f.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(", ");
        artifact_lines.push_str(&format!("font_files = [{}]\n", fonts));
    } else {
        if let Some(ref suite) = info.suite_dir {
            if !suite.trim().is_empty() {
                artifact_lines.push_str(&format!(
                    "suite_dir = \"{}\"\n",
                    suite.replace('"', "\\\"")
                ));
            }
        }
        if !info.bundle_name.trim().is_empty() {
            artifact_lines.push_str(&format!(
                "bundle_name = \"{}\"\n",
                info.bundle_name.replace('"', "\\\"")
            ));
        }
        if !info.extra_bundles.is_empty() {
            let extras = info
                .extra_bundles
                .iter()
                .map(|b| format!("\"{}\"", b.replace('"', "\\\"")))
                .collect::<Vec<_>>()
                .join(", ");
            artifact_lines.push_str(&format!("extra_bundles = [{}]\n", extras));
        }

        for bin in &info.cli_binaries {
            cli_binaries_block.push_str(&format!(
                "\n[[cli_binaries]]\nsource = \"{}\"\ntarget = \"{}\"\n",
                bin.source.replace('\\', "\\\\").replace('"', "\\\""),
                bin.target.replace('\\', "\\\\").replace('"', "\\\"")
            ));
        }
    }

    match track {
        config::HomebrewTrack::Default | config::HomebrewTrack::Request => {
            format!(
                "name = \"{}\"\naliases = [\"{}\"]\n{}origin = \"homebrew\"\ntrack = \"verified\"\n{}{}quarantine_strip = {}\n{}\n[source]\ntype = \"homebrew_cask\"\ncask = \"{}\"\n\n[livecheck]\nstrategy = \"homebrew_cask\"\ncask = \"{}\"\n{}",
                info.name.replace('"', "\\\""),
                info.token,
                artifact_lines,
                homepage_line,
                desc_line,
                quarantine_strip,
                conflicts_line,
                info.token,
                info.token,
                cli_binaries_block
            )
        }
        config::HomebrewTrack::Upstream => {
            let gh_regex =
                regex::Regex::new(r"^https://github\.com/([^/]+)/([^/]+)/releases").unwrap();
            if let Some(caps) = gh_regex.captures(&info.download_url) {
                let owner = &caps[1];
                let repo = &caps[2];
                format!(
                    "name = \"{}\"\naliases = [\"{}\"]\n{}origin = \"homebrew\"\ntrack = \"upstream\"\n{}{}quarantine_strip = {}\n{}\n[source]\ntype = \"github_release\"\nlocator = \"{}/{}\"\n\n[livecheck]\nstrategy = \"github_latest_release\"\n{}",
                    info.name.replace('"', "\\\""),
                    info.token,
                    artifact_lines,
                    homepage_line,
                    desc_line,
                    quarantine_strip,
                    conflicts_line,
                    owner,
                    repo,
                    cli_binaries_block
                )
            } else {
                format!(
                    "name = \"{}\"\naliases = [\"{}\"]\n{}origin = \"homebrew\"\ntrack = \"upstream\"\n{}{}quarantine_strip = {}\n{}\n[source]\ntype = \"direct_url\"\nurl_template = \"{}\"\n\n[livecheck]\nstrategy = \"homebrew_cask\"\ncask = \"{}\"\n{}",
                    info.name.replace('"', "\\\""),
                    info.token,
                    artifact_lines,
                    homepage_line,
                    desc_line,
                    quarantine_strip,
                    conflicts_line,
                    info.download_url,
                    info.token,
                    cli_binaries_block
                )
            }
        }
    }
}

fn warn_upstream_unsupported_on_tool(name: &str, track_override: Option<config::HomebrewTrack>) {
    if track_override == Some(config::HomebrewTrack::Upstream) {
        eprintln!(
            "\x1b[33mWarning:\x1b[0m --upstream is not supported on tools yet ('{}'). Using Homebrew verified bottle.",
            name
        );
    }
}

/// Helper to finalize an on-demand Homebrew cask resolution (unmanaged check, track, save TOML).
fn finalize_cask_resolution(
    info: network::HomebrewCaskInfo,
    verbose: bool,
    track_override: Option<config::HomebrewTrack>,
    force_quarantine_strip: bool,
) -> Option<recipe::Recipe> {
    if verbose {
        println!(
            "\x1b[1;34m==>\x1b[0m Found '{}' in Homebrew Cask catalog.",
            info.name
        );
    }

    let is_font = info.is_font_cask();
    if is_font {
        if let Err(err) = installer::check_unmanaged_font_targets(
            &info.name,
            &info.token,
            &info.font_files,
        ) {
            eprintln!("\x1b[31mError:\x1b[0m {}", err);
            return None;
        }
    } else {
        let mut target_paths: Vec<std::path::PathBuf> = Vec::new();
        if let Some(ref suite) = info.suite_dir {
            let trimmed = suite.trim();
            if !trimmed.is_empty() {
                target_paths.push(std::path::PathBuf::from(format!("/Applications/{}", trimmed)));
            }
        }
        if !info.bundle_name.trim().is_empty() {
            let clean_bundle = if info.bundle_name.ends_with(".app") {
                info.bundle_name.clone()
            } else {
                format!("{}.app", info.bundle_name)
            };
            target_paths.push(std::path::PathBuf::from(format!(
                "/Applications/{}",
                clean_bundle
            )));
        }
        for extra in &info.extra_bundles {
            let trimmed = extra.trim();
            if !trimmed.is_empty() {
                let clean = if trimmed.ends_with(".app") {
                    trimmed.to_string()
                } else {
                    format!("{}.app", trimmed)
                };
                target_paths.push(std::path::PathBuf::from(format!("/Applications/{}", clean)));
            }
        }
        if let Err(err) = installer::check_unmanaged_app_targets(
            &info.name,
            &info.token,
            &target_paths,
            &[&info.bundle_name, info.suite_dir.as_deref().unwrap_or("")],
        ) {
            eprintln!("\x1b[31mError:\x1b[0m {}", err);
            return None;
        }
    }

    if info.disabled {
        if force_quarantine_strip {
            println!(
                "  \x1b[33mNotice:\x1b[0m Homebrew cask is disabled ({}: {}). rpm will strip quarantine.",
                info.name,
                info.disable_reason
                    .as_deref()
                    .unwrap_or("fails security check")
            );
        } else {
            println!(
                "  \x1b[33mNotice:\x1b[0m Homebrew cask is disabled ({}: {}). Pass --no-quarantine if macOS blocks launch.",
                info.name,
                info.disable_reason
                    .as_deref()
                    .unwrap_or("fails security check")
            );
        }
    }

    let effective_track = track_override.unwrap_or_else(|| {
        let cfg = config::Config::load_or_default();
        match cfg.homebrew.track {
            config::HomebrewTrack::Request => prompt_user_for_track(&info.name),
            other => other,
        }
    });

    let toml_content = generate_cask_recipe_toml(&info, effective_track, force_quarantine_strip);
    let sub_dir = if is_font { "font" } else { "cask" };
    let cask_dir = paths::recipes_dir().join("homebrew").join(sub_dir);
    let _ = std::fs::create_dir_all(&cask_dir);
    let recipe_path = cask_dir.join(format!("{}.toml", info.token));

    if let Err(e) = std::fs::write(&recipe_path, &toml_content) {
        eprintln!("\x1b[31mFailed to save generated recipe: {}\x1b[0m", e);
        return None;
    }

    if verbose {
        println!(
            "  \x1b[32m✓\x1b[0m Generated recipe: {} [track: {}]",
            recipe_path.display(),
            effective_track.as_str()
        );
    }

    match toml::from_str::<recipe::Recipe>(&toml_content) {
        Ok(mut rec) => {
            rec.recipe_path = Some(recipe_path);
            Some(rec)
        }
        Err(e) => {
            eprintln!("\x1b[31mFailed to parse generated recipe: {}\x1b[0m", e);
            None
        }
    }
}

/// Resolves a single package query into a `Recipe` via local recipes, GitHub raw, or Homebrew APIs,
/// enforcing `--app` / `--tool` disambiguation when a name exists as both.
fn resolve_single_query(
    query: &str,
    recipes: &[recipe::Recipe],
    verbose: bool,
    track_override: Option<config::HomebrewTrack>,
    type_filter: Option<PackageType>,
    force_quarantine_strip: bool,
) -> Option<recipe::Recipe> {
    let mut switching_track = false;
    let mut target_cask_token: Option<String> = None;

    let local_matches = recipe::find_matching_recipes(query, recipes, type_filter);
    if local_matches.len() > 1 {
        eprintln!("{}", format_disambiguation_error("install", query));
        return None;
    }

    if let Some(&r) = local_matches.first() {
        if r.is_tool() {
            warn_upstream_unsupported_on_tool(&r.name, track_override);
            return Some(r.clone());
        }

        let track_mismatch = match track_override {
            Some(req_track) => !r.matches_homebrew_track(req_track),
            None => false,
        };

        if track_mismatch {
            switching_track = true;
            let token = r
                .recipe_path
                .as_ref()
                .and_then(|p| p.file_stem().and_then(|s| s.to_str()))
                .map(|s| s.to_string())
                .or_else(|| r.aliases.first().cloned())
                .unwrap_or_else(|| query.to_string());
            target_cask_token = Some(token);

            if verbose {
                let track_name = match track_override {
                    Some(config::HomebrewTrack::Upstream) => "upstream",
                    Some(config::HomebrewTrack::Default) => "verified",
                    _ => "default",
                };
                println!(
                    "\x1b[1;34m==>\x1b[0m Switching Homebrew track for '{}' to '{}'...",
                    r.name, track_name
                );
            }
        } else {
            return Some(r.clone());
        }
    }

    if verbose && !switching_track {
        println!(
            "\x1b[1;34m==>\x1b[0m '{}' not found locally. Searching upstream catalogs...",
            query
        );
    }

    // 1. Check native GitHub raw (skip if switching track for known Homebrew cask)
    if !switching_track {
        match network::fetch_raw_github_recipes(query, type_filter) {
            Ok(hits) if hits.len() > 1 => {
                eprintln!("{}", format_disambiguation_error("install", query));
                return None;
            }
            Ok(hits) if hits.len() == 1 => {
                let (pkg_type, raw_toml) = &hits[0];
                match toml::from_str::<recipe::Recipe>(raw_toml) {
                    Ok(mut rec) => {
                        if rec.is_tool() {
                            warn_upstream_unsupported_on_tool(&rec.name, track_override);
                        }
                        let sub = match pkg_type {
                            PackageType::App => "app",
                            PackageType::Tool => "tool",
                            PackageType::Font => "font",
                        };
                        let dest_dir = paths::recipes_dir().join("rpm").join(sub);
                        let _ = std::fs::create_dir_all(&dest_dir);
                        let target_path = dest_dir.join(format!("{}.toml", query.to_lowercase()));
                        if let Err(e) = std::fs::write(&target_path, raw_toml) {
                            eprintln!("\x1b[31mFailed to save recipe: {}\x1b[0m", e);
                            return None;
                        }
                        rec.recipe_path = Some(target_path);
                        if verbose {
                            println!("  \x1b[32m✓\x1b[0m Fetched native recipe: {}", rec.name);
                        }
                        return Some(rec);
                    }
                    Err(e) => {
                        eprintln!("\x1b[31mFailed to parse remote recipe: {}\x1b[0m", e);
                        return None;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                if verbose {
                    eprintln!("    \x1b[90m(Native upstream check: {})\x1b[0m", e);
                }
            }
        }
    }

    // 2. Check Homebrew Cask & Formula APIs according to `type_filter`
    let lookup_token = target_cask_token.as_deref().unwrap_or(query);
    let check_cask = type_filter.map_or(true, |t| t == PackageType::App || t == PackageType::Font);
    let check_formula = !switching_track && type_filter.map_or(true, |t| t == PackageType::Tool);

    let cask_res = if check_cask {
        match network::try_fetch_homebrew_cask_info(lookup_token) {
            Ok(Some(info)) => match type_filter {
                Some(PackageType::App) if info.is_font_cask() => None,
                Some(PackageType::Font) if !info.is_font_cask() => None,
                _ => Some(info),
            },
            Ok(None) => None,
            Err(e) => {
                if verbose {
                    eprintln!("    \x1b[90m(Homebrew Cask API: {})\x1b[0m", e);
                }
                None
            }
        }
    } else {
        None
    };

    let formula_res = if check_formula {
        match formula::try_fetch_homebrew_formula(lookup_token) {
            Ok(opt) => opt,
            Err(e) => {
                if verbose {
                    eprintln!("    \x1b[90m(Homebrew Formula API: {})\x1b[0m", e);
                }
                None
            }
        }
    } else {
        None
    };

    match (cask_res, formula_res) {
        (Some(_), Some(_)) => {
            eprintln!("{}", format_disambiguation_error("install", query));
            None
        }
        (Some(info), None) => {
            finalize_cask_resolution(info, verbose, track_override, force_quarantine_strip)
        }
        (None, Some(mut rec)) => {
            warn_upstream_unsupported_on_tool(&rec.name, track_override);
            if force_quarantine_strip {
                rec.quarantine_strip = true;
            }
            if verbose {
                println!(
                    "\x1b[1;34m==>\x1b[0m Found '{}' in Homebrew Formula catalog.",
                    rec.name
                );
            }
            match formula::save_formula_recipe(&rec) {
                Ok(path) => {
                    rec.recipe_path = Some(path);
                    Some(rec)
                }
                Err(e) => {
                    eprintln!("\x1b[31mFailed to save formula recipe: {}\x1b[0m", e);
                    None
                }
            }
        }
        (None, None) => {
            let kind_str = match type_filter {
                Some(PackageType::App) => "apps / Homebrew casks",
                Some(PackageType::Tool) => "tools / Homebrew formulae",
                Some(PackageType::Font) => "fonts / Homebrew font casks",
                None => "rpm recipes or Homebrew casks/formulae",
            };
            eprintln!(
                "\x1b[31mError:\x1b[0m Package '{}' not found in {}.",
                query, kind_str
            );
            None
        }
    }
}

/// Checks whether two recipes in the same install batch declare conflicts against each other.
fn recipes_conflict_with_each_other(a: &recipe::Recipe, b: &recipe::Recipe) -> bool {
    let matches_recipe = |r: &recipe::Recipe, tok: &str| {
        r.name.eq_ignore_ascii_case(tok)
            || (!r.bundle_name.is_empty()
                && (r.bundle_name.eq_ignore_ascii_case(tok)
                    || r.bundle_name
                        .trim_end_matches(".app")
                        .eq_ignore_ascii_case(tok)))
            || r.suite_dir
                .as_ref()
                .map(|s| !s.is_empty() && s.eq_ignore_ascii_case(tok))
                .unwrap_or(false)
            || r.extra_bundles.iter().any(|b| {
                b.eq_ignore_ascii_case(tok)
                    || b.trim_end_matches(".app").eq_ignore_ascii_case(tok)
            })
            || r.aliases.iter().any(|al| al.eq_ignore_ascii_case(tok))
    };

    a.conflicting_applications
        .iter()
        .any(|tok| matches_recipe(b, tok))
        || b.conflicting_applications
            .iter()
            .any(|tok| matches_recipe(a, tok))
}

/// `rpm install <package>...` — resolve one or more apps/tools (with transitive runtime deps),
/// download all in phase 1, then install all in phase 2.
fn cmd_install(
    queries: &[&str],
    verbose: bool,
    clean: bool,
    track_override: Option<config::HomebrewTrack>,
    type_filter: Option<PackageType>,
    force_quarantine_strip: bool,
    auto_cleanup: bool,
) -> i32 {
    let mut recipes = match recipe::load_recipes() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("\x1b[31mFailed to load recipes: {}\x1b[0m", e);
            return 1;
        }
    };

    let mut resolved_list: Vec<recipe::Recipe> = Vec::new();

    for &query in queries {
        let Some(rec) = resolve_single_query(
            query,
            &recipes,
            verbose,
            track_override,
            type_filter,
            force_quarantine_strip,
        ) else {
            return 1;
        };
        if let Ok(updated) = recipe::load_recipes() {
            recipes = updated;
        }
        if !resolved_list.iter().any(|existing| {
            existing.name.eq_ignore_ascii_case(&rec.name)
                && existing.package_type == rec.package_type
        }) {
            resolved_list.push(rec);
        }
    }

    // Check conflicts against installed packages and between packages in the same batch
    for (i, rec) in resolved_list.iter().enumerate() {
        if let Err(e) = installer::check_conflicting_apps(rec, &recipes) {
            eprintln!("\x1b[31mConflict error:\x1b[0m {}", e);
            return 1;
        }
        for other in resolved_list.iter().skip(i + 1) {
            if recipes_conflict_with_each_other(rec, other) {
                eprintln!(
                    "\x1b[31mConflict error:\x1b[0m Cannot install '{}' and '{}' together because they conflict with each other.",
                    rec.name, other.name
                );
                return 1;
            }
        }
    }

    let mut app_recipes: Vec<recipe::Recipe> = Vec::new();
    let mut font_recipes: Vec<recipe::Recipe> = Vec::new();
    let mut tool_roots: Vec<recipe::Recipe> = Vec::new();
    for rec in resolved_list {
        if rec.is_tool() {
            tool_roots.push(rec);
        } else if rec.is_font() {
            font_recipes.push(rec);
        } else {
            app_recipes.push(rec);
        }
    }

    let mut batch: Vec<installer::BatchInstallTask> = Vec::new();
    let mut installed_app_names: Vec<String> = Vec::new();

    // 1. Prepare App tasks
    for recipe in app_recipes {
        let alias = recipe
            .aliases
            .first()
            .map(|s| s.as_str())
            .unwrap_or(&recipe.name);
        let target_paths = recipe.install_target_paths();
        let is_managed = cache::was_managed(&recipe.name);

        if let Err(err) = installer::check_unmanaged_app_targets(
            &recipe.name,
            alias,
            &target_paths,
            &[
                &recipe.bundle_name,
                recipe.suite_dir.as_deref().unwrap_or(""),
            ],
        ) {
            eprintln!("\x1b[31mError:\x1b[0m {}", err);
            return 1;
        }

        if verbose {
            println!(
                "\x1b[1;34m==>\x1b[0m Resolving package \x1b[1m{}\x1b[0m...",
                recipe.name
            );
        }

        let (remote_version, download_url, resolved_sha) = match network::resolve_recipe_info(&recipe) {
            Ok(t) => t,
            Err(e) => {
                eprintln!(
                    "\x1b[31mFailed to resolve release for {}: {}\x1b[0m",
                    recipe.name, e
                );
                return 1;
            }
        };

        let local_version =
            local::get_recipe_local_version(&recipe).unwrap_or_else(|| "Not Installed".to_string());

        let comparison = version::compare(&local_version, &remote_version);
        if comparison == VersionComparison::UpToDate && is_managed && !clean {
            println!(
                "\x1b[1;34m==>\x1b[0m {} [{}] {} is already installed and current.",
                recipe.name,
                local_version,
                recipe.origin().colored_badge()
            );
            continue;
        } else if comparison == VersionComparison::AheadOfUpstream && !clean {
            println!(
                "\x1b[33mNotice:\x1b[0m {} local version [{}] is newer than upstream [{}].",
                recipe.name, local_version, remote_version
            );
        }

        installed_app_names.push(recipe.name.clone());
        batch.push(installer::BatchInstallTask {
            name: recipe.name.clone(),
            package_type: PackageType::App,
            bundle_name: recipe.bundle_name.clone(),
            suite_dir: recipe.suite_dir.clone(),
            extra_bundles: recipe.extra_bundles.clone(),
            local_version: None,
            remote_version,
            download_url,
            expected_sha256: recipe.sha256.clone().or(resolved_sha),
            quarantine_strip: recipe.quarantine_strip || force_quarantine_strip,
            origin_badge: format!(" {}", recipe.origin().colored_badge()),
            recipe: Some(recipe),
            ..Default::default()
        });
    }

    // 1b. Prepare Font tasks
    for recipe in font_recipes {
        let alias = recipe
            .aliases
            .first()
            .map(|s| s.as_str())
            .unwrap_or(&recipe.name);
        if let Err(err) =
            installer::check_unmanaged_font_targets(&recipe.name, alias, &recipe.font_files)
        {
            eprintln!("\x1b[31mError:\x1b[0m {}", err);
            return 1;
        }
        let is_managed = cache::was_managed_by_type(&recipe.name, PackageType::Font);
        if verbose {
            println!(
                "\x1b[1;34m==>\x1b[0m Resolving font \x1b[1m{}\x1b[0m...",
                recipe.name
            );
        }
        let (remote_version, download_url, resolved_sha) = match network::resolve_recipe_info(&recipe) {
            Ok(t) => t,
            Err(e) => {
                eprintln!(
                    "\x1b[31mFailed to resolve release for {}: {}\x1b[0m",
                    recipe.name, e
                );
                return 1;
            }
        };
        let local_version =
            local::get_recipe_local_version(&recipe).unwrap_or_else(|| "Not Installed".to_string());
        let comparison = version::compare(&local_version, &remote_version);
        if comparison == VersionComparison::UpToDate && is_managed && !clean {
            println!(
                "\x1b[1;34m==>\x1b[0m {} [{}] {} is already installed and current.",
                recipe.name,
                local_version,
                recipe.origin().colored_badge()
            );
            continue;
        } else if comparison == VersionComparison::AheadOfUpstream && !clean {
            println!(
                "\x1b[33mNotice:\x1b[0m {} local version [{}] is newer than upstream [{}].",
                recipe.name, local_version, remote_version
            );
        }

        batch.push(installer::BatchInstallTask {
            name: recipe.name.clone(),
            package_type: PackageType::Font,
            font_files: recipe.font_files.clone(),
            local_version: None,
            remote_version,
            download_url,
            expected_sha256: recipe.sha256.clone().or(resolved_sha),
            quarantine_strip: recipe.quarantine_strip || force_quarantine_strip,
            origin_badge: format!(" {}", recipe.origin().colored_badge()),
            recipe: Some(recipe),
            ..Default::default()
        });
    }

    // 2. Prepare Tool tasks + transitive runtime dependencies
    let mut tool_post_notices: Vec<(String, Option<String>, bool)> = Vec::new();
    let mut installed_tool_names: Vec<String> = Vec::new();
    if !tool_roots.is_empty() {
        let macos_major = formula::detect_host_macos_major();
        let arch = network::detect_mac_architecture();

        // Refresh root tool recipes from upstream to ensure latest bottle metadata
        let mut live_roots: Vec<recipe::Recipe> = Vec::with_capacity(tool_roots.len());
        for root in tool_roots {
            if let recipe::SourceConfig::HomebrewFormula { ref formula } = root.source {
                match formula::fetch_homebrew_formula(formula) {
                    Ok(mut live) => {
                        if let Ok(p) = formula::save_formula_recipe(&live) {
                            live.recipe_path = Some(p);
                        }
                        live_roots.push(live);
                    }
                    Err(e) => {
                        if verbose {
                            eprintln!("    \x1b[90m(Using cached formula {}: {})\x1b[0m", root.name, e);
                        }
                        live_roots.push(root);
                    }
                }
            } else {
                live_roots.push(root);
            }
        }

        let graph = match formula::resolve_dependency_graph(
            &live_roots,
            macos_major,
            arch,
            |dep_name| {
                if let Some(local_r) =
                    recipe::find_recipe_by_type(dep_name, &recipes, PackageType::Tool)
                {
                    if let Ok(mut live) = formula::fetch_homebrew_formula(&local_r.name) {
                        if let Ok(p) = formula::save_formula_recipe(&live) {
                            live.recipe_path = Some(p);
                        }
                        return Ok(live);
                    }
                    return Ok(local_r.clone());
                }
                let mut fetched = formula::fetch_homebrew_formula(dep_name)?;
                if let Ok(p) = formula::save_formula_recipe(&fetched) {
                    fetched.recipe_path = Some(p);
                }
                Ok(fetched)
            },
        ) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("\x1b[31mError:\x1b[0m {}", e);
                return 1;
            }
        };

        if let Ok(updated) = recipe::load_recipes() {
            recipes = updated;
        }
        let mut current_cache = match cache::load_cache_or_empty() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("\x1b[31mFailed to load cache: {}\x1b[0m", e);
                return 1;
            }
        };

        for node in &graph {
            if let Err(e) = installer::check_conflicting_apps(&node.recipe, &recipes) {
                eprintln!("\x1b[31mConflict error:\x1b[0m {}", e);
                return 1;
            }
        }

        let mut cache_dirty = false;
        for node in graph {
            let local_version = local::get_recipe_local_version(&node.recipe)
                .unwrap_or_else(|| "Not Installed".to_string());
            let is_managed = cache::was_managed_by_type(&node.recipe.name, PackageType::Tool);
            let comparison = version::compare(&local_version, &node.pkg_version);

            if comparison == VersionComparison::UpToDate && is_managed && !clean {
                for parent in &node.required_by {
                    tool_installer::record_dependency_edge(
                        &mut current_cache,
                        &node.recipe.name,
                        parent,
                    );
                    cache_dirty = true;
                }
                if node.requested {
                    if tool_installer::promote_dependency(&mut current_cache, &node.recipe.name) {
                        cache_dirty = true;
                        println!(
                            "\x1b[1;34m==>\x1b[0m {} [{}] {} promoted from dependency to user-installed.",
                            node.recipe.name,
                            local_version,
                            node.recipe.origin().colored_badge()
                        );
                    } else {
                        println!(
                            "\x1b[1;34m==>\x1b[0m {} [{}] {} is already installed and current.",
                            node.recipe.name,
                            local_version,
                            node.recipe.origin().colored_badge()
                        );
                    }
                }
                continue;
            }

            if node.requested {
                installed_tool_names.push(node.recipe.name.clone());
                if let Some(ref meta) = node.recipe.homebrew_formula {
                    let missing_post_steps =
                        meta.post_install_defined && meta.post_install_steps.is_empty();
                    if meta.caveats.is_some() || missing_post_steps {
                        tool_post_notices.push((
                            node.recipe.name.clone(),
                            meta.caveats.clone(),
                            missing_post_steps,
                        ));
                    }
                }
            }

            let mut tool_rec = node.recipe;
            if force_quarantine_strip {
                tool_rec.quarantine_strip = true;
            }
            let q_strip = tool_rec.quarantine_strip;
            batch.push(installer::BatchInstallTask {
                name: tool_rec.name.clone(),
                package_type: PackageType::Tool,
                bundle_name: String::new(),
                suite_dir: None,
                extra_bundles: Vec::new(),
                font_files: Vec::new(),
                local_version: None,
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
                is_requested: node.requested,
                required_by: node.required_by,
                patch_binary_prefixes: false,
            });
        }

        if cache_dirty {
            if let Err(e) = cache::save_cache(&current_cache) {
                eprintln!("\x1b[31mFailed to update cache: {}\x1b[0m", e);
                return 1;
            }
        }
    }

    if batch.is_empty() {
        return 0;
    }

    match installer::execute_batch_pipeline(&batch, false, verbose, clean) {
        Ok(_) => {
            for (pkg_name, caveats_opt, missing_post_steps) in tool_post_notices {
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
            if !installed_tool_names.is_empty() || !installed_app_names.is_empty() {
                if let Ok(updated_cache) = cache::load_cache_or_empty() {
                    let mut exposed_execs: Vec<String> = Vec::new();
                    for name in &installed_tool_names {
                        if let Some(entry) = updated_cache.find_by_type(name, PackageType::Tool) {
                            exposed_execs.extend(entry.installed_files.iter().cloned());
                        }
                    }
                    for name in &installed_app_names {
                        if let Some(entry) = updated_cache.find_by_type(name, PackageType::App) {
                            exposed_execs.extend(entry.installed_files.iter().cloned());
                        }
                    }
                    let path_env = std::env::var("PATH").unwrap_or_default();
                    if let Some(hint) = format_tool_path_hint(
                        paths::is_dev_mode(),
                        &paths::tool_prefix(),
                        &exposed_execs,
                        &path_env,
                    ) {
                        println!("\n{}", hint);
                    }
                }
            }
            if auto_cleanup {
                if let Err(e) = installer::auto_cleanup_staging(verbose) {
                    eprintln!("\x1b[33mWarning:\x1b[0m auto-cleanup failed: {}", e);
                }
            }
            0
        }
        Err(e) => {
            eprintln!("\x1b[31minstall failed:\x1b[0m {}", e);
            1
        }
    }
}

/// `rpm cleanup [app]` — remove cached download archives from staging.
fn cmd_cleanup(app_query: Option<&str>, verbose: bool) -> i32 {
    match installer::cleanup_staging(app_query, verbose) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("\x1b[31mcleanup failed:\x1b[0m {}", e);
            1
        }
    }
}

/// `rpm uninstall [--app | --tool | --font] <package>` — safely remove a managed app, tool, or font.
fn cmd_uninstall(query: &str, type_filter: Option<PackageType>) -> i32 {
    let recipes = recipe::load_recipes().unwrap_or_default();
    let current_cache = cache::load_cache_or_empty().unwrap_or_else(|_| UpdateCache::new(vec![]));

    let find_managed_by_type = |pkg_type: PackageType| -> Option<String> {
        if !type_filter.map_or(true, |t| t == pkg_type) {
            return None;
        }
        recipe::find_recipe_by_type(query, &recipes, pkg_type)
            .map(|r| r.name.clone())
            .filter(|n| cache::was_managed_by_type(n, pkg_type))
            .or_else(|| {
                current_cache
                    .find_by_type(query, pkg_type)
                    .filter(|a| a.managed)
                    .map(|a| a.name.clone())
            })
    };

    let matches: Vec<(PackageType, String)> = [
        PackageType::App,
        PackageType::Tool,
        PackageType::Font,
    ]
    .into_iter()
    .filter_map(|t| find_managed_by_type(t).map(|name| (t, name)))
    .collect();

    if matches.len() > 1 {
        eprintln!("{}", format_disambiguation_error("uninstall", query));
        return 1;
    }

    match matches.into_iter().next() {
        Some((PackageType::Tool, tool_name)) => match tool_installer::uninstall_tool(&tool_name) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("\x1b[31muninstall failed:\x1b[0m {}", e);
                1
            }
        },
        Some((PackageType::Font, font_name)) => match installer::uninstall_font(&font_name) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("\x1b[31muninstall failed:\x1b[0m {}", e);
                1
            }
        },
        Some((PackageType::App, app_name)) => match installer::uninstall_app(&app_name) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("\x1b[31muninstall failed:\x1b[0m {}", e);
                1
            }
        },
        None => match type_filter {
            Some(PackageType::Tool) => match tool_installer::uninstall_tool(query) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("\x1b[31muninstall failed:\x1b[0m {}", e);
                    1
                }
            },
            Some(PackageType::Font) => match installer::uninstall_font(query) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("\x1b[31muninstall failed:\x1b[0m {}", e);
                    1
                }
            },
            _ => {
                let fallback_name = recipe::find_recipe(query, &recipes)
                    .map(|r| r.name.clone())
                    .unwrap_or_else(|| query.to_string());
                match installer::uninstall_app(&fallback_name) {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("\x1b[31muninstall failed:\x1b[0m {}", e);
                        1
                    }
                }
            }
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UpdateCard {
    lines: Vec<String>,
}

fn format_compact_update_card(
    name: &str,
    origin_badge: &str,
    local_ver: &str,
    remote_ver: &str,
    managed: bool,
) -> UpdateCard {
    let line1 = format!("• \x1b[1m{}\x1b[0m {}", name, origin_badge);
    let line2 = if managed {
        format!("  [\x1b[33m{}\x1b[0m] → [\x1b[32m{}\x1b[0m]", local_ver, remote_ver)
    } else {
        format!(
            "  [\x1b[33m{}\x1b[0m] → [\x1b[32m{}\x1b[0m] \x1b[33m(Unmanaged)\x1b[0m",
            local_ver, remote_ver
        )
    };
    UpdateCard {
        lines: vec![line1, line2],
    }
}

fn format_error_update_card(name: &str, origin_badge: &str, err: &str) -> UpdateCard {
    let line1 = format!("• \x1b[1m{}\x1b[0m {}", name, origin_badge);
    let line2 = format!("  \x1b[31mError: {}\x1b[0m", err);
    UpdateCard {
        lines: vec![line1, line2],
    }
}

fn format_update_columns(cards: &[UpdateCard], term_width: usize) -> Vec<String> {
    const MARGIN: usize = 2;
    const COL_GAP: usize = 4;

    if cards.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let max_left = cards
        .iter()
        .step_by(2)
        .flat_map(|c| &c.lines)
        .map(|l| progress::visible_width(l))
        .max()
        .unwrap_or(0);
    let max_right = cards
        .iter()
        .skip(1)
        .step_by(2)
        .flat_map(|c| &c.lines)
        .map(|l| progress::visible_width(l))
        .max()
        .unwrap_or(0);

    let two_cols = cards.len() >= 2 && MARGIN + max_left + COL_GAP + max_right <= term_width;

    if two_cols {
        let chunks: Vec<&[UpdateCard]> = cards.chunks(2).collect();
        let total_rows = chunks.len();
        for (row_idx, pair) in chunks.into_iter().enumerate() {
            let left = &pair[0];
            let right = pair.get(1);
            let row_h = left.lines.len().max(right.map_or(0, |r| r.lines.len()));
            for i in 0..row_h {
                let l_str = left.lines.get(i).map(String::as_str).unwrap_or("");
                if let Some(r_str) = right.and_then(|r| r.lines.get(i)) {
                    let pad = max_left.saturating_sub(progress::visible_width(l_str)) + COL_GAP;
                    out.push(format!("  {}{}{}", l_str, " ".repeat(pad), r_str));
                } else {
                    out.push(format!("  {}", l_str));
                }
            }
            if row_idx + 1 < total_rows {
                out.push(String::new());
            }
        }
    } else {
        let total_cards = cards.len();
        for (idx, card) in cards.iter().enumerate() {
            for line in &card.lines {
                out.push(format!("  {}", line));
            }
            if idx + 1 < total_cards {
                out.push(String::new());
            }
        }
    }

    out
}

/// `rpm update` — check remotes, compare versions with >, and write `local/cache.toml`.
fn cmd_update(verbose: bool) -> i32 {
    if verbose {
        let arch = network::detect_mac_architecture();
        println!(
            "\x1b[1;34m==>\x1b[0m \x1b[1mDetected System Architecture:\x1b[0m \x1b[1;32m{}\x1b[0m",
            arch
        );
    }

    let recipes = match recipe::load_recipes() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("\x1b[31mFailed to load recipes: {}\x1b[0m", e);
            return 1;
        }
    };

    let installed_recipes: Vec<(&recipe::Recipe, String)> = recipes
        .iter()
        .filter_map(|r| local::get_recipe_local_version(r).map(|ver| (r, ver)))
        .collect();

    if installed_recipes.is_empty() {
        println!("\x1b[1;34m==>\x1b[0m No installed packages found to check.");
        println!(
            "    Run \x1b[1m{} install <app>\x1b[0m to install a package.",
            paths::runner_cmd()
        );
        return 0;
    }

    println!(
        "\x1b[1;34m==>\x1b[0m \x1b[1mChecking {} installed package(s)...\x1b[0m",
        installed_recipes.len()
    );

    let previous_cache = cache::load_cache_or_empty().ok();
    let mut cached_apps: Vec<CachedApp> = Vec::new();
    let mut had_errors = false;
    let total = installed_recipes.len();
    let mut up_to_date_count: usize = 0;
    let mut unmanaged_update_count: usize = 0;
    let mut default_cards: Vec<UpdateCard> = Vec::new();
    let mut update_progress = progress::UpdateProgress::new(total);

    for (idx, (recipe, local_version)) in installed_recipes.into_iter().enumerate() {
        let is_last = idx + 1 == total;
        let branch = if is_last { "└─" } else { "├─" };
        let detail_indent = if is_last {
            "     "
        } else {
            "  \x1b[38;2;90;90;90m│\x1b[0m  "
        };

        if !verbose {
            update_progress.set_current(idx, &recipe.name);
        }

        let prev_entry = previous_cache
            .as_ref()
            .and_then(|c| c.find_by_type(&recipe.name, recipe.package_type));
        let managed = prev_entry.map(|e| e.managed).unwrap_or(false);
        let origin_badge = recipe.origin().colored_badge();

        match network::resolve_recipe_info(recipe) {
            Ok((remote_version, download_url, sha256)) => {
                // If local_version was read without -X (e.g. "156.0.1"), but this app is managed
                // and remote_version has a revision suffix matching base local_version (e.g. "156.0.1-1"):
                let effective_local = if !recipe.is_tool()
                    && !recipe.is_font()
                    && managed
                    && (remote_version.starts_with(&format!("{}-", local_version))
                        || remote_version.starts_with(&format!("{}_", local_version)))
                {
                    local::set_path_rpm_version(&recipe.primary_install_path(), &remote_version);
                    remote_version.clone()
                } else {
                    local_version.clone()
                };

                let comparison = version::compare(&effective_local, &remote_version);
                let update_available = match comparison {
                    VersionComparison::UpdateAvailable => managed,
                    _ => false,
                };

                if verbose {
                    println!(
                        "  \x1b[38;2;90;90;90m{}\x1b[0m \x1b[1m{}\x1b[0m {}",
                        branch, recipe.name, origin_badge
                    );

                    match comparison {
                        VersionComparison::UpdateAvailable => {
                            if !managed {
                                println!(
                                    "{}⚠️  Local: [\x1b[33m{}\x1b[0m] → Upstream: [\x1b[32m{}\x1b[0m] (Unmanaged: installed outside rpm)",
                                    detail_indent, effective_local, remote_version
                                );
                                println!(
                                    "{}   \x1b[90mSkipping updates. To manage with rpm, uninstall it from /Applications and run '{} install {}'.\x1b[0m",
                                    detail_indent,
                                    paths::runner_cmd(),
                                    recipe
                                        .aliases
                                        .first()
                                        .unwrap_or(&recipe.name.to_lowercase())
                                );
                            } else {
                                println!(
                                    "{}🚀 Local: [\x1b[33m{}\x1b[0m] → Upstream: [\x1b[32m{}\x1b[0m] (Update available) [managed]",
                                    detail_indent, effective_local, remote_version
                                );
                            }
                        }
                        VersionComparison::UpToDate => {
                            println!(
                                "{}✨ Local: [\x1b[32m{}\x1b[0m] == Upstream: [\x1b[32m{}\x1b[0m]{}",
                                detail_indent,
                                effective_local,
                                remote_version,
                                if managed {
                                    " [managed]"
                                } else {
                                    " [unmanaged]"
                                }
                            );
                        }
                        VersionComparison::AheadOfUpstream => {
                            println!(
                                "{}💎 Local: [\x1b[35m{}\x1b[0m] > Upstream: [\x1b[36m{}\x1b[0m] (Ahead of upstream / Dev build){}",
                                detail_indent,
                                effective_local,
                                remote_version,
                                if managed {
                                    " [managed]"
                                } else {
                                    " [unmanaged]"
                                }
                            );
                        }
                        VersionComparison::NotInstalled => {}
                    }

                    println!("{}🔗 \x1b[90m{}\x1b[0m", detail_indent, download_url);
                    if let Some(ref expected_hash) = sha256 {
                        println!(
                            "{}🔒 Expected SHA-256: \x1b[90m{}\x1b[0m",
                            detail_indent, expected_hash
                        );
                    }
                } else {
                    match comparison {
                        VersionComparison::UpdateAvailable => {
                            if !managed {
                                unmanaged_update_count += 1;
                            }
                            default_cards.push(format_compact_update_card(
                                &recipe.name,
                                &origin_badge,
                                &effective_local,
                                &remote_version,
                                managed,
                            ));
                        }
                        VersionComparison::UpToDate | VersionComparison::AheadOfUpstream => {
                            up_to_date_count += 1;
                        }
                        VersionComparison::NotInstalled => {}
                    }
                }

                cached_apps.push(build_updated_cache_entry(
                    recipe,
                    effective_local,
                    remote_version,
                    download_url,
                    update_available,
                    managed,
                    sha256,
                    prev_entry,
                ));
            }
            Err(e) => {
                if verbose {
                    println!(
                        "  \x1b[38;2;90;90;90m{}\x1b[0m \x1b[1m{}\x1b[0m {}",
                        branch, recipe.name, origin_badge
                    );
                    println!("{}\x1b[31mError ({})\x1b[0m", detail_indent, e);
                } else {
                    default_cards.push(format_error_update_card(&recipe.name, &origin_badge, &e));
                }
                if let Some(prev) = prev_entry {
                    cached_apps.push(prev.clone());
                }
                had_errors = true;
            }
        }
    }

    if !verbose {
        update_progress.clear();
        if !default_cards.is_empty() {
            println!();
            for line in format_update_columns(&default_cards, progress::get_terminal_width()) {
                println!("{}", line);
            }
        }
    }

    // Preserve any legacy managed entries from cache that are still installed on disk
    if let Some(previous) = previous_cache {
        let tool_prefix = paths::tool_prefix_abs();
        for app in previous.apps {
            let still_present = match app.package_type {
                PackageType::App => {
                    local::get_local_version(&app.name).is_some()
                        || std::path::Path::new("/Applications")
                            .join(&app.name)
                            .exists()
                        || recipe::find_recipe_by_type(&app.name, &recipes, PackageType::App)
                            .and_then(local::get_recipe_local_version)
                            .is_some()
                }
                PackageType::Tool => {
                    app.install_root
                        .as_ref()
                        .map(|r| tool_prefix.join(r).exists())
                        .unwrap_or(false)
                        || app
                            .installed_files
                            .iter()
                            .any(|f| std::fs::symlink_metadata(tool_prefix.join(f)).is_ok())
                }
                PackageType::Font => {
                    let fonts_dir = paths::fonts_dir();
                    app.installed_files
                        .iter()
                        .any(|f| std::fs::symlink_metadata(fonts_dir.join(f)).is_ok())
                }
            };
            if app.managed
                && still_present
                && !cached_apps.iter().any(|a| {
                    a.name.eq_ignore_ascii_case(&app.name) && a.package_type == app.package_type
                })
            {
                cached_apps.push(app);
            }
        }
    }

    let update_cache = UpdateCache::new(cached_apps);
    let pending = cache::pending_upgrades(&update_cache).len();
    let managed_count = cache::managed_apps(&update_cache).len();

    if let Err(e) = cache::save_cache(&update_cache) {
        eprintln!("\n\x1b[31mFailed to write cache: {}\x1b[0m", e);
        return 1;
    }

    if verbose {
        println!(
            "\n\x1b[1;34m==>\x1b[0m Wrote update cache → \x1b[1m{}\x1b[0m",
            cache::cache_file_path().display()
        );
        println!(
            "\x1b[1;34m==>\x1b[0m Managed installs: \x1b[1m{}\x1b[0m",
            managed_count
        );
    } else if !default_cards.is_empty() {
        println!();
    }

    if pending == 0 {
        if !verbose && unmanaged_update_count > 0 {
            println!(
                "\x1b[1;34m==>\x1b[0m All managed packages are up to date ({} unmanaged update(s) skipped).",
                unmanaged_update_count
            );
        } else {
            println!(
                "\x1b[1;34m==>\x1b[0m All {} installed package(s) are up to date.",
                total
            );
        }
    } else if !verbose && up_to_date_count > 0 {
        println!(
            "\x1b[1;34m==>\x1b[0m {} update(s) available ({} up to date). Run \x1b[1m{} upgrade\x1b[0m when ready.",
            pending,
            up_to_date_count,
            paths::runner_cmd()
        );
    } else {
        println!(
            "\x1b[1;34m==>\x1b[0m {} update(s) available. Run \x1b[1m{} upgrade\x1b[0m when ready.",
            pending,
            paths::runner_cmd()
        );
    }

    self_update::maybe_print_update_banner(verbose);

    if had_errors { 1 } else { 0 }
}

/// Formats a helpful notice when newly installed CLI tools live outside `$PATH`
/// (always in Dev Mode under `./local/`, or in Installed Mode if `/opt/rpm/bin`/`sbin` is missing from `$PATH`).
fn format_tool_path_hint(
    is_dev: bool,
    prefix: &std::path::Path,
    exposed_files: &[String],
    current_path_env: &str,
) -> Option<String> {
    let execs: Vec<&str> = exposed_files
        .iter()
        .map(String::as_str)
        .filter(|rel| rel.starts_with("bin/") || rel.starts_with("sbin/"))
        .collect();

    if execs.is_empty() {
        return None;
    }

    let prefix_display = if prefix == std::path::Path::new("local") {
        "./local".to_string()
    } else {
        prefix.display().to_string()
    };

    if is_dev {
        let examples: Vec<String> = execs
            .iter()
            .take(5)
            .map(|rel| format!("{}/{}", prefix_display, rel))
            .collect();
        let more = if execs.len() > 5 {
            format!(" (+{} more)", execs.len() - 5)
        } else {
            String::new()
        };
        return Some(format!(
            "\x1b[33mNotice:\x1b[0m Installed via dev mode under {} (not in $PATH).\n    \
             Run directly with: {}{}",
            prefix_display,
            examples.join(", "),
            more
        ));
    }

    let mut missing_dirs: Vec<String> = Vec::new();
    let path_entries: Vec<&str> = current_path_env.split(':').collect();
    for sub in ["bin", "sbin"] {
        if execs.iter().any(|rel| rel.starts_with(&format!("{}/", sub))) {
            let dir = prefix.join(sub).to_string_lossy().to_string();
            if !path_entries.iter().any(|p| *p == dir) {
                missing_dirs.push(dir);
            }
        }
    }

    if missing_dirs.is_empty() {
        None
    } else {
        Some(format!(
            "\x1b[33mNotice:\x1b[0m {} is not in your current $PATH.\n    \
             Open a new terminal window (or run: export PATH=\"{}:$PATH\") to invoke directly.",
            missing_dirs.join(" and "),
            missing_dirs.join(":")
        ))
    }
}

/// Constructs a refreshed `CachedApp` while preserving tool-specific metadata from `prev`.
#[allow(clippy::too_many_arguments)]
fn build_updated_cache_entry(
    recipe: &recipe::Recipe,
    local_version: String,
    remote_version: String,
    download_url: String,
    update_available: bool,
    managed: bool,
    sha256: Option<String>,
    prev: Option<&CachedApp>,
) -> CachedApp {
    CachedApp {
        name: recipe.name.clone(),
        package_type: recipe.package_type,
        local_version,
        remote_version,
        download_url,
        update_available,
        managed,
        sha256,
        installed_files: prev.map(|p| p.installed_files.clone()).unwrap_or_default(),
        install_root: prev.and_then(|p| p.install_root.clone()),
        installed_on_request: prev.map(|p| p.installed_on_request).unwrap_or(true),
        required_by: prev.map(|p| p.required_by.clone()).unwrap_or_default(),
        is_library_dep: prev.map(|p| p.is_library_dep).unwrap_or(false),
        keg_only: prev
            .map(|p| p.keg_only)
            .unwrap_or_else(|| recipe.is_keg_only()),
        bottle_rebuild: prev.map(|p| p.bottle_rebuild).unwrap_or(0),
        config_files: prev.map(|p| p.config_files.clone()).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_package_type_flag() {
        let mk = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_package_type_flag(&mk(&["rpm", "install", "jq"])), Ok(None));
        assert_eq!(
            parse_package_type_flag(&mk(&["rpm", "install", "--tool", "emacs"])),
            Ok(Some(PackageType::Tool))
        );
        assert_eq!(
            parse_package_type_flag(&mk(&["rpm", "install", "--formula", "emacs"])),
            Ok(Some(PackageType::Tool))
        );
        assert_eq!(
            parse_package_type_flag(&mk(&["rpm", "install", "--app", "emacs"])),
            Ok(Some(PackageType::App))
        );
        assert_eq!(
            parse_package_type_flag(&mk(&["rpm", "install", "--cask", "emacs"])),
            Ok(Some(PackageType::App))
        );
        assert_eq!(
            parse_package_type_flag(&mk(&["rpm", "install", "--font", "font-0xproto-nerd-font"])),
            Ok(Some(PackageType::Font))
        );
        assert!(parse_package_type_flag(&mk(&["rpm", "install", "--app", "--tool", "emacs"])).is_err());
        assert!(parse_package_type_flag(&mk(&["rpm", "install", "--font", "--tool", "foo"])).is_err());
    }

    #[test]
    fn test_build_updated_cache_entry_preserves_tool_metadata() {
        let tool_recipe: recipe::Recipe = toml::from_str(
            r#"
name = "oniguruma"
package_type = "tool"
origin = "homebrew"
track = "verified"

[source]
type = "homebrew_formula"
formula = "oniguruma"

[livecheck]
strategy = "homebrew_formula"
formula = "oniguruma"
"#,
        )
        .unwrap();

        let prev = CachedApp {
            name: "oniguruma".to_string(),
            package_type: PackageType::Tool,
            local_version: "6.9.9".to_string(),
            remote_version: "6.9.9".to_string(),
            managed: true,
            installed_files: vec!["bin/foo".to_string()],
            install_root: Some("deps/oniguruma/6.9.9".to_string()),
            installed_on_request: false,
            required_by: vec!["jq".to_string()],
            is_library_dep: true,
            keg_only: false,
            bottle_rebuild: 1,
            ..Default::default()
        };

        let updated = build_updated_cache_entry(
            &tool_recipe,
            "6.9.9".to_string(),
            "6.9.10".to_string(),
            "https://ghcr.io/v2/homebrew/core/oniguruma/blobs/sha256:bb".to_string(),
            true,
            true,
            Some("bb".to_string()),
            Some(&prev),
        );

        assert_eq!(updated.package_type, PackageType::Tool);
        assert_eq!(updated.installed_files, vec!["bin/foo"]);
        assert_eq!(updated.install_root.as_deref(), Some("deps/oniguruma/6.9.9"));
        assert!(!updated.installed_on_request);
        assert_eq!(updated.required_by, vec!["jq"]);
        assert!(updated.is_library_dep);
        assert_eq!(updated.bottle_rebuild, 1);
    }

    #[test]
    fn test_resolve_single_query_disambiguates_same_name_app_and_tool() {
        let app_rec: recipe::Recipe = toml::from_str(
            r#"
name = "emacs"
package_type = "app"
bundle_name = "Emacs.app"
[source]
type = "homebrew_cask"
cask = "emacs"
[livecheck]
strategy = "homebrew_cask"
cask = "emacs"
"#,
        )
        .unwrap();
        let tool_rec: recipe::Recipe = toml::from_str(
            r#"
name = "emacs"
package_type = "tool"
[source]
type = "homebrew_formula"
formula = "emacs"
[livecheck]
strategy = "homebrew_formula"
formula = "emacs"
"#,
        )
        .unwrap();
        let recipes = vec![app_rec, tool_rec];

        // Ambiguous without flag -> None
        assert!(resolve_single_query("emacs", &recipes, false, None, None, false).is_none());

        // Explicit --app selects App
        let chosen_app =
            resolve_single_query("emacs", &recipes, false, None, Some(PackageType::App), false)
                .unwrap();
        assert_eq!(chosen_app.package_type, PackageType::App);

        // Explicit --tool selects Tool (even with --upstream override, falls back cleanly)
        let chosen_tool = resolve_single_query(
            "emacs",
            &recipes,
            false,
            Some(config::HomebrewTrack::Upstream),
            Some(PackageType::Tool),
            false,
        )
        .unwrap();
        assert_eq!(chosen_tool.package_type, PackageType::Tool);
    }

    #[test]
    fn test_parse_quarantine_flag_and_cask_default() {
        let mk = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(!parse_quarantine_flag(&mk(&["rpm", "install", "vlc"])));
        assert!(parse_quarantine_flag(&mk(&[
            "rpm",
            "install",
            "--no-quarantine",
            "vlc"
        ])));
        assert!(parse_quarantine_flag(&mk(&[
            "rpm",
            "upgrade",
            "--strip-quarantine"
        ])));

        let info = network::HomebrewCaskInfo {
            token: "vlc".to_string(),
            name: "VLC".to_string(),
            desc: None,
            homepage: None,
            version: "3.0.21".to_string(),
            bundle_name: "VLC.app".to_string(),
            suite_dir: None,
            extra_bundles: vec![],
            cli_binaries: vec![],
            font_files: vec![],
            download_url: "https://example.com/vlc.dmg".to_string(),
            sha256: Some("abc".to_string()),
            conflicts: vec![],
            disabled: false,
            disable_reason: None,
        };

        // Default for Homebrew cask is quarantine_strip = false
        let default_toml =
            generate_cask_recipe_toml(&info, config::HomebrewTrack::Default, false);
        let default_rec: recipe::Recipe = toml::from_str(&default_toml).unwrap();
        assert!(!default_rec.quarantine_strip);

        // Opt-in via --no-quarantine sets quarantine_strip = true
        let forced_toml =
            generate_cask_recipe_toml(&info, config::HomebrewTrack::Default, true);
        let forced_rec: recipe::Recipe = toml::from_str(&forced_toml).unwrap();
        assert!(forced_rec.quarantine_strip);
    }

    #[test]
    fn test_recipes_conflict_with_each_other() {
        let chromium: recipe::Recipe = toml::from_str(
            r#"
name = "Chromium"
aliases = ["chrome"]
bundle_name = "Chromium.app"
conflicting_applications = ["Chromium Snapshot"]

[source]
type = "github_release"
locator = "macchrome/macstable"

[livecheck]
strategy = "github_latest_release"
"#,
        )
        .unwrap();

        let snapshot: recipe::Recipe = toml::from_str(
            r#"
name = "Chromium Snapshot"
aliases = ["chromium-snapshot"]
bundle_name = "Chromium.app"

[source]
type = "chromium_snapshot"

[livecheck]
strategy = "chromium_dash"
"#,
        )
        .unwrap();

        let vlc: recipe::Recipe = toml::from_str(
            r#"
name = "VLC"
aliases = ["vlc"]
bundle_name = "VLC.app"

[source]
type = "homebrew_cask"
cask = "vlc"

[livecheck]
strategy = "homebrew_cask"
cask = "vlc"
"#,
        )
        .unwrap();

        assert!(recipes_conflict_with_each_other(&chromium, &snapshot));
        assert!(recipes_conflict_with_each_other(&snapshot, &chromium));
        assert!(!recipes_conflict_with_each_other(&chromium, &vlc));
    }

    #[test]
    fn test_format_tool_path_hint() {
        let local_pfx = std::path::Path::new("local");
        let files = vec![
            "bin/fastfetch".to_string(),
            "share/man/man1/fastfetch.1".to_string(),
        ];

        // Dev mode prints explicit notice and direct path
        let dev_hint = format_tool_path_hint(true, local_pfx, &files, "/usr/bin:/bin").unwrap();
        assert!(dev_hint.contains("Installed via dev mode"));
        assert!(dev_hint.contains("not in $PATH"));
        assert!(dev_hint.contains("./local/bin/fastfetch"));

        // Library/share-only tool with no bin/ or sbin/ returns None
        assert!(format_tool_path_hint(
            true,
            local_pfx,
            &["share/doc/readme.txt".to_string()],
            ""
        )
        .is_none());

        // Installed mode with /opt/rpm/bin in $PATH returns None
        let opt_pfx = std::path::Path::new("/opt/rpm");
        assert!(format_tool_path_hint(
            false,
            opt_pfx,
            &files,
            "/opt/rpm/bin:/opt/rpm/sbin:/usr/bin"
        )
        .is_none());

        // Installed mode missing /opt/rpm/sbin from $PATH returns notice for /opt/rpm/sbin
        let sbin_files = vec!["bin/mytool".to_string(), "sbin/mydaemon".to_string()];
        let sbin_hint =
            format_tool_path_hint(false, opt_pfx, &sbin_files, "/opt/rpm/bin:/usr/bin").unwrap();
        assert!(sbin_hint.contains("/opt/rpm/sbin"));
        assert!(!sbin_hint.contains("/opt/rpm/bin "));
    }

    #[test]
    fn test_generate_cask_recipe_toml_suite_and_multi_app() {
        let suite_info = network::HomebrewCaskInfo {
            token: "kicad".to_string(),
            name: "KiCad".to_string(),
            desc: Some("Electronics suite".to_string()),
            homepage: Some("https://kicad.org/".to_string()),
            version: "10.0.8".to_string(),
            bundle_name: String::new(),
            suite_dir: Some("KiCad".to_string()),
            extra_bundles: vec![],
            cli_binaries: vec![],
            font_files: vec![],
            download_url: "https://github.com/KiCad/kicad-source-mirror/releases/download/10.0.8/kicad.dmg".to_string(),
            sha256: Some("deadbeef".to_string()),
            conflicts: vec![],
            disabled: false,
            disable_reason: None,
        };

        for track in [
            config::HomebrewTrack::Default,
            config::HomebrewTrack::Upstream,
        ] {
            let generated = generate_cask_recipe_toml(&suite_info, track, false);
            assert!(generated.contains("suite_dir = \"KiCad\""));
            assert!(!generated.contains("bundle_name ="));
            let parsed: recipe::Recipe = toml::from_str(&generated).unwrap();
            assert!(parsed.is_suite());
            assert_eq!(parsed.suite_dir.as_deref(), Some("KiCad"));
            assert!(parsed.bundle_name.is_empty());
        }

        let multi_info = network::HomebrewCaskInfo {
            token: "multitool".to_string(),
            name: "MultiTool".to_string(),
            desc: None,
            homepage: None,
            version: "2.0.0".to_string(),
            bundle_name: "Main.app".to_string(),
            suite_dir: None,
            extra_bundles: vec!["Helper.app".to_string(), "Aux.app".to_string()],
            cli_binaries: vec![],
            font_files: vec![],
            download_url: "https://example.com/multi.dmg".to_string(),
            sha256: None,
            conflicts: vec![],
            disabled: false,
            disable_reason: None,
        };

        let multi_toml =
            generate_cask_recipe_toml(&multi_info, config::HomebrewTrack::Default, false);
        let multi_parsed: recipe::Recipe = toml::from_str(&multi_toml).unwrap();
        assert!(!multi_parsed.is_suite());
        assert_eq!(multi_parsed.bundle_name, "Main.app");
        assert_eq!(
            multi_parsed.extra_bundles,
            vec!["Helper.app", "Aux.app"]
        );
    }

    #[test]
    fn test_parse_migrate_scope_flags() {
        let mk = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_migrate_scope(&mk(&["rpm", "migrate"])),
            migrate::MigrateScope::Prompt
        );
        assert_eq!(
            parse_migrate_scope(&mk(&["rpm", "migrate", "--apps"])),
            migrate::MigrateScope::Apps
        );
        assert_eq!(
            parse_migrate_scope(&mk(&["rpm", "migrate", "--cask"])),
            migrate::MigrateScope::Apps
        );
        assert_eq!(
            parse_migrate_scope(&mk(&["rpm", "migrate", "--tools"])),
            migrate::MigrateScope::Tools
        );
        assert_eq!(
            parse_migrate_scope(&mk(&["rpm", "migrate", "--formulae"])),
            migrate::MigrateScope::Tools
        );
        assert_eq!(
            parse_migrate_scope(&mk(&["rpm", "migrate", "--apps", "--tools"])),
            migrate::MigrateScope::Both
        );
        assert_eq!(
            parse_migrate_scope(&mk(&["rpm", "migrate", "--fonts"])),
            migrate::MigrateScope::Fonts
        );
        assert_eq!(
            parse_migrate_scope(&mk(&["rpm", "migrate", "--all"])),
            migrate::MigrateScope::All
        );
    }

    #[test]
    fn test_generate_cask_recipe_toml_font_roundtrip() {
        let info = network::HomebrewCaskInfo {
            token: "font-0xproto-nerd-font".to_string(),
            name: "0xProto Nerd Font".to_string(),
            desc: Some("Developer targeted font".to_string()),
            homepage: Some("https://github.com/ryanoasis/nerd-fonts".to_string()),
            version: "3.5.1".to_string(),
            bundle_name: String::new(),
            suite_dir: None,
            extra_bundles: vec![],
            cli_binaries: vec![],
            font_files: vec![
                "0xProtoNerdFont-Regular.ttf".to_string(),
                "0xProtoNerdFont-Bold.ttf".to_string(),
            ],
            download_url: "https://github.com/ryanoasis/nerd-fonts/releases/download/v3.5.1/0xProto.tar.xz".to_string(),
            sha256: Some("deadbeef".to_string()),
            conflicts: vec![],
            disabled: false,
            disable_reason: None,
        };

        for track in [
            config::HomebrewTrack::Default,
            config::HomebrewTrack::Upstream,
        ] {
            let generated = generate_cask_recipe_toml(&info, track, false);
            assert!(generated.contains("package_type = \"font\""));
            assert!(!generated.contains("bundle_name ="));
            let parsed: recipe::Recipe = toml::from_str(&generated).unwrap();
            assert!(parsed.is_font());
            assert_eq!(parsed.package_type, PackageType::Font);
            assert_eq!(
                parsed.font_files,
                vec!["0xProtoNerdFont-Regular.ttf", "0xProtoNerdFont-Bold.ttf"]
            );
        }
    }

    #[test]
    fn test_generate_cask_recipe_toml_cli_binaries_roundtrip() {
        let bins = vec![
            recipe::CaskBinary {
                source: "Visual Studio Code.app/Contents/Resources/app/bin/code".to_string(),
                target: "code".to_string(),
            },
            recipe::CaskBinary {
                source: "Visual Studio Code.app/Contents/Resources/app/bin/code-tunnel".to_string(),
                target: "code-tunnel".to_string(),
            },
        ];

        let gh_info = network::HomebrewCaskInfo {
            token: "visual-studio-code".to_string(),
            name: "Visual Studio Code".to_string(),
            desc: Some("Code editor".to_string()),
            homepage: Some("https://code.visualstudio.com/".to_string()),
            version: "1.95.0".to_string(),
            bundle_name: "Visual Studio Code.app".to_string(),
            suite_dir: None,
            extra_bundles: vec![],
            cli_binaries: bins.clone(),
            font_files: vec![],
            download_url: "https://github.com/microsoft/vscode/releases/download/1.95.0/VSCode-darwin-arm64.zip".to_string(),
            sha256: Some("deadbeef".to_string()),
            conflicts: vec![],
            disabled: false,
            disable_reason: None,
        };

        for (track, expected_track) in [
            (config::HomebrewTrack::Default, "verified"),
            (config::HomebrewTrack::Upstream, "upstream"),
        ] {
            let toml_str = generate_cask_recipe_toml(&gh_info, track, false);
            let parsed: recipe::Recipe = toml::from_str(&toml_str).unwrap();
            assert_eq!(parsed.name, "Visual Studio Code");
            assert_eq!(parsed.origin.as_deref(), Some("homebrew"));
            assert_eq!(parsed.track.as_deref(), Some(expected_track));
            assert_eq!(parsed.cli_binaries, bins);
        }

        let direct_info = network::HomebrewCaskInfo {
            download_url: "https://update.code.visualstudio.com/1.95.0/darwin-arm64/stable".to_string(),
            ..gh_info
        };
        let direct_toml =
            generate_cask_recipe_toml(&direct_info, config::HomebrewTrack::Upstream, false);
        let parsed_direct: recipe::Recipe = toml::from_str(&direct_toml).unwrap();
        assert_eq!(parsed_direct.name, "Visual Studio Code");
        assert_eq!(parsed_direct.origin.as_deref(), Some("homebrew"));
        assert_eq!(parsed_direct.track.as_deref(), Some("upstream"));
        assert_eq!(parsed_direct.cli_binaries, bins);
    }

    #[test]
    fn test_version_command_flags() {
        for flag in ["-v", "--version", "-V", "version"] {
            let args = vec!["rpm".to_string(), flag.to_string()];
            assert_eq!(run(&args), 0);
        }
    }

    #[test]
    fn test_format_update_columns_two_col_and_narrow_fallback() {
        let cards = vec![
            format_compact_update_card("qBittorrent", "[recipe: rpm]", "5.0.0", "5.1.0", true),
            format_compact_update_card("Ghostty", "[recipe: homebrew (verified)]", "1.3.0", "1.4.0", true),
            format_compact_update_card("VLC", "[recipe: homebrew (verified)]", "3.0.20", "3.0.21", false),
        ];

        for card in &cards {
            for line in &card.lines {
                assert!(!line.contains("(Current)"));
            }
        }

        // Wide terminal -> 2-column layout: row 0 (2 lines) + blank + row 1 (2 lines) = 5 lines
        let wide = format_update_columns(&cards, 140);
        assert_eq!(wide.len(), 5);
        assert!(wide[0].contains("qBittorrent") && wide[0].contains("Ghostty"));
        assert!(wide[1].contains("5.0.0") && wide[1].contains("1.3.0"));
        assert!(wide[2].is_empty());
        assert!(wide[3].contains("VLC") && !wide[3].ends_with(' '));
        assert!(wide[4].contains("(Unmanaged)"));

        // Verify right-column starts align across lines in row 0 (char column, accounting for 2-space indent on line 2)
        let strip_ansi = |s: &str| -> String {
            let re = regex::Regex::new(r"\x1b\[[0-9;]*[a-zA-Z]").unwrap();
            re.replace_all(s, "").into_owned()
        };
        let char_col = |s: &str, needle: &str| -> usize {
            let byte_idx = s.find(needle).unwrap();
            s[..byte_idx].chars().count()
        };
        let p0 = strip_ansi(&wide[0]);
        let p1 = strip_ansi(&wide[1]);
        assert_eq!(char_col(&p0, "• Ghostty") + 2, char_col(&p1, "[1.3.0]"));

        // Narrow terminal -> 1-column fallback: 3 cards * 2 lines + 2 blanks = 8 lines
        let narrow = format_update_columns(&cards, 60);
        assert_eq!(narrow.len(), 8);
        assert!(narrow[0].contains("qBittorrent") && !narrow[0].contains("Ghostty"));
    }

    #[test]
    fn test_partition_and_format_list_sections() {
        let app_rec: recipe::Recipe = toml::from_str(
            r#"
name = "Ghostty"
package_type = "app"
bundle_name = "Ghostty.app"
[source]
type = "homebrew_cask"
cask = "ghostty"
[livecheck]
strategy = "homebrew_cask"
cask = "ghostty"
"#,
        )
        .unwrap();
        let cmake_rec: recipe::Recipe = toml::from_str(
            r#"
name = "cmake"
package_type = "tool"
[source]
type = "homebrew_formula"
formula = "cmake"
[livecheck]
strategy = "homebrew_formula"
formula = "cmake"
"#,
        )
        .unwrap();
        let git_rec: recipe::Recipe = toml::from_str(
            r#"
name = "git"
package_type = "tool"
[source]
type = "homebrew_formula"
formula = "git"
[livecheck]
strategy = "homebrew_formula"
formula = "git"
"#,
        )
        .unwrap();
        let dep_rec: recipe::Recipe = toml::from_str(
            r#"
name = "openssl@4"
package_type = "tool"
[source]
type = "homebrew_formula"
formula = "openssl@4"
[livecheck]
strategy = "homebrew_formula"
formula = "openssl@4"
"#,
        )
        .unwrap();
        let font_rec: recipe::Recipe = toml::from_str(
            r#"
name = "0xProto Nerd Font"
package_type = "font"
font_files = ["0xProtoNerdFont-Regular.ttf"]
[source]
type = "homebrew_cask"
cask = "font-0xproto-nerd-font"
[livecheck]
strategy = "homebrew_cask"
cask = "font-0xproto-nerd-font"
"#,
        )
        .unwrap();

        let cmake_entry = CachedApp {
            name: "cmake".to_string(),
            package_type: PackageType::Tool,
            installed_on_request: true,
            ..CachedApp::default()
        };
        let dep_entry = CachedApp {
            name: "openssl@4".to_string(),
            package_type: PackageType::Tool,
            installed_on_request: false,
            ..CachedApp::default()
        };

        let items = vec![
            InstalledListItem {
                recipe: &app_rec,
                local_ver: "1.4.0".to_string(),
                managed: true,
                entry: None,
            },
            InstalledListItem {
                recipe: &cmake_rec,
                local_ver: "4.5.1".to_string(),
                managed: true,
                entry: Some(&cmake_entry),
            },
            InstalledListItem {
                recipe: &git_rec,
                local_ver: "2.56.1".to_string(),
                managed: true,
                entry: None,
            },
            InstalledListItem {
                recipe: &font_rec,
                local_ver: "3.5.1".to_string(),
                managed: true,
                entry: None,
            },
            InstalledListItem {
                recipe: &dep_rec,
                local_ver: "4.0.0".to_string(),
                managed: true,
                entry: Some(&dep_entry),
            },
        ];

        let sections = partition_installed_list(items);
        assert_eq!(sections.len(), 4);
        assert_eq!(sections[0].0, "Apps");
        assert_eq!(sections[0].1[0].recipe.name, "Ghostty");
        assert_eq!(sections[1].0, "Tools");
        assert_eq!(
            sections[1]
                .1
                .iter()
                .map(|i| i.recipe.name.as_str())
                .collect::<Vec<_>>(),
            vec!["cmake", "git"]
        );
        assert_eq!(sections[2].0, "Fonts");
        assert_eq!(sections[2].1[0].recipe.name, "0xProto Nerd Font");
        assert_eq!(sections[3].0, "Dependencies");
        assert_eq!(sections[3].1[0].recipe.name, "openssl@4");

        let rendered_lines = format_compact_list_output(&sections, 5, 120);
        let rendered = rendered_lines.join("\n");
        assert!(rendered.contains("Installed Packages (5):"));
        assert!(rendered.contains("# Apps"));
        assert!(rendered.contains("(1)"));
        assert!(rendered.contains("# Tools"));
        assert!(rendered.contains("(2)"));
        assert!(rendered.contains("# Fonts"));
        assert!(rendered.contains("0xProto Nerd Font"));
        assert!(rendered.contains("# Dependencies"));
        assert!(rendered.contains("Ghostty"));
        assert!(rendered.contains("cmake"));
        assert!(rendered.contains("git"));
        assert!(rendered.contains("openssl@4"));
        // Versions and (dependency) must NOT appear in compact rpm list
        for ver in ["1.4.0", "4.5.1", "2.56.1", "3.5.1", "4.0.0", "(dependency)"] {
            assert!(!rendered.contains(ver), "unexpected '{}' in compact list", ver);
        }
        // Wide terminal places cmake and git side-by-side on the same row under # Tools
        assert!(
            rendered_lines
                .iter()
                .any(|l| l.contains("cmake") && l.contains("git")),
            "expected 2-column row containing cmake and git"
        );

        // Narrow terminal falls back to 1 column (cmake and git on separate lines)
        let narrow_lines = format_compact_list_output(&sections, 5, 16);
        assert!(
            !narrow_lines
                .iter()
                .any(|l| l.contains("cmake") && l.contains("git"))
        );

        // Empty-section omission: only Apps present -> Tools, Fonts, and Dependencies omitted
        let apps_only = partition_installed_list(vec![InstalledListItem {
            recipe: &app_rec,
            local_ver: "1.4.0".to_string(),
            managed: true,
            entry: None,
        }]);
        assert_eq!(apps_only.len(), 1);
        assert_eq!(apps_only[0].0, "Apps");

        // Column-major ordering check for 4 items: [Alpha, Bravo, Charlie, Delta] -> (Alpha | Charlie), (Bravo | Delta)
        let four_recs: Vec<recipe::Recipe> = ["Alpha", "Bravo", "Charlie", "Delta"]
            .iter()
            .map(|n| {
                toml::from_str(&format!(
                    "name = \"{}\"\npackage_type = \"app\"\nbundle_name = \"{}.app\"\n[source]\ntype = \"homebrew_cask\"\ncask = \"{}\"\n[livecheck]\nstrategy = \"homebrew_cask\"\ncask = \"{}\"\n",
                    n, n, n.to_lowercase(), n.to_lowercase()
                ))
                .unwrap()
            })
            .collect();
        let four_sections = partition_installed_list(
            four_recs
                .iter()
                .map(|r| InstalledListItem {
                    recipe: r,
                    local_ver: "1.0.0".to_string(),
                    managed: true,
                    entry: None,
                })
                .collect(),
        );
        let four_lines = format_compact_list_output(&four_sections, 4, 120);
        assert!(four_lines.iter().any(|l| l.contains("Alpha") && l.contains("Charlie")));
        assert!(four_lines.iter().any(|l| l.contains("Bravo") && l.contains("Delta")));
    }

    #[test]
    fn test_config_default_flag_resolution() {
        let base = vec!["rpm".to_string(), "install".to_string(), "vlc".to_string()];
        assert!(!resolve_verbose(&base, 2, false));
        assert!(resolve_verbose(&base, 2, true));
        assert!(!resolve_no_quarantine(&base, false));
        assert!(resolve_no_quarantine(&base, true));

        let with_flags = vec![
            "rpm".to_string(),
            "install".to_string(),
            "-v".to_string(),
            "--no-quarantine".to_string(),
            "vlc".to_string(),
        ];
        assert!(resolve_verbose(&with_flags, 2, false));
        assert!(resolve_no_quarantine(&with_flags, false));
    }

    #[test]
    fn test_homebrew_command_removed_and_config_show_succeeds() {
        let hb_args = vec!["rpm".to_string(), "homebrew".to_string()];
        assert_eq!(run(&hb_args), 1);

        let cfg_args = vec![
            "rpm".to_string(),
            "config".to_string(),
            "--show".to_string(),
        ];
        assert_eq!(run(&cfg_args), 0);
    }
}
