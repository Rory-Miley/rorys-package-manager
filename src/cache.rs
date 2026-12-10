use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::paths;
use crate::recipe::PackageType;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedApp {
    pub name: String,
    #[serde(default)]
    pub package_type: PackageType,
    /// Version currently installed under /Applications or tool prefix, or "Not Installed".
    pub local_version: String,
    /// Latest upstream version discovered during update/install.
    pub remote_version: String,
    /// Direct download URL for the matching macOS asset (empty if unknown).
    pub download_url: String,
    pub update_available: bool,
    /// True when this tool installed or upgraded the package (eligible for `uninstall`).
    #[serde(default)]
    pub managed: bool,
    /// Cryptographic SHA-256 hash of the installed download asset (if verified/recorded).
    #[serde(default)]
    pub sha256: Option<String>,
    /// Relative paths under `tool_prefix` installed by a CLI tool (e.g. `bin/jq`, `share/man/man1/jq.1`).
    #[serde(default)]
    pub installed_files: Vec<String>,
    /// Isolated directory root for library deps (`deps/<name>/<ver>`) or keg-only/libexec tools (`pkg/<name>/<ver>`).
    #[serde(default)]
    pub install_root: Option<String>,
    /// True if installed directly at user request; false if pulled in only as a dependency.
    #[serde(default = "default_true")]
    pub installed_on_request: bool,
    /// Canonical names of installed tools that depend on this package at runtime.
    #[serde(default)]
    pub required_by: Vec<String>,
    /// True if classified as a library dependency (stored under `deps/`).
    #[serde(default)]
    pub is_library_dep: bool,
    /// True if the formula is keg-only (binaries/libs kept isolated under `pkg/`).
    #[serde(default)]
    pub keg_only: bool,
    /// Homebrew bottle rebuild counter recorded at install time.
    #[serde(default)]
    pub bottle_rebuild: u64,
    /// Relative config file paths under `etc/` mapped to their installed SHA-256 digest
    /// for pacman-style unmodified cleanup vs. user-edit preservation.
    #[serde(default)]
    pub config_files: BTreeMap<String, String>,
}

impl Default for CachedApp {
    fn default() -> Self {
        Self {
            name: String::new(),
            package_type: PackageType::App,
            local_version: String::new(),
            remote_version: String::new(),
            download_url: String::new(),
            update_available: false,
            managed: false,
            sha256: None,
            installed_files: Vec::new(),
            install_root: None,
            installed_on_request: true,
            required_by: Vec::new(),
            is_library_dep: false,
            keg_only: false,
            bottle_rebuild: 0,
            config_files: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCache {
    /// Unix seconds when this cache was last written.
    pub updated_at: u64,
    pub apps: Vec<CachedApp>,
}

impl UpdateCache {
    pub fn new(apps: Vec<CachedApp>) -> Self {
        Self {
            updated_at: now_unix(),
            apps,
        }
    }

    pub fn touch(&mut self) {
        self.updated_at = now_unix();
    }

    pub fn find(&self, query: &str) -> Option<&CachedApp> {
        self.apps
            .iter()
            .find(|app| app.name.eq_ignore_ascii_case(query))
    }

    pub fn find_mut(&mut self, query: &str) -> Option<&mut CachedApp> {
        self.apps
            .iter_mut()
            .find(|app| app.name.eq_ignore_ascii_case(query))
    }

    pub fn find_by_type(&self, query: &str, pkg_type: PackageType) -> Option<&CachedApp> {
        self.apps
            .iter()
            .find(|app| app.package_type == pkg_type && app.name.eq_ignore_ascii_case(query))
    }

    pub fn find_by_type_mut(
        &mut self,
        query: &str,
        pkg_type: PackageType,
    ) -> Option<&mut CachedApp> {
        self.apps
            .iter_mut()
            .find(|app| app.package_type == pkg_type && app.name.eq_ignore_ascii_case(query))
    }

    pub fn find_all(&self, query: &str) -> Vec<&CachedApp> {
        self.apps
            .iter()
            .filter(|app| app.name.eq_ignore_ascii_case(query))
            .collect()
    }

    /// Insert or replace an entry by case-insensitive name (legacy helper; prefers matching type if upsert_by_type used).
    pub fn upsert(&mut self, app: CachedApp) {
        self.upsert_by_type(app);
    }

    /// Insert or replace an entry keyed by `(name.to_lowercase(), package_type)`.
    pub fn upsert_by_type(&mut self, app: CachedApp) {
        if let Some(existing) = self.find_by_type_mut(&app.name, app.package_type) {
            *existing = app;
        } else {
            self.apps.push(app);
        }
        self.touch();
    }

    pub fn remove_by_type(&mut self, name: &str, pkg_type: PackageType) -> bool {
        let before = self.apps.len();
        self.apps
            .retain(|a| !(a.package_type == pkg_type && a.name.eq_ignore_ascii_case(name)));
        let removed = self.apps.len() < before;
        if removed {
            self.touch();
        }
        removed
    }

    /// Returns the managed package (tool or app) owning a relative path (e.g. `bin/jq`) under `tool_prefix`.
    pub fn file_owner(&self, rel_path: &str) -> Option<&CachedApp> {
        self.apps.iter().find(|app| {
            app.managed
                && app.package_type != PackageType::Font
                && app.installed_files.iter().any(|f| f == rel_path)
        })
    }

    /// Returns the managed font owning `filename` under `fonts_dir()` (case-insensitive).
    pub fn font_file_owner(&self, filename: &str) -> Option<&CachedApp> {
        self.apps.iter().find(|app| {
            app.managed
                && app.package_type == PackageType::Font
                && app
                    .installed_files
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case(filename))
        })
    }

    /// Returns all managed tool dependencies that were not requested by the user and have no remaining dependents.
    pub fn orphaned_dependencies(&self) -> Vec<CachedApp> {
        self.apps
            .iter()
            .filter(|app| {
                app.managed
                    && app.package_type == PackageType::Tool
                    && !app.installed_on_request
                    && app.required_by.is_empty()
            })
            .cloned()
            .collect()
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn cache_file_path() -> PathBuf {
    paths::cache_file_path()
}

/// Ensures `local/` exists, then writes the update cache as pretty TOML.
pub fn save_cache(cache: &UpdateCache) -> Result<(), String> {
    let path = cache_file_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create cache directory {:?}: {}", parent, e))?;
    }

    let toml_str = toml::to_string_pretty(cache)
        .map_err(|e| format!("Failed to serialise cache: {}", e))?;

    fs::write(&path, toml_str).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            let dir_hint = path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| path.display().to_string());
            format!(
                "Failed to write {}: Permission denied. Directory or file is not writable. Try running: sudo chown -R $(whoami) {}",
                path.display(),
                dir_hint
            )
        } else {
            format!("Failed to write {}: {}", path.display(), e)
        }
    })?;
    Ok(())

}

/// Loads `local/cache.toml`. Returns an error if missing or invalid.
pub fn load_cache() -> Result<UpdateCache, String> {
    load_cache_from(&cache_file_path())
}

/// Loads cache, or an empty one if the file does not exist yet.
pub fn load_cache_or_empty() -> Result<UpdateCache, String> {
    let path = cache_file_path();
    if !path.exists() {
        return Ok(UpdateCache::new(Vec::new()));
    }
    load_cache_from(&path)
}

pub fn load_cache_from(path: &Path) -> Result<UpdateCache, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;

    toml::from_str(&raw).map_err(|e| format!("Failed to parse {}: {}", path.display(), e))
}

/// Apps that have an update, are managed by rpm, and have a download URL ready for the installer.
pub fn pending_upgrades(cache: &UpdateCache) -> Vec<&CachedApp> {
    cache
        .apps
        .iter()
        .filter(|app| app.managed && app.update_available && !app.download_url.is_empty())
        .collect()
}

/// Apps this tool has installed or upgraded (`managed: true`).
pub fn managed_apps(cache: &UpdateCache) -> Vec<&CachedApp> {
    cache.apps.iter().filter(|app| app.managed).collect()
}

/// Look up whether a package of a specific type was previously marked managed.
pub fn was_managed_by_type(name: &str, pkg_type: PackageType) -> bool {
    let clean = name.strip_suffix(".app").unwrap_or(name);
    load_cache_or_empty()
        .ok()
        .and_then(|c| {
            c.apps
                .iter()
                .find(|a| {
                    a.package_type == pkg_type
                        && (a.name.eq_ignore_ascii_case(name) || a.name.eq_ignore_ascii_case(clean))
                })
                .map(|a| a.managed)
        })
        .unwrap_or(false)
}

/// Look up whether an app was previously marked managed (for preserving across `update`).
pub fn was_managed(name: &str) -> bool {
    was_managed_by_type(name, PackageType::App)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pending_upgrades_ignores_unmanaged() {
        let cache = UpdateCache::new(vec![
            CachedApp {
                name: "UnmanagedApp".to_string(),
                local_version: "1.0.0".to_string(),
                remote_version: "2.0.0".to_string(),
                download_url: "https://example.com/app.dmg".to_string(),
                update_available: true,
                managed: false,
                ..Default::default()
            },
            CachedApp {
                name: "ManagedApp".to_string(),
                local_version: "1.0.0".to_string(),
                remote_version: "2.0.0".to_string(),
                download_url: "https://example.com/app2.dmg".to_string(),
                update_available: true,
                managed: true,
                ..Default::default()
            },
            CachedApp {
                name: "UpToDateApp".to_string(),
                local_version: "2.0.0".to_string(),
                remote_version: "2.0.0".to_string(),
                download_url: "https://example.com/app3.dmg".to_string(),
                update_available: false,
                managed: true,
                ..Default::default()
            },
        ]);

        let pending = pending_upgrades(&cache);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].name, "ManagedApp");
    }

    #[test]
    fn test_legacy_cache_toml_deserializes_with_defaults() {
        let legacy_toml = r#"
            updated_at = 1700000000

            [[apps]]
            name = "LibreWolf"
            local_version = "135.0-1"
            remote_version = "135.0-1"
            download_url = "https://example.com/lw.dmg"
            update_available = false
            managed = true
            sha256 = "abc123"
        "#;

        let parsed: UpdateCache = toml::from_str(legacy_toml).unwrap();
        assert_eq!(parsed.apps.len(), 1);
        let entry = &parsed.apps[0];
        assert_eq!(entry.package_type, PackageType::App);
        assert!(entry.installed_on_request);
        assert!(entry.installed_files.is_empty());
        assert!(entry.required_by.is_empty());
        assert!(!entry.is_library_dep);
        assert!(!entry.keg_only);
        assert_eq!(entry.bottle_rebuild, 0);
    }

    #[test]
    fn test_upsert_by_type_keeps_same_name_app_and_tool_distinct() {
        let mut cache = UpdateCache::new(vec![]);
        cache.upsert_by_type(CachedApp {
            name: "emacs".to_string(),
            package_type: PackageType::App,
            local_version: "29.4".to_string(),
            remote_version: "29.4".to_string(),
            managed: true,
            ..Default::default()
        });
        cache.upsert_by_type(CachedApp {
            name: "emacs".to_string(),
            package_type: PackageType::Tool,
            local_version: "29.4".to_string(),
            remote_version: "29.4".to_string(),
            managed: true,
            installed_files: vec!["bin/emacs".to_string()],
            ..Default::default()
        });

        assert_eq!(cache.apps.len(), 2);
        assert_eq!(cache.find_all("emacs").len(), 2);
        assert!(cache.find_by_type("emacs", PackageType::App).is_some());
        assert!(cache.find_by_type("emacs", PackageType::Tool).is_some());
        assert_eq!(
            cache.file_owner("bin/emacs").map(|a| a.name.as_str()),
            Some("emacs")
        );
    }

    #[test]
    fn test_orphaned_dependencies_detection() {
        let cache = UpdateCache::new(vec![
            CachedApp {
                name: "oniguruma".to_string(),
                package_type: PackageType::Tool,
                managed: true,
                installed_on_request: false,
                required_by: vec![],
                is_library_dep: true,
                ..Default::default()
            },
            CachedApp {
                name: "pcre2".to_string(),
                package_type: PackageType::Tool,
                managed: true,
                installed_on_request: false,
                required_by: vec!["ripgrep".to_string()],
                is_library_dep: true,
                ..Default::default()
            },
            CachedApp {
                name: "jq".to_string(),
                package_type: PackageType::Tool,
                managed: true,
                installed_on_request: true,
                required_by: vec![],
                ..Default::default()
            },
        ]);

        let orphans = cache.orphaned_dependencies();
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].name, "oniguruma");
    }

    #[test]
    fn test_config_files_toml_roundtrip() {
        let mut cf = BTreeMap::new();
        cf.insert("etc/demo.conf".to_string(), "deadbeef".to_string());
        let cache = UpdateCache::new(vec![CachedApp {
            name: "demo".to_string(),
            package_type: PackageType::Tool,
            local_version: "1.0.0".to_string(),
            remote_version: "1.0.0".to_string(),
            managed: true,
            installed_files: vec!["bin/demo".to_string()],
            config_files: cf,
            ..Default::default()
        }]);

        let toml_str = toml::to_string_pretty(&cache).expect("UpdateCache TOML serialize failed");
        let parsed: UpdateCache = toml::from_str(&toml_str).expect("UpdateCache TOML parse failed");
        assert_eq!(
            parsed.apps[0].config_files.get("etc/demo.conf").map(String::as_str),
            Some("deadbeef")
        );
    }

    #[test]
    fn test_file_owner_covers_managed_apps_and_tools() {
        let cache = UpdateCache::new(vec![
            CachedApp {
                name: "BetterDisplay".to_string(),
                package_type: PackageType::App,
                managed: true,
                installed_files: vec!["bin/betterdisplaycli".to_string()],
                ..Default::default()
            },
            CachedApp {
                name: "jq".to_string(),
                package_type: PackageType::Tool,
                managed: true,
                installed_files: vec!["bin/jq".to_string()],
                ..Default::default()
            },
            CachedApp {
                name: "UnmanagedApp".to_string(),
                package_type: PackageType::App,
                managed: false,
                installed_files: vec!["bin/ghost".to_string()],
                ..Default::default()
            },
        ]);

        assert_eq!(
            cache.file_owner("bin/betterdisplaycli").map(|a| a.name.as_str()),
            Some("BetterDisplay")
        );
        assert_eq!(
            cache.file_owner("bin/jq").map(|a| a.name.as_str()),
            Some("jq")
        );
        assert!(cache.file_owner("bin/ghost").is_none());
    }

    #[test]
    fn test_font_file_owner_isolated_from_tool_file_owner() {
        let cache = UpdateCache::new(vec![
            CachedApp {
                name: "font-0xproto-nerd-font".to_string(),
                package_type: PackageType::Font,
                managed: true,
                installed_files: vec!["0xProtoNerdFont-Regular.ttf".to_string()],
                ..Default::default()
            },
            CachedApp {
                name: "some-tool".to_string(),
                package_type: PackageType::Tool,
                managed: true,
                installed_files: vec!["bin/some-tool".to_string()],
                ..Default::default()
            },
        ]);

        assert!(cache.file_owner("0xProtoNerdFont-Regular.ttf").is_none());
        assert_eq!(
            cache
                .font_file_owner("0xprotonerdfont-regular.ttf")
                .map(|a| a.name.as_str()),
            Some("font-0xproto-nerd-font")
        );
        assert!(cache.font_file_owner("bin/some-tool").is_none());
    }
}
