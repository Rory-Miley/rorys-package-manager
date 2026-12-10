use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::paths;
use crate::recipe::{LivecheckConfig, PackageType, Recipe, SourceConfig};

/// Homebrew `MacOSVersion::RELEASES` mapping (codename -> major OS version).
pub const MACOS_RELEASES: &[(&str, u32)] = &[
    ("golden_gate", 27),
    ("tahoe", 26),
    ("sequoia", 15),
    ("sonoma", 14),
    ("ventura", 13),
    ("monterey", 12),
    ("big_sur", 11),
    ("catalina", 10),
];

pub fn codename_to_major(codename: &str) -> Option<u32> {
    let clean = codename.trim().trim_start_matches(':').to_ascii_lowercase();
    MACOS_RELEASES
        .iter()
        .find(|(name, _)| *name == clean)
        .map(|(_, ver)| *ver)
}

pub fn detect_host_macos_major() -> u32 {
    if let Ok(out) = Command::new("sw_vers").arg("-productVersion").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            if let Some(first) = s.trim().split('.').next() {
                if let Ok(major) = first.parse::<u32>() {
                    return major;
                }
            }
        }
    }
    // Conservative fallback if sw_vers is unavailable
    15
}

// ============================================================================
// Complete Homebrew Formula JSON API Schema -> TOML Structs
// NOTE: Scalar and Vec<String> fields MUST precede struct/map/Vec<Struct> fields
// in every Serialize struct so `toml::to_string_pretty` never emits ValueAfterTable.
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HomebrewFormulaMetadata {
    pub full_name: String,
    #[serde(default)]
    pub tap: String,
    #[serde(default)]
    pub oldnames: Vec<String>,
    #[serde(default)]
    pub versioned_formulae: Vec<String>,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub version_scheme: u64,
    #[serde(default)]
    pub compatibility_version: Option<u64>,
    #[serde(default)]
    pub autobump: bool,
    #[serde(default)]
    pub no_autobump_message: Option<String>,
    #[serde(default)]
    pub skip_livecheck: bool,
    #[serde(default)]
    pub bottle_disabled: bool,
    #[serde(default)]
    pub pour_bottle_only_if: Option<String>,
    #[serde(default)]
    pub keg_only: bool,
    #[serde(default)]
    pub link_overwrite: Vec<String>,
    #[serde(default)]
    pub caveats: Option<String>,
    #[serde(default)]
    pub post_install_defined: bool,
    #[serde(default)]
    pub tap_git_head: Option<String>,
    #[serde(default)]
    pub ruby_source_path: Option<String>,
    #[serde(default)]
    pub ruby_source_checksum_sha256: Option<String>,

    // Nested tables
    #[serde(default)]
    pub versions: FormulaVersions,
    #[serde(default)]
    pub urls: FormulaUrls,
    #[serde(default)]
    pub bottle: Option<FormulaBottle>,
    #[serde(default)]
    pub dependencies: FormulaDependencies,
    #[serde(default)]
    pub head_dependencies: Option<FormulaHeadDependencies>,
    #[serde(default)]
    pub keg_only_reason: Option<KegOnlyReason>,
    #[serde(default)]
    pub lifecycle: FormulaLifecycle,
    #[serde(default)]
    pub local_patch_checksums: BTreeMap<String, String>,
    #[serde(default)]
    pub service: Option<BTreeMap<String, toml::Value>>,
    #[serde(default)]
    pub variations: BTreeMap<String, BTreeMap<String, toml::Value>>,

    // Array-of-tables
    #[serde(default)]
    pub patches: Vec<FormulaPatch>,
    #[serde(default)]
    pub uses_from_macos: Vec<UsesFromMacosEntry>,
    #[serde(default)]
    pub requirements: Vec<FormulaRequirement>,
    #[serde(default)]
    pub options: Vec<FormulaOption>,
    #[serde(default)]
    pub post_install_steps: Vec<BTreeMap<String, toml::Value>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormulaVersions {
    #[serde(default)]
    pub stable: String,
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub bottle: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormulaUrls {
    #[serde(default)]
    pub stable: Option<FormulaUrlSpec>,
    #[serde(default)]
    pub head: Option<FormulaHeadUrlSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormulaUrlSpec {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub using: Option<String>,
    #[serde(default)]
    pub checksum: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormulaHeadUrlSpec {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub using: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormulaPatch {
    #[serde(default)]
    pub strip: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default, rename = "type")]
    pub patch_type: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormulaBottle {
    #[serde(default)]
    pub rebuild: u64,
    #[serde(default)]
    pub root_url: String,
    #[serde(default)]
    pub files: BTreeMap<String, BottleFile>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BottleFile {
    #[serde(default)]
    pub cellar: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub sha256: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormulaDependencies {
    #[serde(default)]
    pub runtime: Vec<String>,
    #[serde(default)]
    pub build: Vec<String>,
    #[serde(default)]
    pub test: Vec<String>,
    #[serde(default)]
    pub recommended: Vec<String>,
    #[serde(default)]
    pub optional: Vec<String>,
    #[serde(default)]
    pub conflicts_with: Vec<String>,
    #[serde(default)]
    pub conflicts_with_reasons: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormulaHeadDependencies {
    #[serde(default)]
    pub runtime: Vec<String>,
    #[serde(default)]
    pub build: Vec<String>,
    #[serde(default)]
    pub test: Vec<String>,
    #[serde(default)]
    pub recommended: Vec<String>,
    #[serde(default)]
    pub optional: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UsesFromMacosEntry {
    pub name: String,
    #[serde(default)]
    pub contexts: Vec<String>,
    #[serde(default)]
    pub since: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormulaRequirement {
    pub name: String,
    #[serde(default)]
    pub cask: Option<String>,
    #[serde(default)]
    pub download: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub contexts: Vec<String>,
    #[serde(default)]
    pub specs: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct KegOnlyReason {
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub explanation: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormulaLifecycle {
    #[serde(default)]
    pub deprecated: bool,
    #[serde(default)]
    pub deprecation_date: Option<String>,
    #[serde(default)]
    pub deprecation_reason: Option<String>,
    #[serde(default)]
    pub deprecation_replacement_formula: Option<String>,
    #[serde(default)]
    pub deprecation_replacement_cask: Option<String>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub disable_date: Option<String>,
    #[serde(default)]
    pub disable_reason: Option<String>,
    #[serde(default)]
    pub disable_replacement_formula: Option<String>,
    #[serde(default)]
    pub disable_replacement_cask: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FormulaOption {
    pub option: String,
    #[serde(default)]
    pub description: String,
}

// ============================================================================
// JSON <-> TOML Lossless Conversion Helpers
// ============================================================================

/// Recursively converts `serde_json::Value` to `toml::Value`, stripping `null`
/// values (since TOML does not support null).
pub fn json_value_to_toml(val: &serde_json::Value) -> Option<toml::Value> {
    match val {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(b) => Some(toml::Value::Boolean(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(toml::Value::Integer(i))
            } else if let Some(u) = n.as_u64() {
                if u <= i64::MAX as u64 {
                    Some(toml::Value::Integer(u as i64))
                } else {
                    Some(toml::Value::Float(u as f64))
                }
            } else {
                n.as_f64().map(toml::Value::Float)
            }
        }
        serde_json::Value::String(s) => Some(toml::Value::String(s.clone())),
        serde_json::Value::Array(arr) => {
            let items: Vec<toml::Value> = arr.iter().filter_map(json_value_to_toml).collect();
            Some(toml::Value::Array(items))
        }
        serde_json::Value::Object(obj) => {
            let mut tbl = toml::map::Map::new();
            for (k, v) in obj {
                if let Some(tv) = json_value_to_toml(v) {
                    tbl.insert(k.clone(), tv);
                }
            }
            Some(toml::Value::Table(tbl))
        }
    }
}

fn json_object_to_btree(val: &serde_json::Value) -> Option<BTreeMap<String, toml::Value>> {
    let obj = val.as_object()?;
    let mut map = BTreeMap::new();
    for (k, v) in obj {
        if let Some(tv) = json_value_to_toml(v) {
            map.insert(k.clone(), tv);
        }
    }
    Some(map)
}

fn str_vec(val: Option<&serde_json::Value>) -> Vec<String> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn opt_str(val: Option<&serde_json::Value>) -> Option<String> {
    val.and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn parse_uses_from_macos(val: &serde_json::Value) -> Vec<UsesFromMacosEntry> {
    let items = match val.get("uses_from_macos").and_then(|v| v.as_array()) {
        Some(a) => a,
        None => return Vec::new(),
    };
    let bounds = val
        .get("uses_from_macos_bounds")
        .and_then(|v| v.as_array());

    let mut out = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let since = bounds
            .and_then(|b| b.get(idx))
            .and_then(|obj| obj.get("since"))
            .and_then(|s| s.as_str())
            .map(String::from);

        if let Some(name) = item.as_str() {
            out.push(UsesFromMacosEntry {
                name: name.to_string(),
                contexts: Vec::new(),
                since,
            });
        } else if let Some(obj) = item.as_object() {
            for (name, ctx_val) in obj {
                let contexts = if let Some(c) = ctx_val.as_str() {
                    vec![c.to_string()]
                } else if let Some(arr) = ctx_val.as_array() {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                } else {
                    Vec::new()
                };
                out.push(UsesFromMacosEntry {
                    name: name.clone(),
                    contexts,
                    since: since.clone(),
                });
            }
        }
    }
    out
}

/// Parses a Homebrew Formula JSON payload (`formulae.brew.sh/api/formula/<name>.json`)
/// into a complete `Recipe` with `package_type = PackageType::Tool`.
pub fn parse_formula_json_value(val: &serde_json::Value) -> Result<Recipe, String> {
    let name = val
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing 'name' in Homebrew formula JSON".to_string())?
        .to_string();

    let full_name = val
        .get("full_name")
        .and_then(|v| v.as_str())
        .unwrap_or(&name)
        .to_string();

    let aliases = str_vec(val.get("aliases"));
    let homepage = opt_str(val.get("homepage"));
    let description = opt_str(val.get("desc"));
    let license = opt_str(val.get("license"));

    let versions_val = val.get("versions");
    let versions = FormulaVersions {
        stable: versions_val
            .and_then(|v| v.get("stable"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        head: opt_str(versions_val.and_then(|v| v.get("head"))),
        bottle: versions_val
            .and_then(|v| v.get("bottle"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    };

    let urls_val = val.get("urls");
    let stable_url = urls_val.and_then(|u| u.get("stable")).map(|s| FormulaUrlSpec {
        url: s
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        tag: opt_str(s.get("tag")),
        revision: opt_str(s.get("revision")),
        using: opt_str(s.get("using")),
        checksum: opt_str(s.get("checksum")),
    });
    let head_url = urls_val.and_then(|u| u.get("head")).map(|h| FormulaHeadUrlSpec {
        url: h
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        branch: opt_str(h.get("branch")),
        using: opt_str(h.get("using")),
    });

    let bottle = val
        .get("bottle")
        .and_then(|b| b.get("stable"))
        .map(|stable| {
            let mut files = BTreeMap::new();
            if let Some(files_obj) = stable.get("files").and_then(|f| f.as_object()) {
                for (tag, fval) in files_obj {
                    files.insert(
                        tag.clone(),
                        BottleFile {
                            cellar: fval
                                .get("cellar")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            url: fval
                                .get("url")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            sha256: fval
                                .get("sha256")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                        },
                    );
                }
            }
            FormulaBottle {
                rebuild: stable
                    .get("rebuild")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                root_url: stable
                    .get("root_url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                files,
            }
        });

    let conflicts_with = str_vec(val.get("conflicts_with"));
    let dependencies = FormulaDependencies {
        runtime: str_vec(val.get("dependencies")),
        build: str_vec(val.get("build_dependencies")),
        test: str_vec(val.get("test_dependencies")),
        recommended: str_vec(val.get("recommended_dependencies")),
        optional: str_vec(val.get("optional_dependencies")),
        conflicts_with: conflicts_with.clone(),
        conflicts_with_reasons: str_vec(val.get("conflicts_with_reasons")),
    };

    let head_dependencies = val.get("head_dependencies").and_then(|hd| {
        if hd.is_null() {
            None
        } else {
            Some(FormulaHeadDependencies {
                runtime: str_vec(hd.get("dependencies")),
                build: str_vec(hd.get("build_dependencies")),
                test: str_vec(hd.get("test_dependencies")),
                recommended: str_vec(hd.get("recommended_dependencies")),
                optional: str_vec(hd.get("optional_dependencies")),
            })
        }
    });

    let patches = val
        .get("patches")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|p| FormulaPatch {
                    strip: opt_str(p.get("strip")),
                    url: opt_str(p.get("url")),
                    sha256: opt_str(p.get("sha256")),
                    patch_type: opt_str(p.get("type")),
                })
                .collect()
        })
        .unwrap_or_default();

    let mut local_patch_checksums = BTreeMap::new();
    if let Some(obj) = val.get("local_patch_checksums").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                local_patch_checksums.insert(k.clone(), s.to_string());
            }
        }
    }

    let requirements = val
        .get("requirements")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    let rname = r.get("name").and_then(|v| v.as_str())?.to_string();
                    Some(FormulaRequirement {
                        name: rname,
                        cask: opt_str(r.get("cask")),
                        download: opt_str(r.get("download")),
                        version: opt_str(r.get("version")),
                        contexts: str_vec(r.get("contexts")),
                        specs: str_vec(r.get("specs")),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let keg_only = val
        .get("keg_only")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let keg_only_reason = val
        .get("keg_only_reason")
        .filter(|v| v.is_object())
        .map(|kr| KegOnlyReason {
            reason: kr
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            explanation: kr
                .get("explanation")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        });

    let lifecycle = FormulaLifecycle {
        deprecated: val
            .get("deprecated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        deprecation_date: opt_str(val.get("deprecation_date")),
        deprecation_reason: opt_str(val.get("deprecation_reason")),
        deprecation_replacement_formula: opt_str(val.get("deprecation_replacement_formula")),
        deprecation_replacement_cask: opt_str(val.get("deprecation_replacement_cask")),
        disabled: val
            .get("disabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        disable_date: opt_str(val.get("disable_date")),
        disable_reason: opt_str(val.get("disable_reason")),
        disable_replacement_formula: opt_str(val.get("disable_replacement_formula")),
        disable_replacement_cask: opt_str(val.get("disable_replacement_cask")),
    };

    let options = val
        .get("options")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|o| {
                    let opt = o.get("option").and_then(|v| v.as_str())?.to_string();
                    Some(FormulaOption {
                        option: opt,
                        description: o
                            .get("description")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let service = val.get("service").and_then(json_object_to_btree);

    let mut variations = BTreeMap::new();
    if let Some(vars_obj) = val.get("variations").and_then(|v| v.as_object()) {
        for (tag, vval) in vars_obj {
            if let Some(map) = json_object_to_btree(vval) {
                variations.insert(tag.clone(), map);
            }
        }
    }

    let post_install_steps = val
        .get("post_install_steps")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(json_object_to_btree)
                .collect()
        })
        .unwrap_or_default();

    let meta = HomebrewFormulaMetadata {
        full_name,
        tap: val
            .get("tap")
            .and_then(|v| v.as_str())
            .unwrap_or("homebrew/core")
            .to_string(),
        oldnames: str_vec(val.get("oldnames")),
        versioned_formulae: str_vec(val.get("versioned_formulae")),
        revision: val.get("revision").and_then(|v| v.as_u64()).unwrap_or(0),
        version_scheme: val
            .get("version_scheme")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        compatibility_version: val.get("compatibility_version").and_then(|v| v.as_u64()),
        autobump: val
            .get("autobump")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        no_autobump_message: opt_str(val.get("no_autobump_message")),
        skip_livecheck: val
            .get("skip_livecheck")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        bottle_disabled: val
            .get("bottle_disabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        pour_bottle_only_if: opt_str(val.get("pour_bottle_only_if")),
        keg_only,
        link_overwrite: str_vec(val.get("link_overwrite")),
        caveats: opt_str(val.get("caveats")),
        post_install_defined: val
            .get("post_install_defined")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        tap_git_head: opt_str(val.get("tap_git_head")),
        ruby_source_path: opt_str(val.get("ruby_source_path")),
        ruby_source_checksum_sha256: opt_str(
            val.get("ruby_source_checksum").and_then(|c| c.get("sha256")),
        ),
        versions,
        urls: FormulaUrls {
            stable: stable_url,
            head: head_url,
        },
        bottle,
        dependencies,
        head_dependencies,
        keg_only_reason,
        lifecycle,
        local_patch_checksums,
        service,
        variations,
        patches,
        uses_from_macos: parse_uses_from_macos(val),
        requirements,
        options,
        post_install_steps,
    };

    Ok(Recipe {
        name: name.clone(),
        package_type: PackageType::Tool,
        aliases,
        bundle_name: String::new(),
        suite_dir: None,
        extra_bundles: Vec::new(),
        cli_binaries: Vec::new(),
        font_files: Vec::new(),
        homepage,
        description,
        license,
        quarantine_strip: false,
        sha256: None,
        conflicting_applications: conflicts_with,
        origin: Some("homebrew".to_string()),
        track: Some("verified".to_string()),
        source: SourceConfig::HomebrewFormula {
            formula: name.clone(),
        },
        livecheck: LivecheckConfig::HomebrewFormula { formula: name },
        homebrew_formula: Some(meta),
        recipe_path: None,
    })
}

/// Fetches a Homebrew formula from `formulae.brew.sh/api/formula/<name>.json`.
/// Returns `Ok(None)` on HTTP 404 so callers can cleanly disambiguate Formula vs Cask.
pub fn try_fetch_homebrew_formula(query: &str) -> Result<Option<Recipe>, String> {
    let clean = query.trim().to_lowercase();
    let url = format!("https://formulae.brew.sh/api/formula/{}.json", clean);
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;

    let response = client
        .get(&url)
        .header("User-Agent", "rorys-package-manager-cli")
        .send()
        .map_err(|e| format!("Failed to request Homebrew Formula API: {}", e))?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!(
            "Homebrew Formula API returned HTTP status {}: {}",
            response.status(),
            clean
        ));
    }

    let val: serde_json::Value = response
        .json()
        .map_err(|e| format!("Failed to parse Homebrew Formula JSON for '{}': {}", clean, e))?;

    parse_formula_json_value(&val).map(Some)
}

pub fn fetch_homebrew_formula(query: &str) -> Result<Recipe, String> {
    match try_fetch_homebrew_formula(query)? {
        Some(r) => Ok(r),
        None => Err(format!("Homebrew formula '{}' not found (404)", query)),
    }
}

/// Saves a formula `Recipe` to `<recipes_dir>/homebrew/formula/<name>.toml`.
pub fn save_formula_recipe(recipe: &Recipe) -> Result<PathBuf, String> {
    let formula_dir = paths::recipes_dir().join("homebrew").join("formula");
    std::fs::create_dir_all(&formula_dir).map_err(|e| {
        format!(
            "Failed to create formula recipes dir {}: {}",
            formula_dir.display(),
            e
        )
    })?;
    let path = formula_dir.join(format!("{}.toml", recipe.name.to_lowercase()));
    let toml_str = toml::to_string_pretty(recipe)
        .map_err(|e| format!("Failed to serialize formula recipe '{}': {}", recipe.name, e))?;
    std::fs::write(&path, toml_str)
        .map_err(|e| format!("Failed to write formula recipe {}: {}", path.display(), e))?;
    Ok(path)
}

// ============================================================================
// Bottle Selection, Version Formatting & Variation-Aware Dependencies
// ============================================================================

/// Returns Homebrew's bottle `pkg_version`: `<stable>_<revision>` when `revision > 0`, else `<stable>`.
pub fn pkg_version(meta: &HomebrewFormulaMetadata) -> String {
    if meta.revision > 0 {
        format!("{}_{}", meta.versions.stable, meta.revision)
    } else {
        meta.versions.stable.clone()
    }
}

/// Selects the best matching pre-compiled macOS bottle for `(macos_major, arch)`,
/// walking downward through older macOS releases on the same architecture and finally `all`.
pub fn select_bottle_for_host<'a>(
    meta: &'a HomebrewFormulaMetadata,
    macos_major: u32,
    arch: &str,
) -> Result<(&'a str, &'a BottleFile), String> {
    let name = &meta.full_name;
    if meta.bottle_disabled || !meta.versions.bottle {
        return Err(format!(
            "Tool '{}' does not provide a pre-compiled macOS binary (no bottle available).",
            name
        ));
    }

    if meta.pour_bottle_only_if.as_deref() == Some("default_prefix") {
        return Err(format!(
            "Tool '{}' has a non-relocatable bottle (pour_bottle_only_if = \"default_prefix\") and cannot be installed into rpm's prefix.",
            name
        ));
    }

    let bottle = meta.bottle.as_ref().ok_or_else(|| {
        format!(
            "Tool '{}' does not provide a pre-compiled macOS binary (missing bottle metadata).",
            name
        )
    })?;

    if bottle.files.is_empty() {
        return Err(format!(
            "Tool '{}' does not provide a pre-compiled macOS binary (no bottle files listed).",
            name
        ));
    }

    // Walk macOS codenames from host OS downward
    for &(codename, os_ver) in MACOS_RELEASES {
        if os_ver > macos_major {
            continue;
        }
        let candidate_tag = if arch == "arm64" {
            format!("arm64_{}", codename)
        } else {
            codename.to_string()
        };
        if let Some((k, v)) = bottle.files.get_key_value(&candidate_tag) {
            return Ok((k.as_str(), v));
        }
    }

    // Architecture-independent bottle
    if let Some((k, v)) = bottle.files.get_key_value("all") {
        return Ok((k.as_str(), v));
    }

    Err(format!(
        "Tool '{}' does not provide a pre-compiled macOS binary for {} (macOS {}).",
        name, arch, macos_major
    ))
}

/// Computes effective runtime dependencies for `(host_tag, macos_major)`,
/// applying per-tag `variations` overrides and `uses_from_macos_bounds`.
pub fn effective_runtime_dependencies(
    meta: &HomebrewFormulaMetadata,
    host_tag: &str,
    macos_major: u32,
) -> Vec<String> {
    let mut deps = if let Some(var_map) = meta.variations.get(host_tag) {
        if let Some(toml::Value::Array(arr)) = var_map.get("dependencies") {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        } else {
            meta.dependencies.runtime.clone()
        }
    } else {
        meta.dependencies.runtime.clone()
    };

    // Evaluate uses_from_macos (skip build/test-only; include runtime only if macOS is older than `since`)
    for entry in &meta.uses_from_macos {
        let is_build_or_test_only = !entry.contexts.is_empty()
            && entry
                .contexts
                .iter()
                .all(|c| c.eq_ignore_ascii_case("build") || c.eq_ignore_ascii_case("test"));
        if is_build_or_test_only {
            continue;
        }
        if let Some(ref since) = entry.since {
            if let Some(req_major) = codename_to_major(since) {
                if macos_major < req_major && !deps.iter().any(|d| d == &entry.name) {
                    deps.push(entry.name.clone());
                }
            }
        }
    }

    // Deduplicate while preserving order
    let mut seen = HashSet::new();
    deps.retain(|d| seen.insert(d.clone()));
    deps
}

// ============================================================================
// Transitive Runtime Dependency Graph Resolution
// ============================================================================

#[derive(Debug, Clone)]
pub struct ResolvedFormulaNode {
    pub recipe: Recipe,
    pub pkg_version: String,
    pub bottle_tag: String,
    pub bottle_file: BottleFile,
    pub requested: bool,
    pub required_by: Vec<String>,
}

/// Resolves all transitive runtime dependencies for `roots` in topological order
/// (dependencies before dependents), validating macOS bottle availability for every node.
pub fn resolve_dependency_graph<F>(
    roots: &[Recipe],
    macos_major: u32,
    arch: &str,
    mut fetch_dep: F,
) -> Result<Vec<ResolvedFormulaNode>, String>
where
    F: FnMut(&str) -> Result<Recipe, String>,
{
    let mut ordered: Vec<ResolvedFormulaNode> = Vec::new();
    let mut name_to_idx: HashMap<String, usize> = HashMap::new();
    let mut visiting: HashSet<String> = HashSet::new();
    let mut root_names: HashSet<String> = HashSet::new();
    for r in roots {
        root_names.insert(r.name.to_lowercase());
    }

    #[allow(clippy::too_many_arguments)]
    fn dfs<F>(
        recipe: Recipe,
        parent: Option<&str>,
        macos_major: u32,
        arch: &str,
        root_names: &HashSet<String>,
        visiting: &mut HashSet<String>,
        name_to_idx: &mut HashMap<String, usize>,
        ordered: &mut Vec<ResolvedFormulaNode>,
        fetch_dep: &mut F,
    ) -> Result<(), String>
    where
        F: FnMut(&str) -> Result<Recipe, String>,
    {
        let key = recipe.name.to_lowercase();
        if visiting.contains(&key) {
            return Err(format!(
                "Circular dependency detected involving '{}'.",
                recipe.name
            ));
        }

        if let Some(&idx) = name_to_idx.get(&key) {
            if let Some(p) = parent {
                if !ordered[idx]
                    .required_by
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(p))
                {
                    ordered[idx].required_by.push(p.to_string());
                }
            }
            if root_names.contains(&key) {
                ordered[idx].requested = true;
            }
            return Ok(());
        }

        let (tag, bottle_file) = {
            let meta = recipe.homebrew_formula.as_ref().ok_or_else(|| {
                format!(
                    "Tool recipe '{}' is missing [homebrew_formula] metadata.",
                    recipe.name
                )
            })?;
            let (t, bf) = select_bottle_for_host(meta, macos_major, arch)?;
            let pver = pkg_version(meta);
            let deps = effective_runtime_dependencies(meta, t, macos_major);
            ((t.to_string(), bf.clone()), (pver, deps))
        };
        let ((tag, bottle_file), (pver, deps)) = (tag, bottle_file);

        visiting.insert(key.clone());
        for dep_name in deps {
            if let Some(&idx) = name_to_idx.get(&dep_name.to_lowercase()) {
                if !ordered[idx]
                    .required_by
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(&recipe.name))
                {
                    ordered[idx].required_by.push(recipe.name.clone());
                }
                continue;
            }
            let dep_recipe = fetch_dep(&dep_name)?;
            dfs(
                dep_recipe,
                Some(&recipe.name),
                macos_major,
                arch,
                root_names,
                visiting,
                name_to_idx,
                ordered,
                fetch_dep,
            )?;
        }
        visiting.remove(&key);

        let mut required_by = Vec::new();
        if let Some(p) = parent {
            required_by.push(p.to_string());
        }

        let idx = ordered.len();
        name_to_idx.insert(key.clone(), idx);
        ordered.push(ResolvedFormulaNode {
            recipe,
            pkg_version: pver,
            bottle_tag: tag,
            bottle_file,
            requested: root_names.contains(&key),
            required_by,
        });

        Ok(())
    }

    for root in roots {
        dfs(
            root.clone(),
            None,
            macos_major,
            arch,
            &root_names,
            &mut visiting,
            &mut name_to_idx,
            &mut ordered,
            &mut fetch_dep,
        )?;
    }

    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_full_formula_json() -> serde_json::Value {
        serde_json::from_str(
            r#"{
            "name": "jq",
            "full_name": "jq",
            "tap": "homebrew/core",
            "oldnames": ["jq-old"],
            "aliases": ["jq-cli"],
            "versioned_formulae": ["jq@1.6"],
            "desc": "Lightweight and flexible command-line JSON processor",
            "license": "MIT",
            "homepage": "https://jqlang.org/",
            "versions": { "stable": "1.7.1", "head": "HEAD", "bottle": true },
            "urls": {
                "stable": {
                    "url": "https://github.com/jqlang/jq/releases/download/jq-1.7.1/jq-1.7.1.tar.gz",
                    "tag": null,
                    "revision": null,
                    "using": null,
                    "checksum": "abc123"
                },
                "head": {
                    "url": "https://github.com/jqlang/jq.git",
                    "branch": "master",
                    "using": null
                }
            },
            "revision": 1,
            "version_scheme": 0,
            "compatibility_version": 1,
            "autobump": true,
            "no_autobump_message": null,
            "skip_livecheck": false,
            "bottle": {
                "stable": {
                    "rebuild": 2,
                    "root_url": "https://ghcr.io/v2/homebrew/core",
                    "files": {
                        "arm64_sequoia": {
                            "cellar": ":any",
                            "url": "https://ghcr.io/v2/homebrew/core/jq/blobs/sha256:1111",
                            "sha256": "1111"
                        },
                        "sonoma": {
                            "cellar": ":any",
                            "url": "https://ghcr.io/v2/homebrew/core/jq/blobs/sha256:2222",
                            "sha256": "2222"
                        },
                        "x86_64_linux": {
                            "cellar": ":any_skip_relocation",
                            "url": "https://ghcr.io/v2/homebrew/core/jq/blobs/sha256:3333",
                            "sha256": "3333"
                        }
                    }
                }
            },
            "bottle_disabled": false,
            "pour_bottle_only_if": null,
            "keg_only": false,
            "keg_only_reason": null,
            "options": [{ "option": "--with-demo", "description": "Demo option" }],
            "build_dependencies": ["autoconf", "automake"],
            "dependencies": ["oniguruma"],
            "test_dependencies": [],
            "recommended_dependencies": [],
            "optional_dependencies": [],
            "uses_from_macos": ["zlib", { "bison": "build" }, { "libffi": ["build", "test"] }, "python"],
            "uses_from_macos_bounds": [{ "since": "catalina" }, {}, {}, { "since": "tahoe" }],
            "requirements": [{
                "name": "macos",
                "cask": null,
                "download": null,
                "version": "12",
                "contexts": [],
                "specs": ["stable", "head"]
            }],
            "conflicts_with": ["jq-legacy"],
            "conflicts_with_reasons": ["both install bin/jq"],
            "link_overwrite": ["share/doc/jq"],
            "caveats": "Run jq --help",
            "post_install_defined": true,
            "post_install_steps": [
                {
                    "type": "symlink",
                    "source": { "path": "{{etc}}/ca-certificates/cert.pem" },
                    "target": { "path": "{{pkgetc}}/cert.pem" },
                    "force": true
                }
            ],
            "service": {
                "run": ["/opt/homebrew/opt/jq/bin/jq"],
                "run_type": "immediate",
                "keep_alive": { "always": true },
                "working_dir": null
            },
            "patches": [{ "strip": "p1", "url": "https://example.com/a.patch", "sha256": "dead", "type": "patch" }],
            "local_patch_checksums": { "fix.patch": "beef" },
            "head_dependencies": {
                "dependencies": ["oniguruma"],
                "build_dependencies": ["cmake"],
                "test_dependencies": [],
                "recommended_dependencies": [],
                "optional_dependencies": []
            },
            "variations": {
                "sonoma": {
                    "dependencies": ["oniguruma", "gettext"]
                }
            },
            "tap_git_head": "deadbeef",
            "ruby_source_path": "Formula/j/jq.rb",
            "ruby_source_checksum": { "sha256": "cafebabe" },
            "deprecated": false,
            "disabled": false
        }"#,
        )
        .unwrap()
    }

    #[test]
    fn test_full_formula_json_to_toml_roundtrip() {
        let json = sample_full_formula_json();
        let recipe = parse_formula_json_value(&json).unwrap();

        assert_eq!(recipe.name, "jq");
        assert_eq!(recipe.package_type, PackageType::Tool);
        assert!(!recipe.quarantine_strip);
        assert!(recipe.matches("jq-old"));
        assert!(recipe.matches("jq-cli"));
        assert_eq!(recipe.license.as_deref(), Some("MIT"));
        assert_eq!(recipe.conflicting_applications, vec!["jq-legacy"]);

        let toml_str = toml::to_string_pretty(&recipe).expect("TOML serialization must succeed");
        let reparsed: Recipe = toml::from_str(&toml_str).expect("TOML deserialization must succeed");

        assert_eq!(reparsed.name, "jq");
        assert_eq!(reparsed.package_type, PackageType::Tool);
        assert!(!reparsed.quarantine_strip);
        let meta = reparsed.homebrew_formula.as_ref().unwrap();
        assert_eq!(meta.revision, 1);
        assert_eq!(pkg_version(meta), "1.7.1_1");
        assert_eq!(meta.dependencies.runtime, vec!["oniguruma"]);
        assert_eq!(meta.dependencies.build, vec!["autoconf", "automake"]);
        assert_eq!(meta.dependencies.conflicts_with_reasons, vec!["both install bin/jq"]);
        assert_eq!(meta.link_overwrite, vec!["share/doc/jq"]);
        assert_eq!(meta.uses_from_macos.len(), 4);
        assert_eq!(meta.uses_from_macos[1].contexts, vec!["build"]);
        assert_eq!(meta.uses_from_macos[3].since.as_deref(), Some("tahoe"));
        assert_eq!(meta.patches.len(), 1);
        assert_eq!(meta.post_install_steps.len(), 1);
        assert!(meta.service.is_some());
        assert!(meta.variations.contains_key("sonoma"));
        assert_eq!(meta.ruby_source_checksum_sha256.as_deref(), Some("cafebabe"));
    }

    #[test]
    fn test_bottle_selection_downward_fallback_and_guards() {
        let json = sample_full_formula_json();
        let recipe = parse_formula_json_value(&json).unwrap();
        let meta = recipe.homebrew_formula.as_ref().unwrap();

        // Host macOS 26 (tahoe) arm64 falls back to arm64_sequoia
        let (tag, file) = select_bottle_for_host(meta, 26, "arm64").unwrap();
        assert_eq!(tag, "arm64_sequoia");
        assert_eq!(file.sha256, "1111");

        // Host macOS 15 (sequoia) x86_64 falls back to sonoma
        let (tag_x86, file_x86) = select_bottle_for_host(meta, 15, "x86_64").unwrap();
        assert_eq!(tag_x86, "sonoma");
        assert_eq!(file_x86.sha256, "2222");

        // Host macOS 12 (monterey) x86_64 cannot use newer sonoma bottle
        assert!(select_bottle_for_host(meta, 12, "x86_64").is_err());

        // Linux-only bottle rejected
        let mut linux_only = meta.clone();
        linux_only
            .bottle
            .as_mut()
            .unwrap()
            .files
            .retain(|k, _| k.ends_with("_linux"));
        let err = select_bottle_for_host(&linux_only, 26, "arm64").unwrap_err();
        assert!(err.contains("does not provide a pre-compiled macOS binary"));

        // `all` bottle matches any macOS
        let mut all_only = meta.clone();
        all_only.bottle.as_mut().unwrap().files.clear();
        all_only.bottle.as_mut().unwrap().files.insert(
            "all".to_string(),
            BottleFile {
                cellar: ":any_skip_relocation".to_string(),
                url: "https://ghcr.io/v2/homebrew/core/ca/blobs/sha256:9999".to_string(),
                sha256: "9999".to_string(),
            },
        );
        let (tag_all, _) = select_bottle_for_host(&all_only, 13, "arm64").unwrap();
        assert_eq!(tag_all, "all");

        // pour_bottle_only_if == "default_prefix" rejected
        let mut default_prefix = meta.clone();
        default_prefix.pour_bottle_only_if = Some("default_prefix".to_string());
        assert!(select_bottle_for_host(&default_prefix, 26, "arm64").is_err());

        // versions.bottle == false rejected
        let mut no_bottle = meta.clone();
        no_bottle.versions.bottle = false;
        assert!(select_bottle_for_host(&no_bottle, 26, "arm64").is_err());
    }

    #[test]
    fn test_effective_runtime_deps_variations_and_uses_from_macos() {
        let json = sample_full_formula_json();
        let recipe = parse_formula_json_value(&json).unwrap();
        let meta = recipe.homebrew_formula.as_ref().unwrap();

        // On sequoia (15), python `since: tahoe` (26) is NOT provided by OS -> included!
        // zlib `since: catalina` (10) IS provided by OS -> excluded.
        // bison (`build`) & libffi (`build`, `test`) -> excluded.
        let seq_deps = effective_runtime_dependencies(meta, "arm64_sequoia", 15);
        assert_eq!(seq_deps, vec!["oniguruma", "python"]);

        // On sonoma (14) tag, variation overrides dependencies to ["oniguruma", "gettext"],
        // plus `python` (`since: tahoe` = 26) is still included because 14 < 26.
        let son_deps = effective_runtime_dependencies(meta, "sonoma", 14);
        assert_eq!(son_deps, vec!["oniguruma", "gettext", "python"]);

        // On tahoe (26), python `since: tahoe` IS provided by OS -> excluded.
        let tahoe_deps = effective_runtime_dependencies(meta, "arm64_sequoia", 26);
        assert_eq!(tahoe_deps, vec!["oniguruma"]);
    }

    #[test]
    fn test_dependency_graph_topological_diamond_and_cycle() {
        let make_formula = |name: &str, deps: Vec<&str>| -> Recipe {
            let val = serde_json::json!({
                "name": name,
                "full_name": name,
                "versions": { "stable": "1.0.0", "bottle": true },
                "dependencies": deps,
                "bottle": {
                    "stable": {
                        "rebuild": 0,
                        "root_url": "https://ghcr.io/v2/homebrew/core",
                        "files": {
                            "all": {
                                "cellar": ":any",
                                "url": format!("https://ghcr.io/v2/homebrew/core/{}/blobs/sha256:aa", name),
                                "sha256": "aa"
                            }
                        }
                    }
                }
            });
            parse_formula_json_value(&val).unwrap()
        };

        // Diamond: root -> [a, b], a -> [shared], b -> [shared]
        let root = make_formula("root", vec!["a", "b"]);
        let map: HashMap<&str, Recipe> = [
            ("a", make_formula("a", vec!["shared"])),
            ("b", make_formula("b", vec!["shared"])),
            ("shared", make_formula("shared", vec![])),
        ]
        .into_iter()
        .collect();

        let nodes = resolve_dependency_graph(&[root], 26, "arm64", |dep| {
            map.get(dep).cloned().ok_or_else(|| format!("missing {}", dep))
        })
        .unwrap();

        let names: Vec<&str> = nodes.iter().map(|n| n.recipe.name.as_str()).collect();
        assert_eq!(names, vec!["shared", "a", "b", "root"]);
        assert!(!nodes[0].requested);
        assert_eq!(nodes[0].required_by, vec!["a", "b"]);
        assert!(nodes[3].requested);

        // Cycle: x -> y -> x
        let x = make_formula("x", vec!["y"]);
        let y = make_formula("y", vec!["x"]);
        let cyc_err = resolve_dependency_graph(&[x.clone()], 26, "arm64", |dep| {
            if dep == "y" { Ok(y.clone()) } else { Ok(x.clone()) }
        })
        .unwrap_err();
        assert!(cyc_err.contains("Circular dependency"));
    }
}
