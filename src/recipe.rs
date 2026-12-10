use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::HomebrewTrack;
use crate::paths;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PackageType {
    #[default]
    App,
    Tool,
    Font,
}

impl std::fmt::Display for PackageType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PackageType::App => write!(f, "app"),
            PackageType::Tool => write!(f, "tool"),
            PackageType::Font => write!(f, "font"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaskBinary {
    /// Path relative to `/Applications` (e.g. `Visual Studio Code.app/Contents/Resources/app/bin/code`).
    pub source: String,
    /// Exposed CLI command name under `<tool_prefix>/bin/<target>` (e.g. `code`).
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recipe {
    pub name: String,
    #[serde(default)]
    pub package_type: PackageType,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub bundle_name: String,
    #[serde(default)]
    pub suite_dir: Option<String>,
    #[serde(default)]
    pub extra_bundles: Vec<String>,
    #[serde(default)]
    pub cli_binaries: Vec<CaskBinary>,
    #[serde(default)]
    pub font_files: Vec<String>,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default = "default_quarantine_strip")]
    pub quarantine_strip: bool,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default, alias = "conflicts_with", alias = "conflicts", alias = "conflicting_apps")]
    pub conflicting_applications: Vec<String>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub track: Option<String>,
    pub source: SourceConfig,
    pub livecheck: LivecheckConfig,
    #[serde(default)]
    pub homebrew_formula: Option<crate::formula::HomebrewFormulaMetadata>,
    #[serde(skip)]
    pub recipe_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecipeOrigin {
    Rpm,
    Homebrew { track: String },
}

impl RecipeOrigin {
    pub fn display_label(&self) -> String {
        match self {
            RecipeOrigin::Rpm => "rpm".to_string(),
            RecipeOrigin::Homebrew { track } => {
                if track.eq_ignore_ascii_case("default") || track.eq_ignore_ascii_case("verified") {
                    "homebrew (verified)".to_string()
                } else if track.eq_ignore_ascii_case("upstream") {
                    "homebrew (upstream)".to_string()
                } else {
                    format!("homebrew ({})", track)
                }
            }
        }
    }

    pub fn colored_badge(&self) -> String {
        match self {
            RecipeOrigin::Rpm => "[recipe: \x1b[34mrpm\x1b[0m]".to_string(),
            RecipeOrigin::Homebrew { .. } => {
                format!("[recipe: \x1b[35m{}\x1b[0m]", self.display_label())
            }
        }
    }
}

fn default_quarantine_strip() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SourceConfig {
    GithubRelease {
        locator: String,
        #[serde(default)]
        asset_filter: Option<HashMap<String, String>>,
    },
    CodebergRelease {
        locator: String,
        #[serde(default)]
        asset_filter: Option<HashMap<String, String>>,
    },
    DirectUrl {
        url_template: String,
    },
    ChromiumSnapshot {
        #[serde(default = "default_chromium_channel")]
        channel: String,
    },
    HomebrewCask {
        cask: String,
    },
    HomebrewFormula {
        formula: String,
    },
}

fn default_chromium_channel() -> String {
    "Mac_Arm".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "strategy", rename_all = "snake_case")]
pub enum LivecheckConfig {
    GithubLatestRelease,
    CodebergLatestRelease,
    ChromiumDash {
        #[serde(default = "default_chromium_dash_channel")]
        channel: String,
    },
    RegexScrape {
        url: String,
        regex: String,
    },
    RawUrl {
        url: String,
    },
    HomebrewCask {
        cask: String,
    },
    HomebrewFormula {
        formula: String,
    },
}

fn default_chromium_dash_channel() -> String {
    "Stable".to_string()
}

impl Recipe {
    /// Checks if a given query matches this recipe's canonical name, alias, or Homebrew oldnames.
    pub fn matches(&self, query: &str) -> bool {
        if self.name.eq_ignore_ascii_case(query) {
            return true;
        }
        if self.aliases.iter().any(|a| a.eq_ignore_ascii_case(query)) {
            return true;
        }
        if let Some(ref meta) = self.homebrew_formula {
            if meta.full_name.eq_ignore_ascii_case(query) {
                return true;
            }
            if meta.oldnames.iter().any(|o| o.eq_ignore_ascii_case(query)) {
                return true;
            }
        }
        false
    }

    pub fn is_tool(&self) -> bool {
        self.package_type == PackageType::Tool
    }

    pub fn is_font(&self) -> bool {
        self.package_type == PackageType::Font
    }

    pub fn is_keg_only(&self) -> bool {
        self.homebrew_formula
            .as_ref()
            .map(|f| f.keg_only)
            .unwrap_or(false)
    }

    pub fn is_suite(&self) -> bool {
        self.suite_dir
            .as_ref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    }

    pub fn clean_bundle_name(&self) -> Option<String> {
        let trimmed = self.bundle_name.trim();
        if trimmed.is_empty() {
            None
        } else if trimmed.ends_with(".app") {
            Some(trimmed.to_string())
        } else {
            Some(format!("{}.app", trimmed))
        }
    }

    /// Returns the primary install location under `/Applications`:
    /// `/Applications/<suite_dir>` for suites, otherwise `/Applications/<bundle_name>`.
    pub fn primary_install_path(&self) -> PathBuf {
        if let Some(ref suite) = self.suite_dir {
            let clean = suite.trim();
            if !clean.is_empty() {
                return PathBuf::from("/Applications").join(clean);
            }
        }
        if let Some(bundle) = self.clean_bundle_name() {
            return PathBuf::from("/Applications").join(bundle);
        }
        PathBuf::from("/Applications").join(&self.name)
    }

    /// Returns all target paths under `/Applications` (for apps) or `fonts_dir()` (for fonts).
    pub fn install_target_paths(&self) -> Vec<PathBuf> {
        if self.is_tool() {
            return Vec::new();
        }
        if self.is_font() {
            let dir = paths::fonts_dir();
            let mut paths = Vec::new();
            let mut seen = Vec::<String>::new();
            for raw in &self.font_files {
                let trimmed = raw.trim();
                let is_safe = !trimmed.is_empty()
                    && !trimmed.contains(['/', '\\'])
                    && Path::new(trimmed).components().count() == 1
                    && matches!(
                        Path::new(trimmed).components().next(),
                        Some(std::path::Component::Normal(_))
                    );
                if !is_safe {
                    continue;
                }
                let lower = trimmed.to_lowercase();
                if !seen.contains(&lower) {
                    seen.push(lower);
                    paths.push(dir.join(trimmed));
                }
            }
            return paths;
        }
        let mut paths = Vec::new();
        let mut seen = Vec::<String>::new();

        let mut push_unique = |name: &str| {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return;
            }
            let lower = trimmed.to_lowercase();
            if !seen.contains(&lower) {
                seen.push(lower);
                paths.push(PathBuf::from("/Applications").join(trimmed));
            }
        };

        if let Some(ref suite) = self.suite_dir {
            push_unique(suite);
        }
        if let Some(bundle) = self.clean_bundle_name() {
            push_unique(&bundle);
        }
        for extra in &self.extra_bundles {
            let trimmed = extra.trim();
            if !trimmed.is_empty() {
                let clean = if trimmed.ends_with(".app") {
                    trimmed.to_string()
                } else {
                    format!("{}.app", trimmed)
                };
                push_unique(&clean);
            }
        }
        paths
    }

    /// Helper to get primary install path under /Applications.
    #[allow(dead_code)]
    pub fn app_path(&self) -> PathBuf {
        self.primary_install_path()
    }

    /// Determines the origin and download track of this recipe (rpm native vs homebrew cask/formula).
    pub fn origin(&self) -> RecipeOrigin {
        let is_homebrew_source = matches!(
            self.source,
            SourceConfig::HomebrewCask { .. } | SourceConfig::HomebrewFormula { .. }
        );
        let is_homebrew_livecheck = matches!(
            self.livecheck,
            LivecheckConfig::HomebrewCask { .. } | LivecheckConfig::HomebrewFormula { .. }
        );

        // 1. Check explicit origin / track in recipe manifest
        if let Some(ref orig) = self.origin {
            if orig.eq_ignore_ascii_case("homebrew") {
                let trk = self.track.clone().unwrap_or_else(|| {
                    if is_homebrew_source {
                        "verified".to_string()
                    } else {
                        "upstream".to_string()
                    }
                });
                return RecipeOrigin::Homebrew { track: trk };
            } else if orig.eq_ignore_ascii_case("rpm") {
                return RecipeOrigin::Rpm;
            }
        }

        // 2. Check recipe file path if available
        if let Some(ref path) = self.recipe_path {
            if path.components().any(|c| c.as_os_str() == "homebrew") {
                let trk = self.track.clone().unwrap_or_else(|| {
                    if is_homebrew_source {
                        "verified".to_string()
                    } else {
                        "upstream".to_string()
                    }
                });
                return RecipeOrigin::Homebrew { track: trk };
            }
            if path.components().any(|c| c.as_os_str() == "rpm") {
                return RecipeOrigin::Rpm;
            }
        }

        // 3. Fallback to source / livecheck inspection
        if is_homebrew_source || is_homebrew_livecheck {
            let trk = self.track.clone().unwrap_or_else(|| {
                if is_homebrew_source {
                    "verified".to_string()
                } else {
                    "upstream".to_string()
                }
            });
            RecipeOrigin::Homebrew { track: trk }
        } else {
            RecipeOrigin::Rpm
        }
    }

    /// Checks if this recipe matches the requested Homebrew track.
    /// Returns true for native recipes (track is ignored) or formulae (always verified),
    /// or if the recipe's track matches `requested`.
    pub fn matches_homebrew_track(&self, requested: HomebrewTrack) -> bool {
        if self.is_tool() {
            return true;
        }
        match (self.origin(), requested) {
            (RecipeOrigin::Homebrew { track }, HomebrewTrack::Upstream) => {
                track.eq_ignore_ascii_case("upstream")
            }
            (RecipeOrigin::Homebrew { track }, HomebrewTrack::Default) => {
                track.eq_ignore_ascii_case("default") || track.eq_ignore_ascii_case("verified")
            }
            (RecipeOrigin::Homebrew { .. }, HomebrewTrack::Request) => true,
            (RecipeOrigin::Rpm, _) => true,
        }
    }
}

/// Helper to recursively collect all .toml recipe files within a directory tree.
fn collect_toml_files(dir: &Path, files: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_toml_files(&path, files);
            } else if path.extension().and_then(|s| s.to_str()) == Some("toml") {
                files.push(path);
            }
        }
    }
}

/// Loads all recipes from the active recipes directory, including subdirectories.
pub fn load_recipes() -> Result<Vec<Recipe>, String> {
    load_recipes_from_dir(&paths::recipes_dir())
}

pub fn load_recipes_from_dir(dir: &Path) -> Result<Vec<Recipe>, String> {
    if !dir.exists() {
        fs::create_dir_all(dir)
            .map_err(|e| format!("Failed to create recipes directory {}: {}", dir.display(), e))?;
        return Ok(Vec::new());
    }

    let mut toml_files = Vec::new();
    collect_toml_files(dir, &mut toml_files);

    let mut recipes = Vec::new();
    for path in toml_files {
        let content = fs::read_to_string(&path)
            .map_err(|e| format!("Failed to read recipe file {}: {}", path.display(), e))?;
        let mut recipe: Recipe = toml::from_str(&content)
            .map_err(|e| format!("Failed to parse recipe {}: {}", path.display(), e))?;
        recipe.recipe_path = Some(path.clone());
        recipes.push(recipe);
    }

    // Sort deterministically by (canonical name, package_type) and deduplicate alias symlinks
    // while keeping same-named App and Tool recipes distinct.
    recipes.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.package_type.cmp(&b.package_type))
    });
    recipes.dedup_by(|a, b| a.name.eq_ignore_ascii_case(&b.name) && a.package_type == b.package_type);
    Ok(recipes)
}

/// Resolves a recipe by name or alias from a list of recipes.
pub fn find_recipe<'a>(query: &str, recipes: &'a [Recipe]) -> Option<&'a Recipe> {
    recipes.iter().find(|r| r.matches(query))
}

/// Resolves a recipe matching `query` constrained to `pkg_type`.
pub fn find_recipe_by_type<'a>(
    query: &str,
    recipes: &'a [Recipe],
    pkg_type: PackageType,
) -> Option<&'a Recipe> {
    recipes
        .iter()
        .find(|r| r.package_type == pkg_type && r.matches(query))
}

/// Returns all recipes matching `query`, optionally filtered by `PackageType`.
pub fn find_matching_recipes<'a>(
    query: &str,
    recipes: &'a [Recipe],
    filter: Option<PackageType>,
) -> Vec<&'a Recipe> {
    recipes
        .iter()
        .filter(|r| filter.map_or(true, |t| r.package_type == t) && r.matches(query))
        .collect()
}

/// If the given recipe originated from Homebrew, removes its local recipe file from
/// `recipes/homebrew/cask/` or `recipes/homebrew/formula/`.
/// Native recipes in `recipes/rpm/` are never deleted. Returns true if a recipe file was removed.
pub fn remove_homebrew_recipe(recipe: &Recipe) -> bool {
    if matches!(recipe.origin(), RecipeOrigin::Homebrew { .. }) {
        if let Some(ref path) = recipe.recipe_path {
            if path.exists() && path.components().any(|c| c.as_os_str() == "homebrew") {
                let _ = fs::remove_file(path);
                return true;
            }
        }
        let subs: &[&str] = match recipe.package_type {
            PackageType::App => &["cask"],
            PackageType::Tool => &["formula"],
            PackageType::Font => &["font", "cask"],
        };
        for sub in subs {
            for candidate in std::iter::once(&recipe.name).chain(recipe.aliases.iter()) {
                let hb_path = paths::recipes_dir()
                    .join("homebrew")
                    .join(sub)
                    .join(format!("{}.toml", candidate.to_lowercase()));
                if hb_path.exists() {
                    let _ = fs::remove_file(&hb_path);
                    return true;
                }
            }
        }
    }
    false
}

/// Backwards-compatible alias for `remove_homebrew_recipe`.
pub fn remove_cask_recipe(recipe: &Recipe) -> bool {
    remove_homebrew_recipe(recipe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_qbittorrent_recipe() {
        let toml_str = r#"
            name = "qBittorrent"
            aliases = ["qbittorrent", "qbt"]
            bundle_name = "qBittorrent.app"
            homepage = "https://www.qbittorrent.org"
            quarantine_strip = true

            [source]
            type = "github_release"
            locator = "qbittorrent/qBittorrent"

            [livecheck]
            strategy = "github_latest_release"
        "#;

        let recipe: Recipe = toml::from_str(toml_str).expect("Failed to deserialize recipe");
        assert_eq!(recipe.name, "qBittorrent");
        assert!(recipe.matches("qbt"));
        assert!(recipe.matches("qbittorrent"));
        assert!(recipe.matches("QBITTORRENT"));
        assert!(!recipe.matches("firefox"));
        assert!(recipe.quarantine_strip);
        assert!(recipe.conflicting_applications.is_empty());
    }

    #[test]
    fn test_parse_conflicting_applications() {
        let toml_a = r#"
            name = "Chromium"
            bundle_name = "Chromium.app"
            conflicting_applications = ["Chromium Snapshot"]

            [source]
            type = "chromium_snapshot"

            [livecheck]
            strategy = "github_latest_release"
        "#;

        let recipe_a: Recipe = toml::from_str(toml_a).expect("Failed to deserialize recipe");
        assert_eq!(recipe_a.conflicting_applications, vec!["Chromium Snapshot"]);

        let toml_b = r#"
            name = "Chromium Snapshot"
            bundle_name = "Chromium Snapshot.app"
            conflicts_with = ["Chromium"]

            [source]
            type = "chromium_snapshot"

            [livecheck]
            strategy = "github_latest_release"
        "#;

        let recipe_b: Recipe = toml::from_str(toml_b).expect("Failed to deserialize recipe");
        assert_eq!(recipe_b.conflicting_applications, vec!["Chromium"]);
    }

    #[test]
    fn test_parse_homebrew_cask_recipe() {
        let toml_str = r#"
            name = "VLC media player"
            aliases = ["vlc"]
            bundle_name = "VLC.app"
            homepage = "https://www.videolan.org/vlc/"
            quarantine_strip = true

            [source]
            type = "homebrew_cask"
            cask = "vlc"

            [livecheck]
            strategy = "homebrew_cask"
            cask = "vlc"
        "#;

        let recipe: Recipe = toml::from_str(toml_str).expect("Failed to deserialize cask recipe");
        assert_eq!(recipe.name, "VLC media player");
        assert!(recipe.matches("vlc"));
        match recipe.source {
            SourceConfig::HomebrewCask { cask } => assert_eq!(cask, "vlc"),
            _ => panic!("Expected HomebrewCask source"),
        }
        match recipe.livecheck {
            LivecheckConfig::HomebrewCask { cask } => assert_eq!(cask, "vlc"),
            _ => panic!("Expected HomebrewCask livecheck"),
        }
    }

    #[test]
    fn test_recursive_recipe_loading() {
        let tmp = tempfile::tempdir().unwrap();
        let sub_cask = tmp.path().join("homebrew").join("cask");
        fs::create_dir_all(&sub_cask).unwrap();

        let top_file = tmp.path().join("app1.toml");
        let sub_file = sub_cask.join("app2.toml");

        let toml1 = r#"
            name = "App One"
            bundle_name = "AppOne.app"
            [source]
            type = "direct_url"
            url_template = "https://example.com/one.dmg"
            [livecheck]
            strategy = "raw_url"
            url = "https://example.com/version"
        "#;

        let toml2 = r#"
            name = "App Two"
            bundle_name = "AppTwo.app"
            [source]
            type = "homebrew_cask"
            cask = "app2"
            [livecheck]
            strategy = "homebrew_cask"
            cask = "app2"
        "#;

        fs::write(top_file, toml1).unwrap();
        fs::write(sub_file, toml2).unwrap();

        let loaded = load_recipes_from_dir(tmp.path()).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].name, "App One");
        assert_eq!(loaded[1].name, "App Two");
        assert_eq!(loaded[0].origin(), RecipeOrigin::Rpm);
        assert_eq!(
            loaded[1].origin(),
            RecipeOrigin::Homebrew {
                track: "verified".to_string()
            }
        );
    }

    #[test]
    fn test_recipe_origin_detection() {
        let rpm_toml = r#"
            name = "NativeApp"
            bundle_name = "NativeApp.app"
            [source]
            type = "direct_url"
            url_template = "https://example.com/native.dmg"
            [livecheck]
            strategy = "raw_url"
            url = "https://example.com/ver"
        "#;
        let r_rpm: Recipe = toml::from_str(rpm_toml).unwrap();
        assert_eq!(r_rpm.origin(), RecipeOrigin::Rpm);

        let hb_ver_toml = r#"
            name = "CaskApp"
            bundle_name = "CaskApp.app"
            origin = "homebrew"
            track = "verified"
            [source]
            type = "homebrew_cask"
            cask = "cask-app"
            [livecheck]
            strategy = "homebrew_cask"
            cask = "cask-app"
        "#;
        let r_hb_ver: Recipe = toml::from_str(hb_ver_toml).unwrap();
        assert_eq!(
            r_hb_ver.origin(),
            RecipeOrigin::Homebrew {
                track: "verified".to_string()
            }
        );
        assert_eq!(r_hb_ver.origin().display_label(), "homebrew (verified)");

        let hb_up_toml = r#"
            name = "UpstreamCask"
            bundle_name = "UpstreamCask.app"
            origin = "homebrew"
            track = "upstream"
            [source]
            type = "github_release"
            locator = "owner/repo"
            [livecheck]
            strategy = "github_latest_release"
        "#;
        let r_hb_up: Recipe = toml::from_str(hb_up_toml).unwrap();
        assert_eq!(
            r_hb_up.origin(),
            RecipeOrigin::Homebrew {
                track: "upstream".to_string()
            }
        );
        assert_eq!(r_hb_up.origin().display_label(), "homebrew (upstream)");
    }

    #[test]
    fn test_remove_cask_recipe() {
        let tmp = tempfile::tempdir().unwrap();
        let hb_dir = tmp.path().join("homebrew").join("cask");
        let rpm_dir = tmp.path().join("rpm");
        fs::create_dir_all(&hb_dir).unwrap();
        fs::create_dir_all(&rpm_dir).unwrap();

        let hb_file = hb_dir.join("test-cask.toml");
        fs::write(&hb_file, "name = \"test-cask\"\n").unwrap();

        let rpm_file = rpm_dir.join("native-app.toml");
        fs::write(&rpm_file, "name = \"native-app\"\n").unwrap();

        let mut hb_recipe: Recipe = toml::from_str(r#"
            name = "TestCask"
            bundle_name = "TestCask.app"
            origin = "homebrew"
            track = "verified"
            [source]
            type = "homebrew_cask"
            cask = "test-cask"
            [livecheck]
            strategy = "homebrew_cask"
            cask = "test-cask"
        "#).unwrap();
        hb_recipe.recipe_path = Some(hb_file.clone());

        let mut rpm_recipe: Recipe = toml::from_str(r#"
            name = "NativeApp"
            bundle_name = "NativeApp.app"
            [source]
            type = "direct_url"
            url_template = "https://example.com/app.dmg"
            [livecheck]
            strategy = "raw_url"
            url = "https://example.com/ver"
        "#).unwrap();
        rpm_recipe.recipe_path = Some(rpm_file.clone());

        assert!(hb_file.exists());
        assert!(rpm_file.exists());

        // Native recipes should never be deleted
        assert!(!remove_cask_recipe(&rpm_recipe));
        assert!(rpm_file.exists());

        // Homebrew recipes should be deleted
        assert!(remove_cask_recipe(&hb_recipe));
        assert!(!hb_file.exists());
    }

    #[test]
    fn test_matches_homebrew_track() {
        let hb_ver: Recipe = toml::from_str(r#"
            name = "Test"
            bundle_name = "Test.app"
            origin = "homebrew"
            track = "verified"
            [source]
            type = "homebrew_cask"
            cask = "test"
            [livecheck]
            strategy = "homebrew_cask"
            cask = "test"
        "#).unwrap();

        assert!(hb_ver.matches_homebrew_track(HomebrewTrack::Default));
        assert!(!hb_ver.matches_homebrew_track(HomebrewTrack::Upstream));
        assert!(hb_ver.matches_homebrew_track(HomebrewTrack::Request));

        let hb_up: Recipe = toml::from_str(r#"
            name = "Test"
            bundle_name = "Test.app"
            origin = "homebrew"
            track = "upstream"
            [source]
            type = "github_release"
            locator = "owner/repo"
            [livecheck]
            strategy = "github_latest_release"
        "#).unwrap();

        assert!(!hb_up.matches_homebrew_track(HomebrewTrack::Default));
        assert!(hb_up.matches_homebrew_track(HomebrewTrack::Upstream));
        assert!(hb_up.matches_homebrew_track(HomebrewTrack::Request));

        let rpm_rec: Recipe = toml::from_str(r#"
            name = "Native"
            bundle_name = "Native.app"
            [source]
            type = "direct_url"
            url_template = "https://example.com/app.dmg"
            [livecheck]
            strategy = "raw_url"
            url = "https://example.com/ver"
        "#).unwrap();

        // Native recipes match any track (track is ignored)
        assert!(rpm_rec.matches_homebrew_track(HomebrewTrack::Default));
        assert!(rpm_rec.matches_homebrew_track(HomebrewTrack::Upstream));
        assert!(rpm_rec.matches_homebrew_track(HomebrewTrack::Request));
    }

    #[test]
    fn test_same_name_app_and_tool_kept_distinct() {
        let tmp = tempfile::tempdir().unwrap();
        let cask_dir = tmp.path().join("homebrew").join("cask");
        let formula_dir = tmp.path().join("homebrew").join("formula");
        fs::create_dir_all(&cask_dir).unwrap();
        fs::create_dir_all(&formula_dir).unwrap();

        fs::write(
            cask_dir.join("emacs.toml"),
            r#"
                name = "emacs"
                package_type = "app"
                bundle_name = "Emacs.app"
                origin = "homebrew"
                track = "verified"
                [source]
                type = "homebrew_cask"
                cask = "emacs"
                [livecheck]
                strategy = "homebrew_cask"
                cask = "emacs"
            "#,
        )
        .unwrap();

        fs::write(
            formula_dir.join("emacs.toml"),
            r#"
                name = "emacs"
                package_type = "tool"
                origin = "homebrew"
                track = "verified"
                [source]
                type = "homebrew_formula"
                formula = "emacs"
                [livecheck]
                strategy = "homebrew_formula"
                formula = "emacs"
            "#,
        )
        .unwrap();

        let loaded = load_recipes_from_dir(tmp.path()).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(find_matching_recipes("emacs", &loaded, None).len(), 2);
        assert_eq!(
            find_matching_recipes("emacs", &loaded, Some(PackageType::App)).len(),
            1
        );
        assert_eq!(
            find_matching_recipes("emacs", &loaded, Some(PackageType::Tool)).len(),
            1
        );
    }

    #[test]
    fn test_parse_suite_and_multi_app_recipes() {
        let suite_toml = r#"
            name = "KiCad"
            aliases = ["kicad"]
            suite_dir = "KiCad"
            origin = "homebrew"
            track = "verified"
            quarantine_strip = false

            [source]
            type = "homebrew_cask"
            cask = "kicad"

            [livecheck]
            strategy = "homebrew_cask"
            cask = "kicad"
        "#;

        let suite_rec: Recipe = toml::from_str(suite_toml).unwrap();
        assert!(suite_rec.is_suite());
        assert!(suite_rec.bundle_name.is_empty());
        assert_eq!(suite_rec.clean_bundle_name(), None);
        assert_eq!(
            suite_rec.primary_install_path(),
            PathBuf::from("/Applications/KiCad")
        );
        assert_eq!(
            suite_rec.install_target_paths(),
            vec![PathBuf::from("/Applications/KiCad")]
        );
        // Ensure TOML serialization works cleanly (no ValueAfterTable) and round-trips
        let serialized = toml::to_string(&suite_rec).unwrap();
        let reparsed: Recipe = toml::from_str(&serialized).unwrap();
        assert_eq!(reparsed.suite_dir.as_deref(), Some("KiCad"));

        let multi_toml = r#"
            name = "MultiSuite"
            bundle_name = "Main.app"
            extra_bundles = ["Helper", "Helper.app", "Extra.app"]

            [source]
            type = "direct_url"
            url_template = "https://example.com/multi.dmg"

            [livecheck]
            strategy = "raw_url"
            url = "https://example.com/ver"
        "#;
        let multi_rec: Recipe = toml::from_str(multi_toml).unwrap();
        assert!(!multi_rec.is_suite());
        assert_eq!(
            multi_rec.primary_install_path(),
            PathBuf::from("/Applications/Main.app")
        );
        assert_eq!(
            multi_rec.install_target_paths(),
            vec![
                PathBuf::from("/Applications/Main.app"),
                PathBuf::from("/Applications/Helper.app"),
                PathBuf::from("/Applications/Extra.app"),
            ]
        );
    }

    #[test]
    fn test_parse_cask_cli_binaries_recipe() {
        let with_bins = r#"
            name = "Visual Studio Code"
            bundle_name = "Visual Studio Code.app"

            [source]
            type = "homebrew_cask"
            cask = "visual-studio-code"

            [livecheck]
            strategy = "homebrew_cask"
            cask = "visual-studio-code"

            [[cli_binaries]]
            source = "Visual Studio Code.app/Contents/Resources/app/bin/code"
            target = "code"
        "#;
        let rec: Recipe = toml::from_str(with_bins).unwrap();
        assert_eq!(
            rec.cli_binaries,
            vec![CaskBinary {
                source: "Visual Studio Code.app/Contents/Resources/app/bin/code".to_string(),
                target: "code".to_string(),
            }]
        );

        let without_bins = r#"
            name = "PlainApp"
            bundle_name = "PlainApp.app"

            [source]
            type = "direct_url"
            url_template = "https://example.com/app.dmg"

            [livecheck]
            strategy = "raw_url"
            url = "https://example.com/ver"
        "#;
        let plain: Recipe = toml::from_str(without_bins).unwrap();
        assert!(plain.cli_binaries.is_empty());
    }

    #[test]
    fn test_parse_balenaetcher_recipe() {
        let content = fs::read_to_string("recipes/rpm/app/balenaetcher.toml").unwrap();
        let recipe: Recipe = toml::from_str(&content).unwrap();
        assert_eq!(recipe.name, "Etcher");
        assert_eq!(recipe.bundle_name, "Etcher.app");
        assert!(recipe.quarantine_strip);
        assert!(recipe.matches("etcher"));
        assert!(recipe.matches("balenaetcher"));
        assert!(matches!(
            recipe.source,
            SourceConfig::GithubRelease { ref locator, .. } if locator == "balena-io/etcher"
        ));
        assert!(matches!(recipe.livecheck, LivecheckConfig::GithubLatestRelease));
    }

    #[test]
    fn test_parse_font_recipe() {
        let content = r#"
            name = "0xProto Nerd Font"
            package_type = "font"
            aliases = ["font-0xproto-nerd-font"]
            font_files = ["0xProtoNerdFont-Regular.ttf", "0xProtoNerdFont-Bold.ttf"]
            origin = "homebrew"
            track = "verified"

            [source]
            type = "homebrew_cask"
            cask = "font-0xproto-nerd-font"

            [livecheck]
            strategy = "homebrew_cask"
            cask = "font-0xproto-nerd-font"
        "#;
        let rec: Recipe = toml::from_str(content).unwrap();
        assert!(rec.is_font());
        assert!(!rec.is_tool());
        assert_eq!(rec.package_type, PackageType::Font);
        assert_eq!(
            rec.font_files,
            vec!["0xProtoNerdFont-Regular.ttf", "0xProtoNerdFont-Bold.ttf"]
        );
        assert_eq!(
            rec.origin(),
            RecipeOrigin::Homebrew {
                track: "verified".to_string()
            }
        );
        let targets = rec.install_target_paths();
        assert_eq!(targets.len(), 2);
        assert!(targets[0].ends_with("0xProtoNerdFont-Regular.ttf"));
    }
}

