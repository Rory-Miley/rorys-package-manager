use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

use crate::cache::{self, CachedApp, UpdateCache};
use crate::formula::HomebrewFormulaMetadata;
use crate::local;
use crate::paths;
use crate::recipe::{self, PackageType, Recipe};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BottleKind {
    CliTool,
    LibraryDep,
    KegOnlyTool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MachoLinkage {
    pub id: Option<String>,
    pub dylibs: Vec<String>,
    pub rpaths: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RelocationContext {
    pub prefix_abs: PathBuf,
    pub self_name: String,
    pub self_pkg_ver: String,
    pub self_root_abs: PathBuf,
    pub dep_roots_abs: HashMap<String, PathBuf>,
    pub dep_opt_abs: HashMap<String, PathBuf>,
    pub patch_binary_prefixes: bool,
}

#[derive(Debug, Clone)]
pub struct InstalledToolRecord {
    pub install_root_rel: Option<String>,
    pub installed_files: Vec<String>,
    pub config_files: BTreeMap<String, String>,
    pub is_library_dep: bool,
    pub keg_only: bool,
}

// ============================================================================
// Bottle Extraction & Classification
// ============================================================================

/// Extracts a `.tar.gz` Homebrew bottle tarball into `extract_dir` and locates `<name>/<pkg_ver>`.
pub fn extract_bottle_tarball(
    archive: &Path,
    extract_dir: &Path,
    expected_name: &str,
    expected_pkg_ver: &str,
) -> Result<PathBuf, String> {
    let _ = fs::remove_dir_all(extract_dir);
    fs::create_dir_all(extract_dir)
        .map_err(|e| format!("Failed to create bottle extract dir: {}", e))?;

    let output = Command::new("tar")
        .args([
            "-xzf",
            archive.to_str().unwrap_or_default(),
            "-C",
            extract_dir.to_str().unwrap_or_default(),
        ])
        .output()
        .map_err(|e| format!("Failed to run tar on bottle: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("tar failed extracting bottle: {}", stderr.trim()));
    }

    let preferred = extract_dir.join(expected_name).join(expected_pkg_ver);
    if preferred.is_dir() {
        return Ok(preferred);
    }

    // Fallback: inspect <extract_dir>/<pkg_dir>/<ver_dir>
    if let Ok(top_entries) = fs::read_dir(extract_dir) {
        for top in top_entries.flatten() {
            let top_path = top.path();
            if top_path.is_dir() {
                if let Ok(sub_entries) = fs::read_dir(&top_path) {
                    for sub in sub_entries.flatten() {
                        let sub_path = sub.path();
                        if sub_path.is_dir() {
                            return Ok(sub_path);
                        }
                    }
                }
            }
        }
    }

    Err(format!(
        "Could not locate bottle root '{}/{}' inside {}",
        expected_name,
        expected_pkg_ver,
        archive.display()
    ))
}

fn dir_has_dylibs(lib_dir: &Path) -> bool {
    if !lib_dir.is_dir() {
        return false;
    }
    if let Ok(entries) = fs::read_dir(lib_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".dylib") {
                return true;
            }
        }
    }
    false
}

fn dir_has_non_config_bin(bin_dir: &Path) -> bool {
    if !bin_dir.is_dir() {
        return false;
    }
    if let Ok(entries) = fs::read_dir(bin_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if !name.ends_with("-config") {
                return true;
            }
        }
    }
    false
}

/// Classifies an extracted bottle root as `KegOnlyTool`, `LibraryDep`, or `CliTool`.
pub fn classify_bottle_root(
    bottle_root: &Path,
    is_requested: bool,
    is_keg_only: bool,
) -> BottleKind {
    if is_keg_only {
        return BottleKind::KegOnlyTool;
    }
    let has_dylibs = dir_has_dylibs(&bottle_root.join("lib"));
    let has_real_bins = dir_has_non_config_bin(&bottle_root.join("bin"))
        || dir_has_non_config_bin(&bottle_root.join("sbin"));

    if has_dylibs && (!is_requested || !has_real_bins) {
        BottleKind::LibraryDep
    } else {
        BottleKind::CliTool
    }
}

// ============================================================================
// Mach-O Detection, Parsing, Relocation & Ad-Hoc Code Signing
// ============================================================================

/// Returns true if `path` is a regular file with a Mach-O or Fat/Universal Mach-O header.
pub fn is_macho_file(path: &Path) -> bool {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return false,
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() < 8 {
        return false;
    }

    let mut f = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut header = [0u8; 8];
    if f.read_exact(&mut header).is_err() {
        return false;
    }

    let magic_be = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let magic_le = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);

    // 32/64-bit Mach-O magics
    if matches!(
        magic_be,
        0xfeed_face | 0xcefa_edfe | 0xfeed_facf | 0xcffa_edfe
    ) || matches!(
        magic_le,
        0xfeed_face | 0xcefa_edfe | 0xfeed_facf | 0xcffa_edfe
    ) {
        return true;
    }

    // Fat/Universal Mach-O (0xcafebabe). Distinguish from Java .class files by checking nfat_arch <= 20.
    if magic_be == 0xcafe_babe || magic_be == 0xbeba_feca {
        let nfat = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        return (1..=20).contains(&nfat);
    }

    false
}

/// Parses `otool -l` output into `LC_ID_DYLIB`, `LC_LOAD_*_DYLIB`/`LC_REEXPORT_DYLIB`, and `LC_RPATH`.
pub fn parse_otool_l_output(stdout: &str) -> MachoLinkage {
    let mut linkage = MachoLinkage::default();
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        None,
        IdDylib,
        LoadDylib,
        Rpath,
    }
    let mut current = Section::None;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.starts_with("Load command ") {
            current = Section::None;
            continue;
        }
        if let Some(cmd) = line.strip_prefix("cmd ") {
            let cmd = cmd.trim();
            current = match cmd {
                "LC_ID_DYLIB" => Section::IdDylib,
                "LC_LOAD_DYLIB" | "LC_LOAD_WEAK_DYLIB" | "LC_REEXPORT_DYLIB" => Section::LoadDylib,
                "LC_RPATH" => Section::Rpath,
                _ => Section::None,
            };
            continue;
        }

        if current == Section::IdDylib || current == Section::LoadDylib {
            if let Some(rest) = line.strip_prefix("name ") {
                let path = rest
                    .rsplit_once(" (offset")
                    .map(|(p, _)| p)
                    .unwrap_or(rest)
                    .trim()
                    .to_string();
                if !path.is_empty() {
                    if current == Section::IdDylib {
                        linkage.id = Some(path);
                    } else if !linkage.dylibs.contains(&path) {
                        linkage.dylibs.push(path);
                    }
                }
                current = Section::None;
            }
        } else if current == Section::Rpath {
            if let Some(rest) = line.strip_prefix("path ") {
                let path = rest
                    .rsplit_once(" (offset")
                    .map(|(p, _)| p)
                    .unwrap_or(rest)
                    .trim()
                    .to_string();
                if !path.is_empty() && !linkage.rpaths.contains(&path) {
                    linkage.rpaths.push(path);
                }
                current = Section::None;
            }
        }
    }

    linkage
}

fn resolve_pkg_root_for<'a>(
    pkg: &str,
    ctx: &'a RelocationContext,
    prefer_short_opt: bool,
) -> PathBuf {
    let lower = pkg.to_lowercase();
    if lower == ctx.self_name.to_lowercase() {
        if prefer_short_opt {
            return ctx.prefix_abs.join("opt").join(&ctx.self_name);
        }
        return ctx.self_root_abs.clone();
    }
    if prefer_short_opt {
        if let Some(opt_p) = ctx.dep_opt_abs.get(&lower) {
            return opt_p.clone();
        }
        return ctx.prefix_abs.join("opt").join(pkg);
    }
    if let Some(dep_p) = ctx.dep_roots_abs.get(&lower) {
        return dep_p.clone();
    }
    ctx.prefix_abs.join("opt").join(pkg)
}

/// Rewrites Homebrew placeholders and hardcoded `/opt/homebrew` or `/usr/local` paths
/// inside Mach-O load commands into rpm's prefix/deps/pkg layout.
pub fn compute_relocated_path(
    old_path: &str,
    ctx: &RelocationContext,
    prefer_short_opt: bool,
) -> Option<String> {
    // 1. @@HOMEBREW_CELLAR@@/<pkg>/<ver>/<rest>
    if let Some(after) = old_path.strip_prefix("@@HOMEBREW_CELLAR@@/") {
        let mut parts = after.splitn(3, '/');
        if let (Some(pkg), Some(_ver), rest_opt) = (parts.next(), parts.next(), parts.next()) {
            let root = resolve_pkg_root_for(pkg, ctx, prefer_short_opt);
            return Some(match rest_opt {
                Some(rest) if !rest.is_empty() => root.join(rest).to_string_lossy().to_string(),
                _ => root.to_string_lossy().to_string(),
            });
        }
    }

    // 2. @@HOMEBREW_PREFIX@@/...
    if let Some(after) = old_path.strip_prefix("@@HOMEBREW_PREFIX@@/") {
        if let Some(opt_after) = after.strip_prefix("opt/") {
            let mut parts = opt_after.splitn(2, '/');
            if let Some(pkg) = parts.next() {
                let root = resolve_pkg_root_for(pkg, ctx, prefer_short_opt);
                return Some(match parts.next() {
                    Some(rest) if !rest.is_empty() => root.join(rest).to_string_lossy().to_string(),
                    _ => root.to_string_lossy().to_string(),
                });
            }
        }
        if let Some(cellar_after) = after.strip_prefix("Cellar/") {
            let mut parts = cellar_after.splitn(3, '/');
            if let (Some(pkg), Some(_ver), rest_opt) = (parts.next(), parts.next(), parts.next()) {
                let root = resolve_pkg_root_for(pkg, ctx, prefer_short_opt);
                return Some(match rest_opt {
                    Some(rest) if !rest.is_empty() => {
                        root.join(rest).to_string_lossy().to_string()
                    }
                    _ => root.to_string_lossy().to_string(),
                });
            }
        }
        return Some(ctx.prefix_abs.join(after).to_string_lossy().to_string());
    }

    // 3. @@HOMEBREW_REPOSITORY@@ / @@HOMEBREW_LIBRARY@@
    for marker in ["@@HOMEBREW_REPOSITORY@@/", "@@HOMEBREW_LIBRARY@@/"] {
        if let Some(after) = old_path.strip_prefix(marker) {
            return Some(ctx.prefix_abs.join(after).to_string_lossy().to_string());
        }
    }

    // 4. Literal /opt/homebrew/... or /usr/local/... prefixes
    for hb_prefix in ["/opt/homebrew/", "/usr/local/"] {
        if let Some(after) = old_path.strip_prefix(hb_prefix) {
            if let Some(opt_after) = after.strip_prefix("opt/") {
                let mut parts = opt_after.splitn(2, '/');
                if let Some(pkg) = parts.next() {
                    let root = resolve_pkg_root_for(pkg, ctx, prefer_short_opt);
                    return Some(match parts.next() {
                        Some(rest) if !rest.is_empty() => {
                            root.join(rest).to_string_lossy().to_string()
                        }
                        _ => root.to_string_lossy().to_string(),
                    });
                }
            }
            if let Some(cellar_after) = after.strip_prefix("Cellar/") {
                let mut parts = cellar_after.splitn(3, '/');
                if let (Some(pkg), Some(_ver), rest_opt) = (parts.next(), parts.next(), parts.next())
                {
                    let root = resolve_pkg_root_for(pkg, ctx, prefer_short_opt);
                    return Some(match rest_opt {
                        Some(rest) if !rest.is_empty() => {
                            root.join(rest).to_string_lossy().to_string()
                        }
                        _ => root.to_string_lossy().to_string(),
                    });
                }
            }
            // Only rewrite known Homebrew subdirectories under /usr/local/ or /opt/homebrew/
            let known_subs = [
                "lib/",
                "bin/",
                "sbin/",
                "share/",
                "etc/",
                "var/",
                "include/",
                "Frameworks/",
            ];
            if known_subs.iter().any(|s| after.starts_with(s)) {
                return Some(ctx.prefix_abs.join(after).to_string_lossy().to_string());
            }
        }
    }

    None
}

struct PermissionGuard {
    path: PathBuf,
    original_mode: Option<u32>,
}

impl PermissionGuard {
    fn make_writable(path: &Path) -> Result<Self, String> {
        let meta = fs::metadata(path)
            .map_err(|e| format!("Failed to stat {}: {}", path.display(), e))?;
        let orig = meta.permissions().mode();
        if orig & 0o200 == 0 {
            let mut perms = meta.permissions();
            perms.set_mode(orig | 0o200);
            fs::set_permissions(path, perms)
                .map_err(|e| format!("Failed to chmod u+w {}: {}", path.display(), e))?;
            Ok(Self {
                path: path.to_path_buf(),
                original_mode: Some(orig),
            })
        } else {
            Ok(Self {
                path: path.to_path_buf(),
                original_mode: None,
            })
        }
    }
}

impl Drop for PermissionGuard {
    fn drop(&mut self) {
        if let Some(mode) = self.original_mode {
            if let Ok(meta) = fs::metadata(&self.path) {
                let mut perms = meta.permissions();
                perms.set_mode(mode);
                let _ = fs::set_permissions(&self.path, perms);
            }
        }
    }
}

fn run_install_name_tool(args: &[&str], file: &Path) -> Result<(), String> {
    let out = Command::new("install_name_tool")
        .args(args)
        .arg(file)
        .output()
        .map_err(|e| format!("Failed to run install_name_tool: {}", e))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Relocates Mach-O load commands in `path` via `install_name_tool` and ad-hoc signs via `codesign`.
pub fn relocate_macho_file(path: &Path, ctx: &RelocationContext) -> Result<bool, String> {
    let otool_out = Command::new("otool")
        .args(["-l", path.to_str().unwrap_or_default()])
        .output()
        .map_err(|e| format!("Failed to run otool on {}: {}", path.display(), e))?;

    if !otool_out.status.success() {
        return Err(format!(
            "otool failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&otool_out.stderr).trim()
        ));
    }

    let linkage = parse_otool_l_output(&String::from_utf8_lossy(&otool_out.stdout));

    let id_change = linkage
        .id
        .as_deref()
        .and_then(|old| compute_relocated_path(old, ctx, false).map(|new_p| (old, new_p)));

    let dylib_changes: Vec<(&str, String, String)> = linkage
        .dylibs
        .iter()
        .filter_map(|old| {
            let primary = compute_relocated_path(old, ctx, false)?;
            let fallback = compute_relocated_path(old, ctx, true).unwrap_or_else(|| primary.clone());
            Some((old.as_str(), primary, fallback))
        })
        .collect();

    let rpath_changes: Vec<(&str, String, String)> = linkage
        .rpaths
        .iter()
        .filter_map(|old| {
            let primary = compute_relocated_path(old, ctx, false)?;
            let fallback = compute_relocated_path(old, ctx, true).unwrap_or_else(|| primary.clone());
            Some((old.as_str(), primary, fallback))
        })
        .collect();

    if id_change.is_none() && dylib_changes.is_empty() && rpath_changes.is_empty() {
        return Ok(false);
    }

    let _guard = PermissionGuard::make_writable(path)?;

    if let Some((old_id, new_id)) = &id_change {
        if let Err(err) = run_install_name_tool(&["-id", new_id], path) {
            if let Some(short_id) = compute_relocated_path(old_id, ctx, true) {
                run_install_name_tool(&["-id", &short_id], path).map_err(|e2| {
                    format!(
                        "install_name_tool -id failed on {}: {} (fallback: {})",
                        path.display(),
                        err,
                        e2
                    )
                })?;
            } else {
                return Err(format!(
                    "install_name_tool -id failed on {}: {}",
                    path.display(),
                    err
                ));
            }
        }
    }

    for (old, new_p, short_p) in &dylib_changes {
        if let Err(err) = run_install_name_tool(&["-change", old, new_p], path) {
            if short_p != new_p {
                run_install_name_tool(&["-change", old, short_p], path).map_err(|e2| {
                    format!(
                        "install_name_tool -change failed on {}: {} (fallback: {})",
                        path.display(),
                        err,
                        e2
                    )
                })?;
            } else {
                return Err(format!(
                    "install_name_tool -change failed on {}: {}",
                    path.display(),
                    err
                ));
            }
        }
    }

    for (old, new_p, short_p) in &rpath_changes {
        if let Err(err) = run_install_name_tool(&["-rpath", old, new_p], path) {
            if short_p != new_p {
                run_install_name_tool(&["-rpath", old, short_p], path).map_err(|e2| {
                    format!(
                        "install_name_tool -rpath failed on {}: {} (fallback: {})",
                        path.display(),
                        err,
                        e2
                    )
                })?;
            } else {
                return Err(format!(
                    "install_name_tool -rpath failed on {}: {}",
                    path.display(),
                    err
                ));
            }
        }
    }

    // Ad-hoc sign modified Mach-O binary (mandatory on Apple Silicon)
    let cs_out = Command::new("codesign")
        .args(["--force", "--sign", "-", path.to_str().unwrap_or_default()])
        .output()
        .map_err(|e| format!("Failed to run codesign on {}: {}", path.display(), e))?;
    if !cs_out.status.success() {
        return Err(format!(
            "codesign failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&cs_out.stderr).trim()
        ));
    }

    Ok(true)
}

const HOMEBREW_PREFIX_STR: &str = "/opt/homebrew";
const LC_SEGMENT_64: u32 = 0x19;

/// Returns `true` when `prefix` can replace `/opt/homebrew` (13 bytes) via exact-length slash padding
/// without producing a leading `//` (i.e. absolute path with >= 2 components and length <= 13).
pub fn can_patch_binary_prefix(prefix: &Path) -> bool {
    let s = prefix.to_string_lossy();
    s.starts_with('/')
        && s.len() <= HOMEBREW_PREFIX_STR.len()
        && s[1..].contains('/')
}

/// Inserts POSIX padding slashes at the last `'/'` after index 0 so `result.len() == old_bytes.len()`.
pub fn build_slash_padded_replacement(old_bytes: &[u8], new_path: &str) -> Option<Vec<u8>> {
    let new_bytes = new_path.as_bytes();
    if !new_path.starts_with('/') || new_bytes.len() > old_bytes.len() {
        return None;
    }
    let pad = old_bytes.len() - new_bytes.len();
    if pad == 0 {
        return Some(new_bytes.to_vec());
    }
    let slash_pos = new_path.rfind('/').filter(|&idx| idx > 0)?;
    let mut out = Vec::with_capacity(old_bytes.len());
    out.extend_from_slice(&new_bytes[..=slash_pos]);
    out.extend(std::iter::repeat_n(b'/', pad));
    out.extend_from_slice(&new_bytes[slash_pos + 1..]);
    if out.len() == old_bytes.len() {
        Some(out)
    } else {
        None
    }
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let s = bytes.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64_le(bytes: &[u8], off: usize) -> Option<u64> {
    let s = bytes.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn read_u32_be(bytes: &[u8], off: usize) -> Option<u32> {
    let s = bytes.get(off..off + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn fixed_cstr_eq(bytes: &[u8], expected: &str) -> bool {
    let trimmed = bytes.split(|&b| b == 0).next().unwrap_or(bytes);
    trimmed == expected.as_bytes()
}

fn parse_thin_macho64_cstring_ranges(
    bytes: &[u8],
    slice_off: usize,
    slice_len: usize,
    out: &mut Vec<(usize, usize)>,
) {
    let Some(slice_end) = slice_off.checked_add(slice_len) else {
        return;
    };
    if slice_end > bytes.len() || slice_len < 32 {
        return;
    }
    // MH_MAGIC_64 in little-endian
    if read_u32_le(bytes, slice_off) != Some(0xfeed_facf) {
        return;
    }
    let Some(ncmds) = read_u32_le(bytes, slice_off + 16) else {
        return;
    };
    let Some(sizeofcmds) = read_u32_le(bytes, slice_off + 20) else {
        return;
    };
    let cmds_start = slice_off + 32;
    let Some(cmds_end) = cmds_start.checked_add(sizeofcmds as usize) else {
        return;
    };
    if cmds_end > slice_end {
        return;
    }

    let mut cur = cmds_start;
    for _ in 0..ncmds {
        if cur + 8 > cmds_end {
            break;
        }
        let Some(cmd) = read_u32_le(bytes, cur) else {
            break;
        };
        let Some(cmdsize) = read_u32_le(bytes, cur + 4) else {
            break;
        };
        if cmdsize < 8 || cur + (cmdsize as usize) > cmds_end {
            break;
        }
        if cmd == LC_SEGMENT_64 && cmdsize >= 72 {
            let segname = &bytes[cur + 8..cur + 24];
            if fixed_cstr_eq(segname, "__TEXT") {
                let nsects = read_u32_le(bytes, cur + 64).unwrap_or(0) as usize;
                let mut sec_off = cur + 72;
                for _ in 0..nsects {
                    if sec_off + 80 > cur + (cmdsize as usize) {
                        break;
                    }
                    let sectname = &bytes[sec_off..sec_off + 16];
                    let s_segname = &bytes[sec_off + 16..sec_off + 32];
                    if fixed_cstr_eq(sectname, "__cstring") && fixed_cstr_eq(s_segname, "__TEXT") {
                        let size = read_u64_le(bytes, sec_off + 40).unwrap_or(0) as usize;
                        let offset = read_u32_le(bytes, sec_off + 48).unwrap_or(0) as usize;
                        let abs_off = slice_off.saturating_add(offset);
                        if size > 0 && abs_off.saturating_add(size) <= slice_end {
                            out.push((abs_off, abs_off + size));
                        }
                    }
                    sec_off += 80;
                }
            }
        }
        cur += cmdsize as usize;
    }
}

/// Returns file-byte ranges `[start, end)` for `__TEXT,__cstring` sections in a Thin 64-bit or Fat Mach-O binary.
pub fn find_macho_cstring_ranges(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let Some(magic_be) = read_u32_be(bytes, 0) else {
        return ranges;
    };
    if magic_be == 0xcafe_babe {
        let Some(nfat) = read_u32_be(bytes, 4) else {
            return ranges;
        };
        if (1..=20).contains(&nfat) {
            for i in 0..(nfat as usize) {
                let arch_off = 8 + i * 20;
                if arch_off + 20 > bytes.len() {
                    break;
                }
                let slice_off = read_u32_be(bytes, arch_off + 8).unwrap_or(0) as usize;
                let slice_size = read_u32_be(bytes, arch_off + 12).unwrap_or(0) as usize;
                parse_thin_macho64_cstring_ranges(bytes, slice_off, slice_size, &mut ranges);
            }
        }
    } else {
        parse_thin_macho64_cstring_ranges(bytes, 0, bytes.len(), &mut ranges);
    }
    ranges
}

fn bucket_dir_for_root(root_abs: &Path, prefix_abs: &Path) -> PathBuf {
    let deps_dir = prefix_abs.join("deps");
    if root_abs.starts_with(&deps_dir) {
        deps_dir
    } else {
        prefix_abs.join("pkg")
    }
}

/// Replaces literal `/opt/homebrew/...` strings strictly inside Mach-O `__TEXT,__cstring` sections
/// using exact-length POSIX slash-padding, then re-signs modified binaries ad-hoc with `codesign`.
pub fn patch_macho_cstring_prefixes(path: &Path, ctx: &RelocationContext) -> Result<usize, String> {
    if !can_patch_binary_prefix(&ctx.prefix_abs) {
        return Ok(0);
    }

    let mut bytes = fs::read(path)
        .map_err(|e| format!("Failed reading Mach-O {} for prefix patch: {}", path.display(), e))?;
    let ranges = find_macho_cstring_ranges(&bytes);
    if ranges.is_empty() {
        return Ok(0);
    }

    let prefix_str = ctx.prefix_abs.to_string_lossy();
    let mut rules: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut add_rule = |old_str: String, new_str: String| {
        let old_b = old_str.into_bytes();
        if rules.iter().any(|(existing, _)| existing == &old_b) {
            return;
        }
        if let Some(new_b) = build_slash_padded_replacement(&old_b, &new_str) {
            rules.push((old_b, new_b));
        }
    };

    // 1. Specific Cellar/<dep> -> <prefix>/{deps,pkg}/<dep>
    for (dep_lower, dep_root) in &ctx.dep_roots_abs {
        let dep_name = dep_root
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(dep_lower.as_str());
        let bucket = bucket_dir_for_root(dep_root, &ctx.prefix_abs);
        add_rule(
            format!("{}/Cellar/{}", HOMEBREW_PREFIX_STR, dep_name),
            format!("{}/{}", bucket.to_string_lossy(), dep_name),
        );
    }

    // 2. Self Cellar/<self> -> <prefix>/{deps,pkg}/<self>
    let self_bucket = bucket_dir_for_root(&ctx.self_root_abs, &ctx.prefix_abs);
    add_rule(
        format!("{}/Cellar/{}", HOMEBREW_PREFIX_STR, ctx.self_name),
        format!("{}/{}", self_bucket.to_string_lossy(), ctx.self_name),
    );

    // 3. Generic Cellar root
    add_rule(
        format!("{}/Cellar", HOMEBREW_PREFIX_STR),
        self_bucket.to_string_lossy().to_string(),
    );

    // 4. Fallback prefix
    add_rule(HOMEBREW_PREFIX_STR.to_string(), prefix_str.to_string());

    // Longest pattern first so specific Cellar/<name> rules match before generic /opt/homebrew
    rules.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

    let mut replaced_count = 0usize;
    for (start, end) in ranges {
        let section = &mut bytes[start..end];
        for (old_pat, new_pat) in &rules {
            if old_pat.is_empty() || section.len() < old_pat.len() {
                continue;
            }
            let mut pos = 0;
            while pos + old_pat.len() <= section.len() {
                if &section[pos..pos + old_pat.len()] == old_pat.as_slice() {
                    section[pos..pos + new_pat.len()].copy_from_slice(new_pat);
                    replaced_count += 1;
                    pos += new_pat.len();
                } else {
                    pos += 1;
                }
            }
        }
    }

    if replaced_count == 0 {
        return Ok(0);
    }

    let _guard = PermissionGuard::make_writable(path)?;
    fs::write(path, &bytes)
        .map_err(|e| format!("Failed writing prefix-patched Mach-O {}: {}", path.display(), e))?;

    let cs_out = Command::new("codesign")
        .args(["--force", "--sign", "-", path.to_str().unwrap_or_default()])
        .output()
        .map_err(|e| format!("Failed to run codesign on {}: {}", path.display(), e))?;
    if !cs_out.status.success() {
        return Err(format!(
            "codesign failed after prefix patching {}: {}",
            path.display(),
            String::from_utf8_lossy(&cs_out.stderr).trim()
        ));
    }

    Ok(replaced_count)
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&p) {
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    collect_files_recursive(&p, out);
                } else if meta.is_file() {
                    out.push(p);
                }
            }
        }
    }
}

fn is_probably_text_file(path: &Path) -> bool {
    let mut f = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut buf = [0u8; 8192];
    let n = match f.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return false,
    };
    !buf[..n].contains(&0)
}

fn replace_placeholders_in_text(content: &str, ctx: &RelocationContext) -> Option<String> {
    if !content.contains("@@HOMEBREW_") {
        return None;
    }

    let mut updated = content.to_string();
    let self_cellar_marker = format!("@@HOMEBREW_CELLAR@@/{}/{}", ctx.self_name, ctx.self_pkg_ver);
    updated = updated.replace(
        &self_cellar_marker,
        &ctx.self_root_abs.to_string_lossy(),
    );

    for (dep_lower, dep_root) in &ctx.dep_roots_abs {
        let prefix_opt = format!("@@HOMEBREW_PREFIX@@/opt/{}", dep_lower);
        updated = updated.replace(&prefix_opt, &dep_root.to_string_lossy());
    }

    let self_opt = format!("@@HOMEBREW_PREFIX@@/opt/{}", ctx.self_name);
    updated = updated.replace(&self_opt, &ctx.self_root_abs.to_string_lossy());

    let prefix_str = ctx.prefix_abs.to_string_lossy();
    updated = updated
        .replace("@@HOMEBREW_PREFIX@@", &prefix_str)
        .replace("@@HOMEBREW_CELLAR@@", &format!("{}/pkg", prefix_str))
        .replace("@@HOMEBREW_REPOSITORY@@", &prefix_str)
        .replace("@@HOMEBREW_LIBRARY@@", &prefix_str);

    if updated != content {
        Some(updated)
    } else {
        None
    }
}

/// Relocates all Mach-O binaries and text placeholders inside a staged `bottle_root`.
pub fn relocate_bottle_contents(
    bottle_root: &Path,
    cellar: &str,
    ctx: &RelocationContext,
) -> Result<(), String> {
    if cellar == ":any_skip_relocation" {
        return Ok(());
    }

    let mut all_files = Vec::new();
    collect_files_recursive(bottle_root, &mut all_files);

    // Build set of receipt-reported changed_files if INSTALL_RECEIPT.json exists
    let mut receipt_files: HashSet<PathBuf> = HashSet::new();
    let receipt_path = bottle_root.join("INSTALL_RECEIPT.json");
    if receipt_path.is_file() {
        if let Ok(raw) = fs::read_to_string(&receipt_path) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(arr) = val.get("changed_files").and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Some(rel) = item.as_str() {
                            receipt_files.insert(bottle_root.join(rel));
                        }
                    }
                }
            }
        }
    }

    let text_subdirs = ["bin", "sbin", "etc", "libexec", "lib", "share", "include"];

    for file in all_files {
        let file_name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if file_name == "INSTALL_RECEIPT.json" {
            continue;
        }
        if is_macho_file(&file) {
            relocate_macho_file(&file, ctx)?;
            if ctx.patch_binary_prefixes {
                patch_macho_cstring_prefixes(&file, ctx)?;
            }
            continue;
        }

        let in_text_dir = file
            .strip_prefix(bottle_root)
            .ok()
            .and_then(|rel| rel.components().next())
            .and_then(|c| c.as_os_str().to_str())
            .map(|top| text_subdirs.contains(&top))
            .unwrap_or(false);

        if (receipt_files.contains(&file) || in_text_dir) && is_probably_text_file(&file) {
            if let Ok(raw) = fs::read_to_string(&file) {
                if let Some(replaced) = replace_placeholders_in_text(&raw, ctx) {
                    let _guard = PermissionGuard::make_writable(&file)?;
                    fs::write(&file, replaced).map_err(|e| {
                        format!("Failed writing relocated text {}: {}", file.display(), e)
                    })?;
                }
            }
        }
    }

    Ok(())
}

// ============================================================================
// Three-Tier Conflict & Pre-Flight File Collision Protection
// ============================================================================

/// Checks declared conflicts against both installed apps and installed tools.
pub fn check_tool_conflicts(
    recipe: &Recipe,
    all_recipes: &[Recipe],
    cache: &UpdateCache,
) -> Result<(), String> {
    let mut declared: Vec<String> = recipe.conflicting_applications.clone();
    if let Some(ref meta) = recipe.homebrew_formula {
        for c in &meta.dependencies.conflicts_with {
            if !declared.iter().any(|x| x.eq_ignore_ascii_case(c)) {
                declared.push(c.clone());
            }
        }
    }

    for conflict in &declared {
        if let Some(entry) = cache
            .apps
            .iter()
            .find(|a| a.managed && a.name.eq_ignore_ascii_case(conflict))
        {
            return Err(format!(
                "Cannot install tool '{}' because conflicting package '{}' is currently installed.\n  \
                 Uninstall it first: {} uninstall {}",
                recipe.name,
                entry.name,
                paths::runner_cmd(),
                entry.name.to_lowercase()
            ));
        }
        if let Some(other_app) = recipe::find_recipe_by_type(conflict, all_recipes, PackageType::App)
        {
            if local::get_recipe_local_version(other_app).is_some() {
                return Err(format!(
                    "Cannot install tool '{}' because conflicting application '{}' is installed.\n  \
                     Remove or uninstall '{}' first.",
                    recipe.name, other_app.name, other_app.name
                ));
            }
        }
    }

    // Bidirectional: check if any installed recipe conflicts with this tool
    for other in all_recipes {
        if other.name.eq_ignore_ascii_case(&recipe.name) && other.package_type == recipe.package_type
        {
            continue;
        }
        let other_conflicts = other
            .conflicting_applications
            .iter()
            .any(|c| recipe.matches(c))
            || other
                .homebrew_formula
                .as_ref()
                .map(|m| {
                    m.dependencies
                        .conflicts_with
                        .iter()
                        .any(|c| recipe.matches(c))
                })
                .unwrap_or(false);
        if other_conflicts {
            let installed = cache
                .find_by_type(&other.name, other.package_type)
                .map(|a| a.managed)
                .unwrap_or(false)
                || (!other.is_tool() && local::get_recipe_local_version(other).is_some());
            if installed {
                return Err(format!(
                    "Cannot install tool '{}' because installed package '{}' conflicts with it.",
                    recipe.name, other.name
                ));
            }
        }
    }

    Ok(())
}

fn link_overwrite_allows(link_overwrite: &[String], rel_path: &str) -> bool {
    link_overwrite.iter().any(|pat| {
        let clean = pat.trim_start_matches('/');
        rel_path == clean || rel_path.starts_with(&format!("{}/", clean.trim_end_matches('/')))
    })
}

/// Verifies that none of `staged_exposed_rel_paths` collide with an unmanaged file
/// (Invariant #1) or another rpm-managed tool (unless allowed by `link_overwrite`).
pub fn check_preflight_file_collisions(
    staged_exposed_rel_paths: &[String],
    pkg_name: &str,
    link_overwrite: &[String],
    prefix: &Path,
    cache: &UpdateCache,
) -> Result<(), String> {
    for rel in staged_exposed_rel_paths {
        let target = prefix.join(rel);
        let exists = fs::symlink_metadata(&target).is_ok();
        if let Some(owner) = cache.file_owner(rel) {
            if owner.name.eq_ignore_ascii_case(pkg_name) {
                continue;
            }
            if !link_overwrite_allows(link_overwrite, rel) {
                let owner_kind = match owner.package_type {
                    PackageType::Tool => "tool",
                    PackageType::App => "app",
                    PackageType::Font => "font",
                };
                return Err(format!(
                    "File collision: '{}' is already owned by rpm-managed {} '{}'.",
                    target.display(),
                    owner_kind,
                    owner.name
                ));
            }
        } else if exists {
            return Err(format!(
                "Refusing to overwrite unmanaged file '{}' (not managed by rpm).\n  \
                 Remove or back up '{}' first before installing '{}'.",
                target.display(),
                target.display(),
                pkg_name
            ));
        }
    }
    Ok(())
}

// ============================================================================
// Installation, Post-Install Steps, Promotion & Ref-Counted Cleanup
// ============================================================================

fn collect_rel_paths_in_subdir(root: &Path, subdir: &str, out: &mut Vec<String>) {
    let base = root.join(subdir);
    if !base.is_dir() {
        return;
    }
    fn walk(dir: &Path, prefix_rel: &Path, out: &mut Vec<String>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                let rel = prefix_rel.join(entry.file_name());
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    if meta.is_dir() && !meta.file_type().is_symlink() {
                        walk(&p, &rel, out);
                    } else {
                        out.push(rel.to_string_lossy().to_string());
                    }
                }
            }
        }
    }
    walk(&base, Path::new(subdir), out);
}

/// Lists all relative paths (e.g. `bin/jq`, `share/man/man1/jq.1`, `etc/bash_completion.d/jq`)
/// that will be exposed directly under `prefix` for this `BottleKind`.
pub fn collect_exposed_rel_paths(bottle_root: &Path, kind: BottleKind) -> Vec<String> {
    if kind != BottleKind::CliTool {
        return Vec::new();
    }
    let mut out = Vec::new();
    for subdir in ["bin", "sbin", "share", "etc/bash_completion.d"] {
        collect_rel_paths_in_subdir(bottle_root, subdir, &mut out);
    }
    out.sort();
    out
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push(comp);
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Rewrites symlink targets for files exposed into `bin/`, `sbin/`, or `share/` when
/// they point into private bottle subdirectories (`libexec/`, `lib/`, `include/`, `Frameworks/`)
/// so they continue to resolve under `<prefix>/pkg/<name>/<ver>/...`.
pub fn rewrite_exposed_symlink_target(
    src: &Path,
    rel_path: &str,
    bottle_root: &Path,
    install_root_rel: &str,
    ctx: &RelocationContext,
) -> Result<PathBuf, String> {
    let target = fs::read_link(src)
        .map_err(|e| format!("Failed reading symlink {}: {}", src.display(), e))?;

    if target.is_absolute() {
        let s = target.to_string_lossy();
        if let Some(rewritten) = compute_relocated_path(&s, ctx, false) {
            return Ok(PathBuf::from(rewritten));
        }
        return Ok(target);
    }

    let norm_bottle = normalize_lexical(bottle_root);
    let rel_parent = Path::new(rel_path).parent().unwrap_or_else(|| Path::new(""));
    let norm_target = normalize_lexical(&norm_bottle.join(rel_parent).join(&target));

    if let Ok(rel_target) = norm_target.strip_prefix(&norm_bottle) {
        let first_comp = rel_target
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str());
        if matches!(
            first_comp,
            Some("libexec" | "lib" | "include" | "Frameworks")
        ) {
            let depth = rel_parent
                .components()
                .filter(|c| matches!(c, Component::Normal(_)))
                .count();
            let mut rewritten = PathBuf::new();
            for _ in 0..depth {
                rewritten.push("..");
            }
            rewritten.push(install_root_rel);
            rewritten.push(rel_target);
            return Ok(rewritten);
        }
    }

    Ok(target)
}

fn copy_exposed_entry_with_symlink_rewrite(
    src: &Path,
    dst: &Path,
    rel_path: &str,
    bottle_root: &Path,
    install_root_rel: &str,
    ctx: &RelocationContext,
) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating dir {}: {}", parent.display(), e))?;
    }
    let meta = fs::symlink_metadata(src)
        .map_err(|e| format!("Failed reading {}: {}", src.display(), e))?;
    if meta.file_type().is_symlink() {
        let new_target =
            rewrite_exposed_symlink_target(src, rel_path, bottle_root, install_root_rel, ctx)?;
        let _ = fs::remove_file(dst);
        symlink(&new_target, dst)
            .map_err(|e| format!("Failed creating symlink {}: {}", dst.display(), e))?;
        Ok(())
    } else {
        copy_entry_preserving_symlinks(src, dst)
    }
}

fn copy_dir_recursive_preserving_symlinks(src_dir: &Path, dst_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dst_dir)
        .map_err(|e| format!("Failed creating dir {}: {}", dst_dir.display(), e))?;
    let entries = fs::read_dir(src_dir)
        .map_err(|e| format!("Failed reading dir {}: {}", src_dir.display(), e))?;
    for entry in entries.flatten() {
        let sp = entry.path();
        let dp = dst_dir.join(entry.file_name());
        let meta = fs::symlink_metadata(&sp)
            .map_err(|e| format!("Failed reading {}: {}", sp.display(), e))?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            copy_dir_recursive_preserving_symlinks(&sp, &dp)?;
        } else {
            copy_entry_preserving_symlinks(&sp, &dp)?;
        }
    }
    Ok(())
}

fn copy_entry_preserving_symlinks(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating dir {}: {}", parent.display(), e))?;
    }
    let meta = fs::symlink_metadata(src)
        .map_err(|e| format!("Failed reading {}: {}", src.display(), e))?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)
            .map_err(|e| format!("Failed reading symlink {}: {}", src.display(), e))?;
        let _ = fs::remove_file(dst);
        symlink(&target, dst)
            .map_err(|e| format!("Failed creating symlink {}: {}", dst.display(), e))?;
    } else {
        let _ = fs::remove_file(dst);
        fs::copy(src, dst)
            .map_err(|e| format!("Failed copying {} -> {}: {}", src.display(), dst.display(), e))?;
        let perms = meta.permissions();
        let _ = fs::set_permissions(dst, perms);
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        fs::File::open(path).map_err(|e| format!("Failed opening {}: {}", path.display(), e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32768];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Failed reading {}: {}", path.display(), e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Pacman-style `etc/` config deployment:
/// - Skips `etc/bash_completion.d/` (tracked as exposed `installed_files`).
/// - Copies new config files and records their SHA-256 hash.
/// - On upgrades, updates untouched defaults cleanly while preserving user-modified configs.
fn copy_etc_configs_tracked(
    bottle_root: &Path,
    prefix: &Path,
    prev_configs: Option<&BTreeMap<String, String>>,
) -> Result<BTreeMap<String, String>, String> {
    let mut recorded = BTreeMap::new();
    let src_etc = bottle_root.join("etc");
    if !src_etc.is_dir() {
        return Ok(recorded);
    }

    fn walk(
        dir: &Path,
        rel_dir: &Path,
        prefix: &Path,
        prev_configs: Option<&BTreeMap<String, String>>,
        recorded: &mut BTreeMap<String, String>,
    ) -> Result<(), String> {
        let entries =
            fs::read_dir(dir).map_err(|e| format!("Failed reading {}: {}", dir.display(), e))?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let rel = rel_dir.join(&name);
            let rel_str = rel.to_string_lossy().to_string();
            if rel_str == "etc/bash_completion.d" {
                continue;
            }
            let sp = entry.path();
            let dp = prefix.join(&rel);
            let meta = fs::symlink_metadata(&sp)
                .map_err(|e| format!("Failed stat {}: {}", sp.display(), e))?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                walk(&sp, &rel, prefix, prev_configs, recorded)?;
            } else if meta.file_type().is_symlink() {
                if fs::symlink_metadata(&dp).is_err() {
                    copy_entry_preserving_symlinks(&sp, &dp)?;
                }
            } else {
                let new_hash = sha256_file(&sp)?;
                if fs::symlink_metadata(&dp).is_err() {
                    copy_entry_preserving_symlinks(&sp, &dp)?;
                    recorded.insert(rel_str, new_hash);
                } else if let Some(prev_hash) = prev_configs.and_then(|m| m.get(&rel_str)) {
                    if !prev_hash.is_empty()
                        && sha256_file(&dp).ok().as_deref() == Some(prev_hash.as_str())
                    {
                        copy_entry_preserving_symlinks(&sp, &dp)?;
                        recorded.insert(rel_str, new_hash);
                    } else {
                        // User modified this config: preserve user's file and keep original hash
                        // so uninstall still knows not to delete the user-modified file.
                        recorded.insert(rel_str, prev_hash.clone());
                    }
                }
            }
        }
        Ok(())
    }

    walk(&src_etc, Path::new("etc"), prefix, prev_configs, &mut recorded)?;
    Ok(recorded)
}

fn copy_dir_recursive_overwrite(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)
        .map_err(|e| format!("Failed creating {}: {}", dst.display(), e))?;
    let entries =
        fs::read_dir(src).map_err(|e| format!("Failed reading {}: {}", src.display(), e))?;
    for entry in entries.flatten() {
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&sp)
            .map_err(|e| format!("Failed stat {}: {}", sp.display(), e))?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            copy_dir_recursive_overwrite(&sp, &dp)?;
        } else {
            copy_entry_preserving_symlinks(&sp, &dp)?;
        }
    }
    Ok(())
}

fn update_opt_symlink(prefix: &Path, name: &str, install_root_rel: &str) -> Result<(), String> {
    let opt_dir = prefix.join("opt");
    fs::create_dir_all(&opt_dir)
        .map_err(|e| format!("Failed creating opt dir {}: {}", opt_dir.display(), e))?;
    let link_path = opt_dir.join(name);
    let tmp_link = opt_dir.join(format!(".{}.rpm-tmp-{}", name, std::process::id()));
    let _ = fs::remove_file(&tmp_link);
    let rel_target = PathBuf::from("..").join(install_root_rel);
    symlink(&rel_target, &tmp_link)
        .map_err(|e| format!("Failed creating opt symlink {}: {}", tmp_link.display(), e))?;
    fs::rename(&tmp_link, &link_path)
        .map_err(|e| format!("Failed activating opt symlink {}: {}", link_path.display(), e))?;
    Ok(())
}

fn ensure_within_prefix(path: &Path, prefix: &Path) -> Result<PathBuf, String> {
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(format!(
                        "Unsafe path traversal outside prefix: {}",
                        path.display()
                    ));
                }
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    let mut norm_prefix = PathBuf::new();
    for comp in prefix.components() {
        match comp {
            Component::ParentDir => {
                norm_prefix.pop();
            }
            Component::CurDir => {}
            other => norm_prefix.push(other.as_os_str()),
        }
    }
    if !normalized.starts_with(&norm_prefix) {
        return Err(format!(
            "Refusing post_install_step path '{}' outside prefix '{}'",
            normalized.display(),
            norm_prefix.display()
        ));
    }
    Ok(normalized)
}

fn expand_post_install_template(
    tmpl: &str,
    meta: &HomebrewFormulaMetadata,
    prefix: &Path,
    pkg_name: &str,
    install_root_abs: &Path,
) -> PathBuf {
    let stable_ver = meta.versions.stable.trim();
    let major_ver = stable_ver.split('.').next().unwrap_or("");
    let major_minor_ver = {
        let mut parts = stable_ver.split('.');
        match (parts.next(), parts.next()) {
            (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => format!("{}.{}", a, b),
            _ => stable_ver.to_string(),
        }
    };

    let etc_dir = prefix.join("etc");
    let pkgetc_dir = etc_dir.join(pkg_name);
    let var_dir = prefix.join("var");
    let opt_dir = prefix.join("opt").join(pkg_name);
    let pkgshare_dir = if install_root_abs.join("share").join(pkg_name).exists() {
        install_root_abs.join("share").join(pkg_name)
    } else {
        prefix.join("share").join(pkg_name)
    };
    let libexec_dir = install_root_abs.join("libexec");
    let frameworks_dir = install_root_abs.join("Frameworks");
    let lib_dir = install_root_abs.join("lib");
    let share_dir = install_root_abs.join("share");
    let include_dir = install_root_abs.join("include");
    let bin_dir = if meta.keg_only && install_root_abs.join("bin").exists() {
        install_root_abs.join("bin")
    } else {
        prefix.join("bin")
    };
    let sbin_dir = if meta.keg_only && install_root_abs.join("sbin").exists() {
        install_root_abs.join("sbin")
    } else {
        prefix.join("sbin")
    };

    let s = tmpl
        .replace("{{version.major_minor}}", &major_minor_ver)
        .replace("{{version.major}}", major_ver)
        .replace("{{version}}", stable_ver)
        .replace("{{HOMEBREW_PREFIX}}", &prefix.to_string_lossy())
        .replace("{{pkgetc}}", &pkgetc_dir.to_string_lossy())
        .replace("{{etc}}", &etc_dir.to_string_lossy())
        .replace("{{var}}", &var_dir.to_string_lossy())
        .replace("{{prefix}}", &install_root_abs.to_string_lossy())
        .replace("{{opt_prefix}}", &opt_dir.to_string_lossy())
        .replace("{{pkgshare}}", &pkgshare_dir.to_string_lossy())
        .replace("{{libexec}}", &libexec_dir.to_string_lossy())
        .replace("{{frameworks}}", &frameworks_dir.to_string_lossy())
        .replace("{{lib}}", &lib_dir.to_string_lossy())
        .replace("{{share}}", &share_dir.to_string_lossy())
        .replace("{{include}}", &include_dir.to_string_lossy())
        .replace("{{sbin}}", &sbin_dir.to_string_lossy())
        .replace("{{bin}}", &bin_dir.to_string_lossy());

    let p = PathBuf::from(&s);
    if p.is_absolute() {
        p
    } else {
        install_root_abs.join(p)
    }
}

fn resolve_step_path_obj(
    val: Option<&toml::Value>,
    meta: &HomebrewFormulaMetadata,
    prefix: &Path,
    pkg_name: &str,
    install_root_abs: &Path,
) -> Result<PathBuf, String> {
    let raw = match val {
        Some(toml::Value::String(s)) => s.clone(),
        Some(toml::Value::Table(tbl)) => {
            let base = tbl.get("base").and_then(|v| v.as_str());
            let sub = tbl.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let join_sub = |root: PathBuf| -> String {
                if sub.is_empty() {
                    root.to_string_lossy().to_string()
                } else {
                    root.join(sub).to_string_lossy().to_string()
                }
            };
            match base {
                Some("libexec") => join_sub(install_root_abs.join("libexec")),
                Some("frameworks") => join_sub(install_root_abs.join("Frameworks")),
                Some("lib") => join_sub(install_root_abs.join("lib")),
                Some("share") => join_sub(install_root_abs.join("share")),
                Some("pkgshare") => join_sub(install_root_abs.join("share").join(pkg_name)),
                Some("include") => join_sub(install_root_abs.join("include")),
                Some("bin") => {
                    let b = if meta.keg_only && install_root_abs.join("bin").exists() {
                        install_root_abs.join("bin")
                    } else {
                        prefix.join("bin")
                    };
                    join_sub(b)
                }
                Some("sbin") => {
                    let s = if meta.keg_only && install_root_abs.join("sbin").exists() {
                        install_root_abs.join("sbin")
                    } else {
                        prefix.join("sbin")
                    };
                    join_sub(s)
                }
                Some("etc") => join_sub(prefix.join("etc")),
                Some("pkgetc") => join_sub(prefix.join("etc").join(pkg_name)),
                Some("var") => join_sub(prefix.join("var")),
                Some("prefix") => join_sub(install_root_abs.to_path_buf()),
                Some("opt_prefix") => join_sub(prefix.join("opt").join(pkg_name)),
                _ => sub.to_string(),
            }
        }
        _ => return Err("Missing path in post_install_step".to_string()),
    };
    let expanded = expand_post_install_template(&raw, meta, prefix, pkg_name, install_root_abs);
    ensure_within_prefix(&expanded, prefix)
}

fn resolve_step_paths(
    step: &BTreeMap<String, toml::Value>,
    meta: &HomebrewFormulaMetadata,
    prefix: &Path,
    pkg_name: &str,
    install_root_abs: &Path,
) -> Result<Vec<PathBuf>, String> {
    if let Some(toml::Value::Array(arr)) = step.get("paths") {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            out.push(resolve_step_path_obj(
                Some(item),
                meta,
                prefix,
                pkg_name,
                install_root_abs,
            )?);
        }
        if out.is_empty() {
            return Err("Missing path in post_install_step".to_string());
        }
        Ok(out)
    } else {
        Ok(vec![resolve_step_path_obj(
            step.get("path").or_else(|| step.get("target")),
            meta,
            prefix,
            pkg_name,
            install_root_abs,
        )?])
    }
}

fn eval_step_guards(
    step: &BTreeMap<String, toml::Value>,
    meta: &HomebrewFormulaMetadata,
    prefix: &Path,
    pkg_name: &str,
    install_root_abs: &Path,
) -> bool {
    let Some(toml::Value::Array(guards)) = step.get("guards") else {
        return true;
    };
    for g in guards {
        let Some(tbl) = g.as_table() else {
            continue;
        };
        let cond = tbl.get("condition").and_then(|v| v.as_str()).unwrap_or("");
        match cond {
            "on" => {
                let val = tbl.get("value").and_then(|v| v.as_str()).unwrap_or("");
                let matched = match val {
                    "macos" => cfg!(target_os = "macos"),
                    "linux" => cfg!(target_os = "linux"),
                    "arm" | "arm64" => cfg!(target_arch = "aarch64"),
                    "intel" | "x86_64" => cfg!(target_arch = "x86_64"),
                    _ => false,
                };
                if !matched {
                    return false;
                }
            }
            "if_exists" => {
                let Ok(p) = resolve_step_path_obj(
                    tbl.get("path").or_else(|| tbl.get("target")),
                    meta,
                    prefix,
                    pkg_name,
                    install_root_abs,
                ) else {
                    return false;
                };
                if fs::symlink_metadata(&p).is_err() {
                    return false;
                }
            }
            "if_not_exists" | "unless_exists" => {
                let Ok(p) = resolve_step_path_obj(
                    tbl.get("path").or_else(|| tbl.get("target")),
                    meta,
                    prefix,
                    pkg_name,
                    install_root_abs,
                ) else {
                    return false;
                };
                if fs::symlink_metadata(&p).is_ok() {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

fn expand_braces(pattern: &str) -> Vec<String> {
    if let Some(open) = pattern.find('{') {
        if let Some(rel_close) = pattern[open + 1..].find('}') {
            let close = open + 1 + rel_close;
            let pre = &pattern[..open];
            let inner = &pattern[open + 1..close];
            let post = &pattern[close + 1..];
            let mut results = Vec::new();
            for alt in inner.split(',') {
                let combined = format!("{}{}{}", pre, alt, post);
                results.extend(expand_braces(&combined));
            }
            return results;
        }
    }
    vec![pattern.to_string()]
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn walk_glob_recursive(dir: &Path, file_pat: &str, prefix: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut sorted: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    sorted.sort();
    for path in sorted {
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if wildcard_match(file_pat, fname) {
            if let Ok(safe) = ensure_within_prefix(&path, prefix) {
                out.push(safe);
            }
        }
        if let Ok(m) = fs::symlink_metadata(&path) {
            if m.is_dir() && !m.file_type().is_symlink() {
                walk_glob_recursive(&path, file_pat, prefix, out);
            }
        }
    }
}

fn expand_glob_within_prefix(path: &Path, prefix: &Path) -> Result<Vec<PathBuf>, String> {
    let raw = path.to_string_lossy();
    let brace_expanded = expand_braces(&raw);
    let mut results = Vec::new();

    for pat in brace_expanded {
        if !pat.contains('*') && !pat.contains('?') {
            results.push(ensure_within_prefix(Path::new(&pat), prefix)?);
            continue;
        }

        if let Some(idx) = pat.find("/**/") {
            let base_str = &pat[..idx];
            let suffix_pat = &pat[idx + 4..];
            let file_pat = suffix_pat.rsplit('/').next().unwrap_or("*");
            let base_dir = ensure_within_prefix(Path::new(base_str), prefix)?;
            if base_dir.is_dir() {
                walk_glob_recursive(&base_dir, file_pat, prefix, &mut results);
            }
        } else if let Some(base_str) = pat.strip_suffix("/**") {
            let base_dir = ensure_within_prefix(Path::new(base_str), prefix)?;
            if base_dir.is_dir() {
                walk_glob_recursive(&base_dir, "*", prefix, &mut results);
            }
        } else {
            let pat_path = Path::new(&pat);
            let Some(parent) = pat_path.parent() else {
                continue;
            };
            let Some(file_pat) = pat_path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let safe_parent = ensure_within_prefix(parent, prefix)?;
            if let Ok(entries) = fs::read_dir(&safe_parent) {
                let mut matched: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|s| s.to_str())
                            .map(|n| wildcard_match(file_pat, n))
                            .unwrap_or(false)
                    })
                    .collect();
                matched.sort();
                for m in matched {
                    results.push(ensure_within_prefix(&m, prefix)?);
                }
            }
        }
    }

    Ok(results)
}

fn compute_new_mode(current_mode: u32, mode_val: &toml::Value) -> Option<u32> {
    match mode_val {
        toml::Value::Integer(i) => Some(*i as u32),
        toml::Value::String(s) => {
            let trimmed = s.trim();
            if let Ok(oct) = u32::from_str_radix(trimmed.trim_start_matches("0o"), 8) {
                if !trimmed.contains(['+', '-', '=', 'u', 'g', 'o', 'a', 'r', 'w', 'x']) {
                    return Some(oct);
                }
            }
            let mut mode = current_mode & 0o7777;
            for clause in trimmed.split(',') {
                let clause = clause.trim();
                let Some(op_idx) = clause.find(['+', '-', '=']) else {
                    return None;
                };
                let who = &clause[..op_idx];
                let op = clause.as_bytes()[op_idx] as char;
                let perms_str = &clause[op_idx + 1..];

                let mut who_mask = 0u32;
                if who.is_empty() || who.contains('a') {
                    who_mask = 0o777;
                } else {
                    if who.contains('u') {
                        who_mask |= 0o700;
                    }
                    if who.contains('g') {
                        who_mask |= 0o070;
                    }
                    if who.contains('o') {
                        who_mask |= 0o007;
                    }
                }
                if who_mask == 0 {
                    return None;
                }

                let mut rwx_bits = 0u32;
                for ch in perms_str.chars() {
                    match ch {
                        'r' => rwx_bits |= 0o444,
                        'w' => rwx_bits |= 0o222,
                        'x' => rwx_bits |= 0o111,
                        _ => return None,
                    }
                }
                let masked = rwx_bits & who_mask;
                match op {
                    '+' => mode |= masked,
                    '-' => mode &= !masked,
                    '=' => mode = (mode & !who_mask) | masked,
                    _ => return None,
                }
            }
            Some(mode)
        }
        _ => None,
    }
}

fn record_if_exposed(path: &Path, prefix: &Path, created_exposed: &mut Vec<String>) {
    if let Ok(rel) = path.strip_prefix(prefix) {
        let rel_str = rel.to_string_lossy().to_string();
        if rel_str.starts_with("bin/")
            || rel_str.starts_with("sbin/")
            || rel_str.starts_with("share/")
        {
            if !created_exposed.iter().any(|existing| existing == &rel_str) {
                created_exposed.push(rel_str);
            }
        }
    }
}

/// Executes declarative Homebrew `post_install_steps` inside `prefix`, enforcing path containment.
pub fn run_post_install_steps(
    meta: &HomebrewFormulaMetadata,
    pkg_name: &str,
    prefix: &Path,
    install_root_abs: &Path,
) -> Result<(), String> {
    run_post_install_steps_tracking(meta, pkg_name, prefix, install_root_abs).map(|_| ())
}

/// Executes declarative Homebrew `post_install_steps` inside `prefix` and returns any exposed
/// `bin/` / `sbin/` / `share/` relative paths created by symlink steps.
pub fn run_post_install_steps_tracking(
    meta: &HomebrewFormulaMetadata,
    pkg_name: &str,
    prefix: &Path,
    install_root_abs: &Path,
) -> Result<Vec<String>, String> {
    let mut created_exposed: Vec<String> = Vec::new();

    for step in &meta.post_install_steps {
        if !eval_step_guards(step, meta, prefix, pkg_name, install_root_abs) {
            continue;
        }
        let step_type = step
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match step_type {
            "mkdir_p" | "mkpath" => {
                for target in resolve_step_paths(step, meta, prefix, pkg_name, install_root_abs)? {
                    fs::create_dir_all(&target).map_err(|e| {
                        format!("post_install mkdir_p failed for {}: {}", target.display(), e)
                    })?;
                }
            }
            "symlink" => {
                let source = resolve_step_path_obj(
                    step.get("source"),
                    meta,
                    prefix,
                    pkg_name,
                    install_root_abs,
                )?;
                let target = resolve_step_path_obj(
                    step.get("target"),
                    meta,
                    prefix,
                    pkg_name,
                    install_root_abs,
                )?;
                let force = step.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
                let src_lossy = source.to_string_lossy();
                let is_glob = step
                    .get("source_glob")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    || src_lossy.contains('*')
                    || src_lossy.contains('{');

                if is_glob {
                    let sources = expand_glob_within_prefix(&source, prefix)?;
                    if !sources.is_empty() {
                        fs::create_dir_all(&target).map_err(|e| {
                            format!("post_install symlink mkdir failed: {}", e)
                        })?;
                    }
                    for src_item in sources {
                        let Some(fname) = src_item.file_name() else {
                            continue;
                        };
                        let dst_link = ensure_within_prefix(&target.join(fname), prefix)?;
                        if fs::symlink_metadata(&dst_link).is_ok() {
                            if force {
                                let _ = fs::remove_file(&dst_link);
                            } else {
                                continue;
                            }
                        }
                        symlink(&src_item, &dst_link).map_err(|e| {
                            format!(
                                "post_install symlink {} -> {} failed: {}",
                                dst_link.display(),
                                src_item.display(),
                                e
                            )
                        })?;
                        record_if_exposed(&dst_link, prefix, &mut created_exposed);
                    }
                } else {
                    let target_is_real_dir = fs::symlink_metadata(&target)
                        .map(|m| m.is_dir() && !m.file_type().is_symlink())
                        .unwrap_or(false);
                    let dst_link = if target_is_real_dir {
                        if let Some(fname) = source.file_name() {
                            ensure_within_prefix(&target.join(fname), prefix)?
                        } else {
                            target
                        }
                    } else {
                        target
                    };
                    if let Some(parent) = dst_link.parent() {
                        fs::create_dir_all(parent).map_err(|e| {
                            format!("post_install symlink mkdir failed: {}", e)
                        })?;
                    }
                    if fs::symlink_metadata(&dst_link).is_ok() {
                        if force {
                            let _ = fs::remove_file(&dst_link);
                        } else {
                            continue;
                        }
                    }
                    symlink(&source, &dst_link).map_err(|e| {
                        format!(
                            "post_install symlink {} -> {} failed: {}",
                            dst_link.display(),
                            source.display(),
                            e
                        )
                    })?;
                    record_if_exposed(&dst_link, prefix, &mut created_exposed);
                }
            }
            "copy" => {
                let source = resolve_step_path_obj(
                    step.get("source"),
                    meta,
                    prefix,
                    pkg_name,
                    install_root_abs,
                )?;
                let target = resolve_step_path_obj(
                    step.get("target"),
                    meta,
                    prefix,
                    pkg_name,
                    install_root_abs,
                )?;
                if let Ok(src_meta) = fs::symlink_metadata(&source) {
                    let target_is_real_dir = fs::symlink_metadata(&target)
                        .map(|m| m.is_dir() && !m.file_type().is_symlink())
                        .unwrap_or(false);
                    let dest = if target_is_real_dir {
                        if let Some(fname) = source.file_name() {
                            ensure_within_prefix(&target.join(fname), prefix)?
                        } else {
                            target
                        }
                    } else {
                        target
                    };
                    if src_meta.is_dir() && !src_meta.file_type().is_symlink() {
                        copy_dir_recursive_preserving_symlinks(&source, &dest)?;
                    } else {
                        copy_entry_preserving_symlinks(&source, &dest)?;
                    }
                }
            }
            "touch" => {
                for target in resolve_step_paths(step, meta, prefix, pkg_name, install_root_abs)? {
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|e| format!("post_install touch mkdir failed: {}", e))?;
                    }
                    if !target.exists() {
                        fs::File::create(&target)
                            .map_err(|e| format!("post_install touch failed: {}", e))?;
                    }
                }
            }
            "set_permissions" => {
                let raw_targets =
                    resolve_step_paths(step, meta, prefix, pkg_name, install_root_abs)?;
                if let Some(mode_val) = step.get("mode").or_else(|| step.get("permissions")) {
                    for raw_target in raw_targets {
                        for target in expand_glob_within_prefix(&raw_target, prefix)? {
                            let Ok(meta_fs) = fs::symlink_metadata(&target) else {
                                continue;
                            };
                            if meta_fs.file_type().is_symlink() {
                                continue;
                            }
                            if let Some(new_mode) =
                                compute_new_mode(meta_fs.permissions().mode(), mode_val)
                            {
                                let mut perms = meta_fs.permissions();
                                perms.set_mode(new_mode);
                                let _ = fs::set_permissions(&target, perms);
                            }
                        }
                    }
                }
            }
            "remove" => {
                for target in resolve_step_paths(step, meta, prefix, pkg_name, install_root_abs)? {
                    if let Ok(m) = fs::symlink_metadata(&target) {
                        if m.is_dir() && !m.file_type().is_symlink() {
                            let _ = fs::remove_dir_all(&target);
                        } else {
                            let _ = fs::remove_file(&target);
                        }
                    }
                }
            }
            "link_children" => {
                let source = resolve_step_path_obj(
                    step.get("source"),
                    meta,
                    prefix,
                    pkg_name,
                    install_root_abs,
                )?;
                let target = resolve_step_path_obj(
                    step.get("target"),
                    meta,
                    prefix,
                    pkg_name,
                    install_root_abs,
                )?;
                if source.is_dir() {
                    fs::create_dir_all(&target)
                        .map_err(|e| format!("post_install link_children mkdir failed: {}", e))?;
                    if let Ok(entries) = fs::read_dir(&source) {
                        for entry in entries.flatten() {
                            let sp = entry.path();
                            let dp = target.join(entry.file_name());
                            let _ = fs::remove_file(&dp);
                            symlink(&sp, &dp).map_err(|e| {
                                format!("post_install link_children symlink failed: {}", e)
                            })?;
                            record_if_exposed(&dp, prefix, &mut created_exposed);
                        }
                    }
                }
            }
            "run" => {
                let cmd_path = resolve_step_path_obj(
                    step.get("command"),
                    meta,
                    prefix,
                    pkg_name,
                    install_root_abs,
                )?;
                // Only run binaries strictly inside this package's install root or prefix/bin
                if !(cmd_path.starts_with(install_root_abs)
                    || cmd_path.starts_with(prefix.join("bin")))
                {
                    return Err(format!(
                        "Refusing post_install run command outside package prefix: {}",
                        cmd_path.display()
                    ));
                }
                if cmd_path.exists() {
                    let mut raw_args = Vec::new();
                    if let Some(toml::Value::Array(arr)) = step.get("args") {
                        for a in arr {
                            if let Some(s) = a.as_str() {
                                let expanded = expand_post_install_template(
                                    s,
                                    meta,
                                    prefix,
                                    pkg_name,
                                    install_root_abs,
                                );
                                raw_args.push(expanded.to_string_lossy().to_string());
                            }
                        }
                    }
                    let status = Command::new(&cmd_path)
                        .args(&raw_args)
                        .status()
                        .map_err(|e| {
                            format!("post_install run {} failed: {}", cmd_path.display(), e)
                        })?;
                    if !status.success() {
                        return Err(format!(
                            "post_install command {} exited with {}",
                            cmd_path.display(),
                            status
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(created_exposed)
}

/// Builds a `RelocationContext` using currently cached dependency roots plus any pending nodes.
pub fn build_relocation_context(
    prefix_abs: &Path,
    self_name: &str,
    self_pkg_ver: &str,
    self_root_abs: &Path,
    cache: &UpdateCache,
) -> RelocationContext {
    let mut dep_roots_abs = HashMap::new();
    let mut dep_opt_abs = HashMap::new();

    for app in &cache.apps {
        if app.managed && app.package_type == PackageType::Tool {
            let lower = app.name.to_lowercase();
            if let Some(ref root_rel) = app.install_root {
                dep_roots_abs.insert(lower.clone(), prefix_abs.join(root_rel));
            }
            dep_opt_abs.insert(lower, prefix_abs.join("opt").join(&app.name));
        }
    }

    RelocationContext {
        prefix_abs: prefix_abs.to_path_buf(),
        self_name: self_name.to_string(),
        self_pkg_ver: self_pkg_ver.to_string(),
        self_root_abs: self_root_abs.to_path_buf(),
        dep_roots_abs,
        dep_opt_abs,
        patch_binary_prefixes: false,
    }
}

/// Installs an extracted & relocated bottle root into `prefix` with pre-flight collision checks,
/// atomic directory swaps + rollback, quarantine stripping, `opt/` symlink, and `post_install_steps`.
pub fn install_extracted_bottle_to_prefix(
    bottle_root: &Path,
    recipe: &Recipe,
    pkg_version: &str,
    cellar: &str,
    is_requested: bool,
    prefix: &Path,
    cache: &UpdateCache,
) -> Result<InstalledToolRecord, String> {
    install_extracted_bottle_to_prefix_with_opts(
        bottle_root,
        recipe,
        pkg_version,
        cellar,
        is_requested,
        prefix,
        cache,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn install_extracted_bottle_to_prefix_with_opts(
    bottle_root: &Path,
    recipe: &Recipe,
    pkg_version: &str,
    cellar: &str,
    is_requested: bool,
    prefix: &Path,
    cache: &UpdateCache,
    patch_binary_prefixes: bool,
) -> Result<InstalledToolRecord, String> {
    let is_keg_only = recipe.is_keg_only();
    let kind = classify_bottle_root(bottle_root, is_requested, is_keg_only);
    let link_overwrite = recipe
        .homebrew_formula
        .as_ref()
        .map(|m| m.link_overwrite.as_slice())
        .unwrap_or(&[]);

    let install_root_rel = match kind {
        BottleKind::LibraryDep => format!("deps/{}/{}", recipe.name, pkg_version),
        BottleKind::CliTool | BottleKind::KegOnlyTool => {
            format!("pkg/{}/{}", recipe.name, pkg_version)
        }
    };
    let install_root_abs = prefix.join(&install_root_rel);

    let mut exposed_rel_paths = collect_exposed_rel_paths(bottle_root, kind);
    check_preflight_file_collisions(
        &exposed_rel_paths,
        &recipe.name,
        link_overwrite,
        prefix,
        cache,
    )?;

    // Relocate Mach-O binaries & text placeholders before moving files into place
    let mut ctx = build_relocation_context(prefix, &recipe.name, pkg_version, &install_root_abs, cache);
    ctx.patch_binary_prefixes = patch_binary_prefixes;
    if let Some(ref meta) = recipe.homebrew_formula {
        for dep in &meta.dependencies.runtime {
            let lower = dep.to_lowercase();
            ctx.dep_opt_abs
                .entry(lower)
                .or_insert_with(|| prefix.join("opt").join(dep));
        }
    }
    relocate_bottle_contents(bottle_root, cellar, &ctx)?;

    // Strip quarantine on staged bottle
    if recipe.quarantine_strip {
        let _ = local::remove_quarantine(bottle_root);
    }

    // Install private root (`deps/<name>/<ver>` or `pkg/<name>/<ver>`) atomically
    let private_subdirs: &[&str] = match kind {
        BottleKind::LibraryDep | BottleKind::KegOnlyTool => {
            &["bin", "sbin", "lib", "include", "share", "libexec", "Frameworks", "etc"]
        }
        BottleKind::CliTool => &["lib", "include", "libexec", "Frameworks"],
    };

    let has_private_content = private_subdirs
        .iter()
        .any(|s| bottle_root.join(s).exists())
        || kind != BottleKind::CliTool;

    let backup_root = if install_root_abs.exists() {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let bak = install_root_abs.with_file_name(format!("{}.rpm-bak-{}", pkg_version, ts));
        fs::rename(&install_root_abs, &bak)
            .map_err(|e| format!("Failed backing up {}: {}", install_root_abs.display(), e))?;
        Some(bak)
    } else {
        None
    };

    let copy_private = (|| -> Result<(), String> {
        if has_private_content {
            fs::create_dir_all(&install_root_abs).map_err(|e| {
                format!(
                    "Failed creating install root {}: {}",
                    install_root_abs.display(),
                    e
                )
            })?;
            for sub in private_subdirs {
                let src_sub = bottle_root.join(sub);
                if src_sub.is_dir() {
                    copy_dir_recursive_overwrite(&src_sub, &install_root_abs.join(sub))?;
                }
            }
        }
        Ok(())
    })();

    if let Err(err) = copy_private {
        let _ = fs::remove_dir_all(&install_root_abs);
        if let Some(ref bak) = backup_root {
            let _ = fs::rename(bak, &install_root_abs);
        }
        return Err(err);
    }

    // Copy exposed files (`bin/`, `sbin/`, `share/`) with per-file rollback on failure
    let mut backups: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let exposed_res = (|| -> Result<(), String> {
        for rel in &exposed_rel_paths {
            let src = bottle_root.join(rel);
            let dst = prefix.join(rel);
            let bak_opt = if fs::symlink_metadata(&dst).is_ok() {
                let bak = dst.with_extension(format!("rpm-bak-{}", std::process::id()));
                fs::rename(&dst, &bak)
                    .map_err(|e| format!("Failed backing up {}: {}", dst.display(), e))?;
                Some(bak)
            } else {
                None
            };
            backups.push((dst.clone(), bak_opt));
            copy_exposed_entry_with_symlink_rewrite(
                &src,
                &dst,
                rel,
                bottle_root,
                &install_root_rel,
                &ctx,
            )?;
        }
        Ok(())
    })();

    let rollback_install = |backups: Vec<(PathBuf, Option<PathBuf>)>,
                            backup_root: Option<PathBuf>,
                            opt_restore: Option<(PathBuf, Option<PathBuf>)>| {
        for (dst, bak_opt) in backups.into_iter().rev() {
            let _ = fs::remove_file(&dst);
            if let Some(bak) = bak_opt {
                let _ = fs::rename(bak, &dst);
            }
        }
        let _ = fs::remove_dir_all(&install_root_abs);
        if let Some(bak) = backup_root {
            let _ = fs::rename(bak, &install_root_abs);
        }
        if let Some((opt_link_path, prev_opt_target)) = opt_restore {
            let _ = fs::remove_file(&opt_link_path);
            if let Some(prev_target) = prev_opt_target {
                let _ = symlink(&prev_target, &opt_link_path);
            }
        }
    };

    if let Err(err) = exposed_res {
        rollback_install(backups, backup_root, None);
        return Err(err);
    }

    let opt_link_path = prefix.join("opt").join(&recipe.name);
    let prev_opt_target = fs::read_link(&opt_link_path).ok();

    let finalize_res = (|| -> Result<(std::collections::BTreeMap<String, String>, Option<String>), String> {
        // Pacman-style etc/ config copy (never clobber user edits; skip bash_completion.d)
        let prev_configs = cache
            .find_by_type(&recipe.name, PackageType::Tool)
            .map(|a| &a.config_files);
        let config_files = copy_etc_configs_tracked(bottle_root, prefix, prev_configs)?;

        // Create/update opt/<name> symlink if private root exists
        let recorded_root = if has_private_content {
            update_opt_symlink(prefix, &recipe.name, &install_root_rel)?;
            Some(install_root_rel.clone())
        } else {
            None
        };

        // Strip quarantine at final destinations
        if recipe.quarantine_strip {
            if install_root_abs.exists() {
                let _ = local::remove_quarantine(&install_root_abs);
            }
            for rel in &exposed_rel_paths {
                let p = prefix.join(rel);
                if fs::symlink_metadata(&p)
                    .map(|m| !m.file_type().is_symlink())
                    .unwrap_or(false)
                {
                    let _ = local::remove_quarantine(&p);
                }
            }
        }

        // Execute declarative post_install_steps
        if let Some(ref meta) = recipe.homebrew_formula {
            if !meta.post_install_steps.is_empty() {
                let extra_exposed =
                    run_post_install_steps_tracking(meta, &recipe.name, prefix, &install_root_abs)?;
                for rel in extra_exposed {
                    if !exposed_rel_paths.iter().any(|existing| existing == &rel) {
                        exposed_rel_paths.push(rel);
                    }
                }
            }
        }

        Ok((config_files, recorded_root))
    })();

    let (config_files, recorded_root) = match finalize_res {
        Ok(res) => res,
        Err(err) => {
            rollback_install(backups, backup_root, Some((opt_link_path, prev_opt_target)));
            return Err(err);
        }
    };

    // Remove per-file and root backups only after finalization and post_install_steps succeed
    for (_, bak_opt) in backups {
        if let Some(bak) = bak_opt {
            let _ = fs::remove_file(bak);
        }
    }
    if let Some(bak) = backup_root {
        let _ = fs::remove_dir_all(bak);
    }

    Ok(InstalledToolRecord {
        install_root_rel: recorded_root,
        installed_files: exposed_rel_paths,
        config_files,
        is_library_dep: kind == BottleKind::LibraryDep,
        keg_only: is_keg_only,
    })
}

/// Promotes an auto-installed dependency to `installed_on_request = true` without re-downloading.
pub fn promote_dependency(cache: &mut UpdateCache, name: &str) -> bool {
    if let Some(entry) = cache.find_by_type_mut(name, PackageType::Tool) {
        if entry.managed && !entry.installed_on_request {
            entry.installed_on_request = true;
            cache.touch();
            return true;
        }
    }
    false
}

/// Adds `parent` to `dep_name`'s `required_by` list if not already present.
pub fn record_dependency_edge(cache: &mut UpdateCache, dep_name: &str, parent: &str) {
    if let Some(entry) = cache.find_by_type_mut(dep_name, PackageType::Tool) {
        if !entry
            .required_by
            .iter()
            .any(|x| x.eq_ignore_ascii_case(parent))
        {
            entry.required_by.push(parent.to_string());
            cache.touch();
        }
    }
}

fn prune_empty_parent_dirs(path: &Path, stop_at: &Path) {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir == stop_at || !dir.starts_with(stop_at) {
            break;
        }
        // Keep top-level bin/ and sbin/ (registered in /etc/paths.d/rpm),
        // but prune empty deps/, pkg/, opt/, share/, etc/, var/ directories.
        if dir.parent() == Some(stop_at) {
            let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, "bin" | "sbin") {
                break;
            }
        }
        if fs::read_dir(dir).map(|mut d| d.next().is_none()).unwrap_or(false) {
            let _ = fs::remove_dir(dir);
            cur = dir.parent();
        } else {
            break;
        }
    }
}

/// Removes stale exposed files dropped in a tool upgrade and prunes the superseded
/// `pkg/<name>/<old_ver>` directory (library deps in `deps/` remain version-isolated).
pub fn cleanup_superseded_tool_install(
    prev: &CachedApp,
    new_record: &InstalledToolRecord,
    prefix: &Path,
) {
    for old_rel in &prev.installed_files {
        if !new_record.installed_files.iter().any(|n| n == old_rel) {
            let p = prefix.join(old_rel);
            if fs::symlink_metadata(&p).is_ok() {
                let _ = fs::remove_file(&p);
                prune_empty_parent_dirs(&p, prefix);
            }
        }
    }

    if !prev.is_library_dep {
        if let Some(ref old_root) = prev.install_root {
            if Some(old_root) != new_record.install_root_rel.as_ref() {
                let old_abs = prefix.join(old_root);
                if old_abs.exists() {
                    let _ = fs::remove_dir_all(&old_abs);
                    prune_empty_parent_dirs(&old_abs, prefix);
                }
            }
        }
    }
}

fn remove_tool_files_and_cache(
    entry: &CachedApp,
    prefix: &Path,
    cache: &mut UpdateCache,
    recipes_dir: &Path,
) {
    for rel in &entry.installed_files {
        let p = prefix.join(rel);
        if fs::symlink_metadata(&p).is_ok() {
            let _ = fs::remove_file(&p);
            prune_empty_parent_dirs(&p, prefix);
        }
    }

    for (rel, orig_hash) in &entry.config_files {
        let p = prefix.join(rel);
        if fs::symlink_metadata(&p).is_ok() {
            let matches_orig = !orig_hash.is_empty()
                && sha256_file(&p).ok().as_deref() == Some(orig_hash.as_str());
            if matches_orig {
                let _ = fs::remove_file(&p);
                prune_empty_parent_dirs(&p, prefix);
            } else {
                println!(
                    "  \x1b[90mPreserved modified config: {}\x1b[0m",
                    p.display()
                );
            }
        }
    }

    if let Some(ref root_rel) = entry.install_root {
        let root_abs = prefix.join(root_rel);
        if root_abs.exists() {
            let _ = fs::remove_dir_all(&root_abs);
            prune_empty_parent_dirs(&root_abs, prefix);
        }
        let opt_link = prefix.join("opt").join(&entry.name);
        if let Ok(target) = fs::read_link(&opt_link) {
            if target == PathBuf::from("..").join(root_rel) || target == root_abs {
                let _ = fs::remove_file(&opt_link);
                prune_empty_parent_dirs(&opt_link, prefix);
            }
        }
    }

    // Remove auto-generated formula recipe under recipes/homebrew/formula/
    let hb_recipe = recipes_dir
        .join("homebrew")
        .join("formula")
        .join(format!("{}.toml", entry.name.to_lowercase()));
    if hb_recipe.exists() {
        let _ = fs::remove_file(hb_recipe);
    }

    let name_removed = entry.name.clone();
    cache.remove_by_type(&name_removed, PackageType::Tool);

    for other in &mut cache.apps {
        other
            .required_by
            .retain(|r| !r.eq_ignore_ascii_case(&name_removed));
    }
    cache.touch();
}

/// Uninstalls a managed CLI tool under `prefix`, refusing if other tools depend on it,
/// and cascading removal of any orphaned dependencies (`installed_on_request == false && required_by.is_empty()`).
/// Returns the names of auto-cleaned orphaned dependencies.
pub fn uninstall_tool_in_prefix(
    name: &str,
    prefix: &Path,
    cache: &mut UpdateCache,
    recipes_dir: &Path,
) -> Result<Vec<String>, String> {
    let entry = cache
        .find_by_type(name, PackageType::Tool)
        .filter(|a| a.managed)
        .cloned()
        .ok_or_else(|| {
            format!(
                "Tool '{}' is not installed as an rpm-managed tool.",
                name
            )
        })?;

    if !entry.required_by.is_empty() {
        return Err(format!(
            "Cannot uninstall '{}' because it is required by: {}",
            entry.name,
            entry.required_by.join(", ")
        ));
    }

    remove_tool_files_and_cache(&entry, prefix, cache, recipes_dir);

    // Cascading orphan cleanup
    let mut auto_cleaned = Vec::new();
    loop {
        let orphans = cache.orphaned_dependencies();
        if orphans.is_empty() {
            break;
        }
        for orphan in orphans {
            remove_tool_files_and_cache(&orphan, prefix, cache, recipes_dir);
            auto_cleaned.push(orphan.name);
        }
    }

    Ok(auto_cleaned)
}

/// Convenience wrapper for uninstalling a managed CLI tool from the active `tool_prefix()`.
pub fn uninstall_tool(name: &str) -> Result<Vec<String>, String> {
    let mut cache = cache::load_cache_or_empty()?;
    let prefix = paths::tool_prefix_abs();
    let recipes_dir = paths::recipes_dir();
    let cleaned = uninstall_tool_in_prefix(name, &prefix, &mut cache, &recipes_dir)?;
    cache::save_cache(&cache)?;
    println!("  \x1b[32m✓\x1b[0m {} uninstalled.", name);
    if !cleaned.is_empty() {
        println!(
            "  \x1b[90mAuto-removed unused dependencies: {}\x1b[0m",
            cleaned.join(", ")
        );
    }
    Ok(cleaned)
}

/// Performs post-upgrade orphan cleanup on `cache` under the active `tool_prefix()`.
pub fn cleanup_orphaned_dependencies_in_prefix(
    prefix: &Path,
    cache: &mut UpdateCache,
    recipes_dir: &Path,
) -> Vec<String> {
    let mut auto_cleaned = Vec::new();
    loop {
        let orphans = cache.orphaned_dependencies();
        if orphans.is_empty() {
            break;
        }
        for orphan in orphans {
            remove_tool_files_and_cache(&orphan, prefix, cache, recipes_dir);
            auto_cleaned.push(orphan.name);
        }
    }
    auto_cleaned
}

/// High-level helper used by `installer.rs`: extracts a downloaded bottle tarball in staging,
/// installs it into `tool_prefix_abs()`, and updates `cache.toml`.
#[allow(clippy::too_many_arguments)]
pub fn install_tool_archive_to_system(
    archive_path: &Path,
    recipe: &Recipe,
    pkg_version: &str,
    cellar: &str,
    download_url: &str,
    sha256: String,
    is_requested: bool,
    required_by: &[String],
    patch_binary_prefixes: bool,
) -> Result<(), String> {
    let extract_root = paths::staging_dir().join(format!(
        "extract-tool-{}-{}",
        recipe.name,
        std::process::id()
    ));

    let res = (|| -> Result<(), String> {
        let bottle_root =
            extract_bottle_tarball(archive_path, &extract_root, &recipe.name, pkg_version)?;
        let mut cache = cache::load_cache_or_empty()?;
        let prev = cache.find_by_type(&recipe.name, PackageType::Tool).cloned();

        let effective_requested = is_requested
            || prev
                .as_ref()
                .map(|p| p.managed && p.installed_on_request)
                .unwrap_or(false);

        let prefix = paths::tool_prefix_abs();
        let record = install_extracted_bottle_to_prefix_with_opts(
            &bottle_root,
            recipe,
            pkg_version,
            cellar,
            effective_requested,
            &prefix,
            &cache,
            patch_binary_prefixes,
        )?;

        if let Some(ref prev_entry) = prev {
            if prev_entry.managed {
                cleanup_superseded_tool_install(prev_entry, &record, &prefix);
            }
        }

        let mut merged_required_by = prev
            .as_ref()
            .map(|p| p.required_by.clone())
            .unwrap_or_default();
        for req in required_by {
            if !merged_required_by
                .iter()
                .any(|x| x.eq_ignore_ascii_case(req))
            {
                merged_required_by.push(req.clone());
            }
        }

        let rebuild = recipe
            .homebrew_formula
            .as_ref()
            .and_then(|f| f.bottle.as_ref())
            .map(|b| b.rebuild)
            .unwrap_or(0);

        cache.upsert_by_type(CachedApp {
            name: recipe.name.clone(),
            package_type: PackageType::Tool,
            local_version: pkg_version.to_string(),
            remote_version: pkg_version.to_string(),
            download_url: download_url.to_string(),
            update_available: false,
            managed: true,
            sha256: Some(sha256),
            installed_files: record.installed_files,
            install_root: record.install_root_rel,
            installed_on_request: effective_requested,
            required_by: merged_required_by,
            is_library_dep: record.is_library_dep,
            keg_only: record.keg_only,
            bottle_rebuild: rebuild,
            config_files: record.config_files,
        });
        cache::save_cache(&cache)?;
        Ok(())
    })();

    let _ = fs::remove_dir_all(&extract_root);
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formula::parse_formula_json_value;

    fn make_tool_recipe(name: &str, keg_only: bool, conflicts: Vec<&str>) -> Recipe {
        let val = serde_json::json!({
            "name": name,
            "full_name": name,
            "versions": { "stable": "1.0.0", "bottle": true },
            "keg_only": keg_only,
            "conflicts_with": conflicts,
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
    }

    #[test]
    fn test_parse_otool_l_output() {
        let sample = r#"
/tmp/libfoo.1.dylib:
Load command 0
      cmd LC_SEGMENT_64
  cmdsize 72
Load command 1
          cmd LC_ID_DYLIB
      cmdsize 80
         name @@HOMEBREW_PREFIX@@/opt/libfoo/lib/libfoo.1.dylib (offset 24)
   time stamp 2 Wed Dec 31 19:00:02 1969
Load command 2
          cmd LC_LOAD_DYLIB
      cmdsize 88
         name @@HOMEBREW_PREFIX@@/opt/oniguruma/lib/libonig.5.dylib (offset 24)
Load command 3
          cmd LC_LOAD_WEAK_DYLIB
      cmdsize 64
         name /opt/homebrew/Cellar/zlib/1.3/lib/libz.1.dylib (offset 24)
Load command 4
          cmd LC_REEXPORT_DYLIB
      cmdsize 64
         name @@HOMEBREW_CELLAR@@/libfoo/1.0.0/lib/libbar.1.dylib (offset 24)
Load command 5
          cmd LC_RPATH
      cmdsize 48
         path @@HOMEBREW_PREFIX@@/lib (offset 12)
"#;
        let parsed = parse_otool_l_output(sample);
        assert_eq!(
            parsed.id.as_deref(),
            Some("@@HOMEBREW_PREFIX@@/opt/libfoo/lib/libfoo.1.dylib")
        );
        assert_eq!(
            parsed.dylibs,
            vec![
                "@@HOMEBREW_PREFIX@@/opt/oniguruma/lib/libonig.5.dylib",
                "/opt/homebrew/Cellar/zlib/1.3/lib/libz.1.dylib",
                "@@HOMEBREW_CELLAR@@/libfoo/1.0.0/lib/libbar.1.dylib",
            ]
        );
        assert_eq!(parsed.rpaths, vec!["@@HOMEBREW_PREFIX@@/lib"]);
    }

    #[test]
    fn test_compute_relocated_path_variants() {
        let mut dep_roots = HashMap::new();
        dep_roots.insert(
            "oniguruma".to_string(),
            PathBuf::from("/opt/rpm/deps/oniguruma/6.9.9"),
        );
        let mut dep_opt = HashMap::new();
        dep_opt.insert(
            "oniguruma".to_string(),
            PathBuf::from("/opt/rpm/opt/oniguruma"),
        );

        let ctx = RelocationContext {
            prefix_abs: PathBuf::from("/opt/rpm"),
            self_name: "jq".to_string(),
            self_pkg_ver: "1.7.1".to_string(),
            self_root_abs: PathBuf::from("/opt/rpm/pkg/jq/1.7.1"),
            dep_roots_abs: dep_roots,
            dep_opt_abs: dep_opt,
            patch_binary_prefixes: false,
        };

        assert_eq!(
            compute_relocated_path(
                "@@HOMEBREW_PREFIX@@/opt/oniguruma/lib/libonig.5.dylib",
                &ctx,
                false
            )
            .as_deref(),
            Some("/opt/rpm/deps/oniguruma/6.9.9/lib/libonig.5.dylib")
        );
        assert_eq!(
            compute_relocated_path(
                "@@HOMEBREW_PREFIX@@/opt/oniguruma/lib/libonig.5.dylib",
                &ctx,
                true
            )
            .as_deref(),
            Some("/opt/rpm/opt/oniguruma/lib/libonig.5.dylib")
        );
        assert_eq!(
            compute_relocated_path(
                "@@HOMEBREW_CELLAR@@/jq/1.7.1/lib/libjq.1.dylib",
                &ctx,
                false
            )
            .as_deref(),
            Some("/opt/rpm/pkg/jq/1.7.1/lib/libjq.1.dylib")
        );
        assert_eq!(
            compute_relocated_path(
                "/opt/homebrew/opt/oniguruma/lib/libonig.5.dylib",
                &ctx,
                false
            )
            .as_deref(),
            Some("/opt/rpm/deps/oniguruma/6.9.9/lib/libonig.5.dylib")
        );
        assert_eq!(
            compute_relocated_path("/usr/lib/libSystem.B.dylib", &ctx, false),
            None
        );
    }

    #[test]
    fn test_real_macho_relocation_codesign_and_execution() {
        if Command::new("cc").arg("--version").output().is_err() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("pfx");
        let dep_lib_dir = prefix.join("deps/libdemo/1.0/lib");
        let tool_bin_dir = prefix.join("pkg/democli/1.0/bin");
        fs::create_dir_all(&dep_lib_dir).unwrap();
        fs::create_dir_all(&tool_bin_dir).unwrap();

        let src_dir = tmp.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(
            src_dir.join("demo.c"),
            "int demo_val(void) { return 42; }\n",
        )
        .unwrap();
        fs::write(
            src_dir.join("main.c"),
            "extern int demo_val(void); int main(void) { return demo_val() == 42 ? 0 : 1; }\n",
        )
        .unwrap();

        let dylib_path = dep_lib_dir.join("libdemo.dylib");
        let bin_path = tool_bin_dir.join("democli");

        // Build dylib with hardcoded Homebrew opt path and headerpad
        let s1 = Command::new("cc")
            .args([
                "-shared",
                "-Wl,-headerpad_max_install_names",
                "-install_name",
                "/opt/homebrew/opt/libdemo/lib/libdemo.dylib",
                "-o",
                dylib_path.to_str().unwrap(),
                src_dir.join("demo.c").to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(s1.success());

        // Link binary against the placeholder dylib path
        let s2 = Command::new("cc")
            .args([
                "-Wl,-headerpad_max_install_names",
                "-o",
                bin_path.to_str().unwrap(),
                src_dir.join("main.c").to_str().unwrap(),
                dylib_path.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(s2.success());

        assert!(is_macho_file(&dylib_path));
        assert!(is_macho_file(&bin_path));

        // Make binary read-only (0o555) like real Homebrew bottles
        let mut perms = fs::metadata(&bin_path).unwrap().permissions();
        perms.set_mode(0o555);
        fs::set_permissions(&bin_path, perms).unwrap();

        let mut dep_roots = HashMap::new();
        dep_roots.insert(
            "libdemo".to_string(),
            prefix.join("deps/libdemo/1.0"),
        );
        let ctx_dep = RelocationContext {
            prefix_abs: prefix.clone(),
            self_name: "libdemo".to_string(),
            self_pkg_ver: "1.0".to_string(),
            self_root_abs: prefix.join("deps/libdemo/1.0"),
            dep_roots_abs: HashMap::new(),
            dep_opt_abs: HashMap::new(),
            patch_binary_prefixes: false,
        };
        assert!(relocate_macho_file(&dylib_path, &ctx_dep).unwrap());

        let ctx_bin = RelocationContext {
            prefix_abs: prefix.clone(),
            self_name: "democli".to_string(),
            self_pkg_ver: "1.0".to_string(),
            self_root_abs: prefix.join("pkg/democli/1.0"),
            dep_roots_abs: dep_roots,
            dep_opt_abs: HashMap::new(),
            patch_binary_prefixes: false,
        };
        assert!(relocate_macho_file(&bin_path, &ctx_bin).unwrap());

        // Permissions preserved
        assert_eq!(
            fs::metadata(&bin_path).unwrap().permissions().mode() & 0o777,
            0o555
        );

        // Verify otool -l shows rewritten path and no remaining /opt/homebrew or @@HOMEBREW_ paths
        let otool_after = Command::new("otool")
            .args(["-l", bin_path.to_str().unwrap()])
            .output()
            .unwrap();
        let otool_str = String::from_utf8_lossy(&otool_after.stdout);
        assert!(otool_str.contains(dylib_path.to_str().unwrap()));
        assert!(!otool_str.contains("/opt/homebrew/"));
        assert!(!otool_str.contains("@@HOMEBREW_"));

        // Verify codesign & execute relocated binary!
        let verify = Command::new("codesign")
            .args(["--verify", bin_path.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(verify.success());

        let run = Command::new(&bin_path).status().unwrap();
        assert!(run.success());
    }

    #[test]
    fn test_bottle_classification_and_text_relocation() {
        let tmp = tempfile::tempdir().unwrap();
        let lib_bottle = tmp.path().join("onig/6.9.9");
        fs::create_dir_all(lib_bottle.join("lib")).unwrap();
        fs::create_dir_all(lib_bottle.join("bin")).unwrap();
        fs::write(lib_bottle.join("lib/libonig.5.dylib"), b"fake").unwrap();
        fs::write(
            lib_bottle.join("bin/onig-config"),
            "#!/bin/sh\necho @@HOMEBREW_PREFIX@@/lib\n",
        )
        .unwrap();

        // Read-only script (0o444)
        let mut p = fs::metadata(lib_bottle.join("bin/onig-config"))
            .unwrap()
            .permissions();
        p.set_mode(0o444);
        fs::set_permissions(lib_bottle.join("bin/onig-config"), p).unwrap();

        assert_eq!(
            classify_bottle_root(&lib_bottle, true, false),
            BottleKind::LibraryDep
        );
        assert_eq!(
            classify_bottle_root(&lib_bottle, true, true),
            BottleKind::KegOnlyTool
        );

        let cli_bottle = tmp.path().join("jq/1.7.1");
        fs::create_dir_all(cli_bottle.join("bin")).unwrap();
        fs::write(cli_bottle.join("bin/jq"), b"binary").unwrap();
        assert_eq!(
            classify_bottle_root(&cli_bottle, true, false),
            BottleKind::CliTool
        );

        // Text relocation on read-only script
        let ctx = RelocationContext {
            prefix_abs: PathBuf::from("/opt/rpm"),
            self_name: "oniguruma".to_string(),
            self_pkg_ver: "6.9.9".to_string(),
            self_root_abs: PathBuf::from("/opt/rpm/deps/oniguruma/6.9.9"),
            dep_roots_abs: HashMap::new(),
            dep_opt_abs: HashMap::new(),
            patch_binary_prefixes: false,
        };
        relocate_bottle_contents(&lib_bottle, ":any", &ctx).unwrap();
        let script = fs::read_to_string(lib_bottle.join("bin/onig-config")).unwrap();
        assert_eq!(script, "#!/bin/sh\necho /opt/rpm/lib\n");
    }

    #[test]
    fn test_tarball_install_collisions_promotion_and_cascading_uninstall() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        let recipes_dir = tmp.path().join("recipes");
        fs::create_dir_all(prefix.join("bin")).unwrap();
        fs::create_dir_all(recipes_dir.join("homebrew/formula")).unwrap();

        // 1. Unmanaged collision check
        fs::write(prefix.join("bin/jq"), b"user custom jq").unwrap();
        let jq_stage = tmp.path().join("stage_jq/jq/1.7.1");
        fs::create_dir_all(jq_stage.join("bin")).unwrap();
        fs::write(jq_stage.join("bin/jq"), b"brew jq").unwrap();

        let jq_rec = make_tool_recipe("jq", false, vec![]);
        let mut cache = UpdateCache::new(vec![]);
        let err = install_extracted_bottle_to_prefix(
            &jq_stage,
            &jq_rec,
            "1.7.1",
            ":any",
            true,
            &prefix,
            &cache,
        )
        .unwrap_err();
        assert!(err.contains("unmanaged file"));

        // Remove unmanaged blocker, install dependency `oniguruma` then `jq`
        fs::remove_file(prefix.join("bin/jq")).unwrap();

        let onig_stage = tmp.path().join("stage_onig/oniguruma/6.9.9");
        fs::create_dir_all(onig_stage.join("lib")).unwrap();
        fs::create_dir_all(onig_stage.join("bin")).unwrap();
        fs::write(onig_stage.join("lib/libonig.5.dylib"), b"dylib").unwrap();
        fs::write(onig_stage.join("bin/onig-config"), b"cfg").unwrap();

        let onig_rec = make_tool_recipe("oniguruma", false, vec![]);
        let onig_installed = install_extracted_bottle_to_prefix(
            &onig_stage,
            &onig_rec,
            "6.9.9",
            ":any",
            false,
            &prefix,
            &cache,
        )
        .unwrap();
        assert!(onig_installed.is_library_dep);
        assert!(onig_installed.installed_files.is_empty());
        assert!(!prefix.join("bin/onig-config").exists());
        assert!(prefix.join("deps/oniguruma/6.9.9/lib/libonig.5.dylib").exists());
        assert!(prefix.join("opt/oniguruma").is_symlink());

        cache.upsert_by_type(CachedApp {
            name: "oniguruma".to_string(),
            package_type: PackageType::Tool,
            local_version: "6.9.9".to_string(),
            remote_version: "6.9.9".to_string(),
            managed: true,
            install_root: onig_installed.install_root_rel,
            installed_on_request: false,
            required_by: vec!["jq".to_string()],
            is_library_dep: true,
            ..Default::default()
        });

        // Create a real tar.gz archive for jq and test extract_bottle_tarball
        let tar_src = tmp.path().join("tar_src");
        fs::create_dir_all(tar_src.join("jq/1.7.1/bin")).unwrap();
        fs::create_dir_all(tar_src.join("jq/1.7.1/share/man/man1")).unwrap();
        fs::create_dir_all(tar_src.join("jq/1.7.1/etc")).unwrap();
        fs::write(tar_src.join("jq/1.7.1/bin/jq"), b"jq binary").unwrap();
        fs::write(tar_src.join("jq/1.7.1/share/man/man1/jq.1"), b"manpage").unwrap();
        fs::write(tar_src.join("jq/1.7.1/etc/jq.conf"), b"default=1").unwrap();

        let tarball = tmp.path().join("jq-1.7.1.tar.gz");
        let t_status = Command::new("tar")
            .args([
                "-czf",
                tarball.to_str().unwrap(),
                "-C",
                tar_src.to_str().unwrap(),
                "jq",
            ])
            .status()
            .unwrap();
        assert!(t_status.success());

        let extracted = extract_bottle_tarball(
            &tarball,
            &tmp.path().join("extracted"),
            "jq",
            "1.7.1",
        )
        .unwrap();

        let jq_installed = install_extracted_bottle_to_prefix(
            &extracted,
            &jq_rec,
            "1.7.1",
            ":any",
            true,
            &prefix,
            &cache,
        )
        .unwrap();
        assert!(!jq_installed.is_library_dep);
        assert!(prefix.join("bin/jq").exists());
        assert!(prefix.join("share/man/man1/jq.1").exists());
        assert_eq!(
            fs::read_to_string(prefix.join("etc/jq.conf")).unwrap(),
            "default=1"
        );

        // User edits etc/jq.conf -> reinstall must preserve user edit
        fs::write(prefix.join("etc/jq.conf"), b"user=custom").unwrap();
        cache.upsert_by_type(CachedApp {
            name: "jq".to_string(),
            package_type: PackageType::Tool,
            local_version: "1.7.1".to_string(),
            remote_version: "1.7.1".to_string(),
            managed: true,
            installed_files: jq_installed.installed_files.clone(),
            ..Default::default()
        });
        install_extracted_bottle_to_prefix(
            &extracted,
            &jq_rec,
            "1.7.1",
            ":any",
            true,
            &prefix,
            &cache,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(prefix.join("etc/jq.conf")).unwrap(),
            "user=custom"
        );

        // Inter-tool file collision refused unless link_overwrite allows it
        let evil_rec = make_tool_recipe("evil-jq", false, vec![]);
        let col_err = check_preflight_file_collisions(
            &["bin/jq".to_string()],
            "evil-jq",
            &[],
            &prefix,
            &cache,
        )
        .unwrap_err();
        assert!(col_err.contains("already owned by rpm-managed tool 'jq'"));
        assert!(check_preflight_file_collisions(
            &["bin/jq".to_string()],
            evil_rec.name.as_str(),
            &["bin/jq".to_string()],
            &prefix,
            &cache,
        )
        .is_ok());

        // Cannot uninstall oniguruma while jq depends on it
        let dep_err =
            uninstall_tool_in_prefix("oniguruma", &prefix, &mut cache, &recipes_dir).unwrap_err();
        assert!(dep_err.contains("required by: jq"));

        // Uninstalling jq cascades and auto-cleans orphaned oniguruma + formula recipe
        fs::write(recipes_dir.join("homebrew/formula/jq.toml"), "name = \"jq\"").unwrap();
        let cleaned =
            uninstall_tool_in_prefix("jq", &prefix, &mut cache, &recipes_dir).unwrap();
        assert_eq!(cleaned, vec!["oniguruma"]);
        assert!(!prefix.join("bin/jq").exists());
        assert!(!prefix.join("deps/oniguruma/6.9.9").exists());
        assert!(!prefix.join("opt/oniguruma").exists());
        assert!(!recipes_dir.join("homebrew/formula/jq.toml").exists());
        assert!(cache.apps.is_empty());
    }

    #[test]
    fn test_dependency_promotion_and_version_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        let recipes_dir = tmp.path().join("recipes");
        fs::create_dir_all(&prefix).unwrap();
        fs::create_dir_all(&recipes_dir).unwrap();

        let dep_v1 = tmp.path().join("libx/1.0");
        let dep_v2 = tmp.path().join("libx/2.0");
        fs::create_dir_all(dep_v1.join("lib")).unwrap();
        fs::create_dir_all(dep_v2.join("lib")).unwrap();
        fs::write(dep_v1.join("lib/libx.1.dylib"), b"v1").unwrap();
        fs::write(dep_v2.join("lib/libx.2.dylib"), b"v2").unwrap();

        let rec = make_tool_recipe("libx", false, vec![]);
        let mut cache = UpdateCache::new(vec![]);

        let r1 = install_extracted_bottle_to_prefix(
            &dep_v1, &rec, "1.0", ":any", false, &prefix, &cache,
        )
        .unwrap();
        let r2 = install_extracted_bottle_to_prefix(
            &dep_v2, &rec, "2.0", ":any", false, &prefix, &cache,
        )
        .unwrap();

        assert!(prefix.join("deps/libx/1.0/lib/libx.1.dylib").exists());
        assert!(prefix.join("deps/libx/2.0/lib/libx.2.dylib").exists());
        assert_ne!(r1.install_root_rel, r2.install_root_rel);

        // Promotion flips installed_on_request = true and prevents orphan cleanup
        cache.upsert_by_type(CachedApp {
            name: "cmake".to_string(),
            package_type: PackageType::Tool,
            managed: true,
            installed_on_request: false,
            required_by: vec!["foo".to_string()],
            ..Default::default()
        });
        assert!(promote_dependency(&mut cache, "cmake"));
        assert!(cache.find_by_type("cmake", PackageType::Tool).unwrap().installed_on_request);
        assert!(cache.orphaned_dependencies().is_empty());
    }

    #[test]
    fn test_post_install_steps_execution_and_traversal_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        let root_abs = prefix.join("pkg/openssl@3/3.4.0");
        fs::create_dir_all(prefix.join("etc/ca-certificates")).unwrap();
        fs::create_dir_all(&root_abs).unwrap();
        fs::write(prefix.join("etc/ca-certificates/cert.pem"), b"certs").unwrap();

        let val = serde_json::json!({
            "name": "openssl@3",
            "full_name": "openssl@3",
            "keg_only": true,
            "versions": { "stable": "3.4.0", "bottle": true },
            "post_install_defined": true,
            "post_install_steps": [
                {
                    "type": "mkdir_p",
                    "path": "{{pkgetc}}/certs"
                },
                {
                    "type": "symlink",
                    "source": { "path": "{{etc}}/ca-certificates/cert.pem" },
                    "target": { "path": "{{pkgetc}}/cert.pem" },
                    "force": true
                },
                {
                    "type": "touch",
                    "path": "{{var}}/openssl_ready"
                }
            ]
        });
        let rec = parse_formula_json_value(&val).unwrap();
        let meta = rec.homebrew_formula.as_ref().unwrap();
        run_post_install_steps(meta, "openssl@3", &prefix, &root_abs).unwrap();

        assert!(prefix.join("etc/openssl@3/certs").is_dir());
        assert!(prefix.join("etc/openssl@3/cert.pem").is_symlink());
        assert!(prefix.join("var/openssl_ready").exists());

        // Traversal outside prefix must be rejected
        let bad_val = serde_json::json!({
            "name": "bad",
            "full_name": "bad",
            "versions": { "stable": "1.0.0", "bottle": true },
            "post_install_steps": [
                { "type": "touch", "path": "/tmp/evil_outside_prefix" }
            ]
        });
        let bad_rec = parse_formula_json_value(&bad_val).unwrap();
        let err = run_post_install_steps(
            bad_rec.homebrew_formula.as_ref().unwrap(),
            "bad",
            &prefix,
            &root_abs,
        )
        .unwrap_err();
        assert!(err.contains("outside prefix"));
    }

    #[test]
    fn test_sbin_and_bin_symlinks_rewritten_correctly() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        let recipes_dir = tmp.path().join("recipes");
        fs::create_dir_all(&prefix).unwrap();
        fs::create_dir_all(&recipes_dir).unwrap();

        let bottle = tmp.path().join("stage/mytool/1.2.3");
        fs::create_dir_all(bottle.join("bin")).unwrap();
        fs::create_dir_all(bottle.join("sbin")).unwrap();
        fs::create_dir_all(bottle.join("libexec")).unwrap();
        fs::create_dir_all(bottle.join("lib/pkg")).unwrap();
        fs::create_dir_all(bottle.join("share/docs")).unwrap();

        fs::write(bottle.join("libexec/mydaemon"), b"daemon-body").unwrap();
        fs::write(bottle.join("bin/mytool"), b"tool-body").unwrap();
        fs::write(bottle.join("lib/pkg/cli.js"), b"js-body").unwrap();

        // Symlinks across bin/, sbin/, share/
        symlink("../libexec/mydaemon", bottle.join("sbin/mydaemon")).unwrap();
        symlink("../bin/mytool", bottle.join("sbin/mytool-admin")).unwrap();
        symlink("mydaemon", bottle.join("sbin/mydaemon-alias")).unwrap();
        symlink("../lib/pkg/cli.js", bottle.join("bin/cli-via-lib")).unwrap();
        symlink("../../libexec/mydaemon", bottle.join("share/docs/helper")).unwrap();

        let rec = make_tool_recipe("mytool", false, vec![]);
        let mut cache = UpdateCache::new(vec![]);
        let installed = install_extracted_bottle_to_prefix(
            &bottle,
            &rec,
            "1.2.3",
            ":any",
            true,
            &prefix,
            &cache,
        )
        .unwrap();

        // Verify symlinks exist and resolve to the exact intended contents
        assert!(prefix.join("sbin/mydaemon").is_symlink());
        assert_eq!(
            fs::read_to_string(prefix.join("sbin/mydaemon")).unwrap(),
            "daemon-body"
        );
        assert!(prefix.join("sbin/mytool-admin").is_symlink());
        assert_eq!(
            fs::read_to_string(prefix.join("sbin/mytool-admin")).unwrap(),
            "tool-body"
        );
        assert!(prefix.join("sbin/mydaemon-alias").is_symlink());
        assert_eq!(
            fs::read_to_string(prefix.join("sbin/mydaemon-alias")).unwrap(),
            "daemon-body"
        );
        assert!(prefix.join("bin/cli-via-lib").is_symlink());
        assert_eq!(
            fs::read_to_string(prefix.join("bin/cli-via-lib")).unwrap(),
            "js-body"
        );
        assert!(prefix.join("share/docs/helper").is_symlink());
        assert_eq!(
            fs::read_to_string(prefix.join("share/docs/helper")).unwrap(),
            "daemon-body"
        );

        // Uninstall cleans up every symlink and private root
        cache.upsert_by_type(CachedApp {
            name: "mytool".to_string(),
            package_type: PackageType::Tool,
            local_version: "1.2.3".to_string(),
            remote_version: "1.2.3".to_string(),
            managed: true,
            installed_files: installed.installed_files,
            install_root: installed.install_root_rel,
            ..Default::default()
        });
        uninstall_tool_in_prefix("mytool", &prefix, &mut cache, &recipes_dir).unwrap();
        assert!(!prefix.join("sbin/mydaemon").exists());
        assert!(!prefix.join("sbin/mydaemon-alias").exists());
        assert!(!prefix.join("bin/cli-via-lib").exists());
        assert!(!prefix.join("share/docs/helper").exists());
        assert!(!prefix.join("pkg/mytool/1.2.3").exists());
    }

    #[test]
    fn test_pacman_style_etc_config_and_bash_completion_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        let recipes_dir = tmp.path().join("recipes");
        fs::create_dir_all(&prefix).unwrap();
        fs::create_dir_all(&recipes_dir).unwrap();

        let bottle = tmp.path().join("stage/fasttool/1.0");
        fs::create_dir_all(bottle.join("bin")).unwrap();
        fs::create_dir_all(bottle.join("etc/bash_completion.d")).unwrap();
        fs::create_dir_all(bottle.join("etc/fasttool")).unwrap();
        fs::write(bottle.join("bin/fasttool"), b"bin").unwrap();
        fs::write(bottle.join("etc/bash_completion.d/fasttool"), b"comp").unwrap();
        fs::write(bottle.join("etc/fasttool/default.conf"), b"a=1").unwrap();
        fs::write(bottle.join("etc/fasttool/user.conf"), b"b=1").unwrap();

        let rec = make_tool_recipe("fasttool", false, vec![]);
        let mut cache = UpdateCache::new(vec![]);
        let installed = install_extracted_bottle_to_prefix(
            &bottle, &rec, "1.0", ":any", true, &prefix, &cache,
        )
        .unwrap();

        // var/ was not created unnecessarily
        assert!(!prefix.join("var").exists());
        // bash_completion.d is tracked in installed_files (not config_files)
        assert!(installed
            .installed_files
            .contains(&"etc/bash_completion.d/fasttool".to_string()));
        assert!(!installed.config_files.contains_key("etc/bash_completion.d/fasttool"));
        assert!(installed.config_files.contains_key("etc/fasttool/default.conf"));
        assert!(installed.config_files.contains_key("etc/fasttool/user.conf"));

        // User modifies user.conf; default.conf remains untouched
        fs::write(prefix.join("etc/fasttool/user.conf"), b"b=custom").unwrap();

        cache.upsert_by_type(CachedApp {
            name: "fasttool".to_string(),
            package_type: PackageType::Tool,
            local_version: "1.0".to_string(),
            remote_version: "1.0".to_string(),
            managed: true,
            installed_files: installed.installed_files,
            install_root: installed.install_root_rel,
            config_files: installed.config_files,
            ..Default::default()
        });

        uninstall_tool_in_prefix("fasttool", &prefix, &mut cache, &recipes_dir).unwrap();

        // Completion and untouched default config are removed
        assert!(!prefix.join("bin/fasttool").exists());
        assert!(!prefix.join("etc/bash_completion.d/fasttool").exists());
        assert!(!prefix.join("etc/bash_completion.d").exists());
        assert!(!prefix.join("etc/fasttool/default.conf").exists());
        // Modified config is preserved
        assert_eq!(
            fs::read_to_string(prefix.join("etc/fasttool/user.conf")).unwrap(),
            "b=custom"
        );

        // If user also had not modified user.conf, etc/ itself would be pruned completely
        fs::remove_file(prefix.join("etc/fasttool/user.conf")).unwrap();
        prune_empty_parent_dirs(&prefix.join("etc/fasttool/user.conf"), &prefix);
        assert!(!prefix.join("etc").exists());
        assert!(prefix.join("bin").exists());
    }

    #[test]
    fn test_upgrade_prunes_stale_files_and_old_pkg_version() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        fs::create_dir_all(&prefix).unwrap();

        let rec = make_tool_recipe("upgrader", false, vec![]);
        let mut cache = UpdateCache::new(vec![]);

        // v1 has bin/upgrader, bin/deprecated-cmd, libexec/helper, etc/up.conf, etc/custom.conf
        let v1 = tmp.path().join("stage/upgrader/1.0");
        fs::create_dir_all(v1.join("bin")).unwrap();
        fs::create_dir_all(v1.join("libexec")).unwrap();
        fs::create_dir_all(v1.join("etc")).unwrap();
        fs::write(v1.join("bin/upgrader"), b"v1").unwrap();
        fs::write(v1.join("bin/deprecated-cmd"), b"old").unwrap();
        fs::write(v1.join("libexec/helper"), b"h1").unwrap();
        fs::write(v1.join("etc/up.conf"), b"default_v1").unwrap();
        fs::write(v1.join("etc/custom.conf"), b"cust_v1").unwrap();

        let r1 =
            install_extracted_bottle_to_prefix(&v1, &rec, "1.0", ":any", true, &prefix, &cache)
                .unwrap();
        cache.upsert_by_type(CachedApp {
            name: "upgrader".to_string(),
            package_type: PackageType::Tool,
            local_version: "1.0".to_string(),
            remote_version: "1.0".to_string(),
            managed: true,
            installed_files: r1.installed_files,
            install_root: r1.install_root_rel,
            config_files: r1.config_files,
            ..Default::default()
        });

        // User edits custom.conf, leaves up.conf untouched
        fs::write(prefix.join("etc/custom.conf"), b"user_edited").unwrap();

        // v2 drops bin/deprecated-cmd, bumps libexec/helper, updates etc/up.conf and etc/custom.conf
        let v2 = tmp.path().join("stage/upgrader/2.0");
        fs::create_dir_all(v2.join("bin")).unwrap();
        fs::create_dir_all(v2.join("libexec")).unwrap();
        fs::create_dir_all(v2.join("etc")).unwrap();
        fs::write(v2.join("bin/upgrader"), b"v2").unwrap();
        fs::write(v2.join("libexec/helper"), b"h2").unwrap();
        fs::write(v2.join("etc/up.conf"), b"default_v2").unwrap();
        fs::write(v2.join("etc/custom.conf"), b"cust_v2").unwrap();

        let prev = cache
            .find_by_type("upgrader", PackageType::Tool)
            .unwrap()
            .clone();
        let r2 =
            install_extracted_bottle_to_prefix(&v2, &rec, "2.0", ":any", true, &prefix, &cache)
                .unwrap();
        cleanup_superseded_tool_install(&prev, &r2, &prefix);

        // Old binary and old pkg/upgrader/1.0 dir are pruned
        assert!(!prefix.join("bin/deprecated-cmd").exists());
        assert!(!prefix.join("pkg/upgrader/1.0").exists());
        assert!(prefix.join("pkg/upgrader/2.0/libexec/helper").exists());
        assert_eq!(fs::read(prefix.join("bin/upgrader")).unwrap(), b"v2");
        // Untouched config updated to v2; user-edited config preserved!
        assert_eq!(
            fs::read_to_string(prefix.join("etc/up.conf")).unwrap(),
            "default_v2"
        );
        assert_eq!(
            fs::read_to_string(prefix.join("etc/custom.conf")).unwrap(),
            "user_edited"
        );
    }

    #[test]
    fn test_build_slash_padded_replacement_and_prefix_length_guard() {
        assert!(can_patch_binary_prefix(Path::new("/opt/rpm")));
        assert!(can_patch_binary_prefix(Path::new("/opt/homebrew")));
        assert!(!can_patch_binary_prefix(Path::new("/rpm"))); // only 1 slash -> would create //rpm
        assert!(!can_patch_binary_prefix(Path::new(
            "/Users/someone/local"
        ))); // longer than 13 bytes

        let patched_prefix = build_slash_padded_replacement(b"/opt/homebrew", "/opt/rpm").unwrap();
        assert_eq!(patched_prefix.len(), b"/opt/homebrew".len());
        assert_eq!(&patched_prefix, b"/opt//////rpm");

        let patched_cellar =
            build_slash_padded_replacement(b"/opt/homebrew/Cellar/openssl@4", "/opt/rpm/deps/openssl@4")
                .unwrap();
        assert_eq!(patched_cellar.len(), b"/opt/homebrew/Cellar/openssl@4".len());
        assert_eq!(&patched_cellar, b"/opt/rpm/deps////////openssl@4");

        // Same length returns unchanged without extra slashes
        assert_eq!(
            build_slash_padded_replacement(b"/opt/homebrew", "/opt/homebrew").unwrap(),
            b"/opt/homebrew"
        );
        // Longer target returns None
        assert!(
            build_slash_padded_replacement(b"/opt/homebrew", "/opt/very-long-prefix").is_none()
        );
    }

    #[test]
    fn test_real_macho_cstring_prefix_patching_codesign_and_execution() {
        let short_prefix = PathBuf::from(format!("/tmp/r{}", std::process::id() % 10000));
        assert!(
            can_patch_binary_prefix(&short_prefix),
            "test prefix {} must be <= 13 chars",
            short_prefix.display()
        );
        struct CleanupDir(PathBuf);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = CleanupDir(short_prefix.clone());
        let _ = fs::remove_dir_all(&short_prefix);

        let src_dir = short_prefix.join("src");
        let self_root = short_prefix.join("pkg/demo/1.0");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(self_root.join("share")).unwrap();
        fs::create_dir_all(short_prefix.join("etc/demo")).unwrap();
        fs::write(short_prefix.join("etc/demo/config.txt"), "patched-etc").unwrap();
        fs::write(self_root.join("share/data.txt"), "patched-cellar").unwrap();

        let c_file = src_dir.join("probe.c");
        let bin_file = src_dir.join("probe");
        let c_src = r#"
#include <stdio.h>
static const char *CONF_PATH = "/opt/homebrew/etc/demo/config.txt";
static const char *COLON_LIST = "/opt/homebrew/etc/xdg:/etc/xdg";
static const char *CELLAR_DATA = "/opt/homebrew/Cellar/demo/1.0/share/data.txt";
int main(void) {
    char buf1[64] = {0};
    char buf2[64] = {0};
    FILE *f1 = fopen(CONF_PATH, "r");
    if (f1) { fgets(buf1, sizeof(buf1), f1); fclose(f1); }
    FILE *f2 = fopen(CELLAR_DATA, "r");
    if (f2) { fgets(buf2, sizeof(buf2), f2); fclose(f2); }
    printf("%s|%s|%s\n", buf1, COLON_LIST, buf2);
    return 0;
}
"#;
        fs::write(&c_file, c_src).unwrap();
        let cc = Command::new("cc")
            .args([c_file.to_str().unwrap(), "-o", bin_file.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            cc.status.success(),
            "cc failed: {}",
            String::from_utf8_lossy(&cc.stderr)
        );

        let mut ctx =
            build_relocation_context(&short_prefix, "demo", "1.0", &self_root, &UpdateCache::new(vec![]));
        ctx.patch_binary_prefixes = true;

        let count = patch_macho_cstring_prefixes(&bin_file, &ctx).unwrap();
        assert!(count >= 3, "expected >= 3 cstring patches, got {}", count);

        // Verify codesign accepts the patched executable and reads the short-prefix files
        let run = Command::new(&bin_file).output().unwrap();
        assert!(
            run.status.success(),
            "patched Mach-O failed to execute (stderr: {})",
            String::from_utf8_lossy(&run.stderr)
        );
        let stdout = String::from_utf8_lossy(&run.stdout);
        assert!(stdout.starts_with("patched-etc|"), "stdout was: {}", stdout);
        assert!(stdout.contains(":/etc/xdg|"), "colon suffix lost: {}", stdout);
        assert!(stdout.ends_with("patched-cellar\n"), "stdout was: {}", stdout);

        // No literal /opt/homebrew should remain in __TEXT,__cstring
        let raw_patched = fs::read(&bin_file).unwrap();
        for (s, e) in find_macho_cstring_ranges(&raw_patched) {
            let sec = String::from_utf8_lossy(&raw_patched[s..e]);
            assert!(
                !sec.contains("/opt/homebrew"),
                "unpatched /opt/homebrew found in __cstring: {}",
                sec
            );
        }
    }

    #[test]
    fn test_post_install_steps_python315_paths_guards_globs_and_symbolic_chmod() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        let root_abs = prefix.join("pkg/python@3.15/3.15.3");
        let scripts_dir = root_abs.join("Frameworks/Python.framework/Versions/3.15/lib/python3.15/venv/scripts");
        let sub_dir = scripts_dir.join("common");
        fs::create_dir_all(&sub_dir).unwrap();

        let f1 = scripts_dir.join("activate");
        let f2 = sub_dir.join("Activate.ps1");
        fs::write(&f1, b"activate").unwrap();
        fs::write(&f2, b"ps1").unwrap();
        fs::set_permissions(&f1, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&f2, fs::Permissions::from_mode(0o444)).unwrap();

        let val = serde_json::json!({
            "name": "python@3.15",
            "full_name": "python@3.15",
            "versions": { "stable": "3.15.3", "bottle": true },
            "post_install_defined": true,
            "post_install_steps": [
                {
                    "paths": [
                        {
                            "base": "frameworks",
                            "path": "Python.framework/Versions/{{version.major_minor}}/lib/python{{version.major_minor}}/venv/scripts/**/*"
                        }
                    ],
                    "permissions": "u+w",
                    "non_recursive": true,
                    "guards": [{ "condition": "on", "value": "macos", "id": "1" }],
                    "type": "set_permissions"
                },
                {
                    "paths": [
                        {
                            "base": "lib",
                            "path": "python{{version.major_minor}}/venv/scripts/**/*"
                        }
                    ],
                    "permissions": "u+w",
                    "non_recursive": true,
                    "guards": [{ "condition": "on", "value": "linux", "id": "2" }],
                    "type": "set_permissions"
                }
            ]
        });

        let rec = parse_formula_json_value(&val).unwrap();
        let meta = rec.homebrew_formula.as_ref().unwrap();
        run_post_install_steps(meta, "python@3.15", &prefix, &root_abs).unwrap();

        assert_ne!(fs::metadata(&f1).unwrap().permissions().mode() & 0o200, 0);
        assert_ne!(fs::metadata(&f2).unwrap().permissions().mode() & 0o200, 0);
    }

    #[test]
    fn test_post_install_steps_node_copy_dir_remove_if_exists_and_brace_glob_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        let root_abs = prefix.join("pkg/node/25.0.0");
        let npm_libexec = root_abs.join("libexec/lib/node_modules/npm");
        fs::create_dir_all(npm_libexec.join("bin")).unwrap();
        fs::create_dir_all(npm_libexec.join("man/man1")).unwrap();
        fs::write(npm_libexec.join("bin/npm-cli.js"), b"npm-cli").unwrap();
        fs::write(npm_libexec.join("bin/npx-cli.js"), b"npx-cli").unwrap();
        fs::write(npm_libexec.join("man/man1/npm.1"), b"npm man").unwrap();
        fs::write(npm_libexec.join("man/man1/npx.1"), b"npx man").unwrap();
        fs::write(npm_libexec.join("man/man1/package-json.1"), b"pkg man").unwrap();
        fs::write(npm_libexec.join("man/man1/other.1"), b"other man").unwrap();

        // Pre-existing npm directory that should be removed by guarded remove step
        let stale_npm = prefix.join("lib/node_modules/npm");
        fs::create_dir_all(&stale_npm).unwrap();
        fs::write(stale_npm.join("stale.txt"), b"old").unwrap();

        let val = serde_json::json!({
            "name": "node",
            "full_name": "node",
            "versions": { "stable": "25.0.0", "bottle": true },
            "post_install_defined": true,
            "post_install_steps": [
                { "path": { "path": "{{HOMEBREW_PREFIX}}/lib/node_modules" }, "type": "mkdir_p" },
                { "path": { "path": "{{HOMEBREW_PREFIX}}/share/man/man1" }, "type": "mkdir_p" },
                {
                    "paths": [{ "path": "{{HOMEBREW_PREFIX}}/lib/node_modules/npm" }],
                    "recursive": true,
                    "guards": [{ "path": "{{HOMEBREW_PREFIX}}/lib/node_modules/npm", "condition": "if_exists", "id": "1" }],
                    "type": "remove"
                },
                {
                    "source": { "path": "{{libexec}}/lib/node_modules/npm" },
                    "target": { "path": "{{HOMEBREW_PREFIX}}/lib/node_modules" },
                    "recursive": true,
                    "type": "copy"
                },
                {
                    "source": { "path": "{{HOMEBREW_PREFIX}}/lib/node_modules/npm/bin/npm-cli.js" },
                    "target": { "path": "{{bin}}/npm" },
                    "force": true,
                    "type": "symlink"
                },
                {
                    "source": { "path": "{{HOMEBREW_PREFIX}}/lib/node_modules/npm/bin/npx-cli.js" },
                    "target": { "path": "{{bin}}/npx" },
                    "force": true,
                    "type": "symlink"
                },
                {
                    "source": { "path": "{{HOMEBREW_PREFIX}}/lib/node_modules/npm/man/man1/{npm,npx,package-}*" },
                    "target": { "path": "{{HOMEBREW_PREFIX}}/share/man/man1" },
                    "force": true,
                    "source_glob": true,
                    "type": "symlink"
                }
            ]
        });

        let rec = parse_formula_json_value(&val).unwrap();
        let meta = rec.homebrew_formula.as_ref().unwrap();
        let exposed = run_post_install_steps_tracking(meta, "node", &prefix, &root_abs).unwrap();

        assert!(!stale_npm.join("stale.txt").exists());
        assert_eq!(
            fs::read(prefix.join("lib/node_modules/npm/bin/npm-cli.js")).unwrap(),
            b"npm-cli"
        );
        assert!(prefix.join("bin/npm").is_symlink());
        assert!(prefix.join("bin/npx").is_symlink());
        assert!(prefix.join("share/man/man1/npm.1").is_symlink());
        assert!(prefix.join("share/man/man1/npx.1").is_symlink());
        assert!(prefix.join("share/man/man1/package-json.1").is_symlink());
        assert!(!prefix.join("share/man/man1/other.1").exists());
        assert!(exposed.contains(&"bin/npm".to_string()));
        assert!(exposed.contains(&"bin/npx".to_string()));
        assert!(exposed.contains(&"share/man/man1/npm.1".to_string()));
    }

    #[test]
    fn test_install_tool_rolls_back_on_post_install_step_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("prefix");
        let bottle_root = tmp.path().join("bottle/failtool/1.0.0");
        fs::create_dir_all(&prefix).unwrap();
        fs::create_dir_all(bottle_root.join("bin")).unwrap();
        fs::create_dir_all(bottle_root.join("libexec")).unwrap();
        fs::write(bottle_root.join("bin/failtool"), b"#!/bin/sh\necho hi\n").unwrap();
        fs::write(bottle_root.join("libexec/helper"), b"helper").unwrap();

        let val = serde_json::json!({
            "name": "failtool",
            "full_name": "failtool",
            "versions": { "stable": "1.0.0", "bottle": true },
            "post_install_defined": true,
            "post_install_steps": [
                { "path": { "path": "/tmp/evil_rollback_check" }, "type": "mkdir_p" }
            ]
        });

        let recipe = parse_formula_json_value(&val).unwrap();
        let cache = UpdateCache::new(vec![]);
        let res = install_extracted_bottle_to_prefix(
            &bottle_root,
            &recipe,
            "1.0.0",
            "/opt/homebrew/Cellar",
            true,
            &prefix,
            &cache,
        );

        assert!(res.is_err());
        assert!(!prefix.join("bin/failtool").exists());
        assert!(!prefix.join("pkg/failtool/1.0.0").exists());
        assert!(fs::symlink_metadata(prefix.join("opt/failtool")).is_err());
    }
}
