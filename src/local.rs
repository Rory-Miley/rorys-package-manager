use crate::recipe::{PackageType, Recipe, SourceConfig};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Reads the custom rpm version tag from extended attributes on the app bundle.
pub fn get_bundle_rpm_version(bundle_name: &str) -> Option<String> {
    let clean_bundle = if bundle_name.ends_with(".app") {
        bundle_name.to_string()
    } else {
        format!("{}.app", bundle_name)
    };
    let path = format!("/Applications/{}", clean_bundle);
    if !Path::new(&path).exists() {
        return None;
    }

    let output = Command::new("xattr")
        .args(["-p", "user.rpm.version", &path])
        .output()
        .ok()?;

    if output.status.success() {
        let text = String::from_utf8(output.stdout).ok()?;
        let trimmed = text.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    None
}

/// Stores the custom rpm version tag in extended attributes on the app bundle.
pub fn set_bundle_rpm_version(bundle_name: &str, version: &str) {
    let clean_bundle = if bundle_name.ends_with(".app") {
        bundle_name.to_string()
    } else {
        format!("{}.app", bundle_name)
    };
    let path = format!("/Applications/{}", clean_bundle);
    if Path::new(&path).exists() {
        let _ = Command::new("xattr")
            .args(["-w", "user.rpm.version", version, &path])
            .output();
    }
}

/// Checks if an app exists in /Applications and extracts its version string.
pub fn get_local_version(bundle_name: &str) -> Option<String> {
    get_bundle_local_version(bundle_name, false)
}

/// Checks the local version of an app bundle, taking into account whether it is a snapshot.
pub fn get_bundle_local_version(bundle_name: &str, is_snapshot: bool) -> Option<String> {
    let clean_bundle = if bundle_name.ends_with(".app") {
        bundle_name.to_string()
    } else {
        format!("{}.app", bundle_name)
    };

    let plist_path = format!("/Applications/{}/Contents/Info.plist", clean_bundle);
    if !Path::new(&plist_path).exists() {
        return None;
    }

    // 1. Check for xattr user.rpm.version (if rpm stamped the full package version)
    if !is_snapshot {
        if let Some(xattr_ver) = get_bundle_rpm_version(&clean_bundle) {
            return Some(xattr_ver);
        }
    }

    // 2. For Chromium snapshot builds, CFBundleShortVersionString is a static milestone placeholder
    // (e.g. "157.0.8079.0") shared across thousands of commits. The real sequential revision
    // is stored in SCMRevision (e.g. "...@{#1707229}").
    if is_snapshot {
        if let Some(scm) = read_plist_key(&plist_path, "SCMRevision") {
            if let Some(start) = scm.find("@{#") {
                let rest = &scm[start + 3..];
                if let Some(end) = rest.find('}') {
                    let rev = &rest[..end];
                    if !rev.is_empty() && rev.chars().all(|c| c.is_ascii_digit()) {
                        return Some(rev.to_string());
                    }
                }
            }
        }
    }

    // Try CFBundleShortVersionString
    if let Some(v) = read_plist_key(&plist_path, "CFBundleShortVersionString") {
        if !v.is_empty() {
            return Some(v);
        }
    }

    // Fallback to CFBundleVersion
    read_plist_key(&plist_path, "CFBundleVersion")
}

/// Helper extracting local version based on recipe configuration (app bundles or CLI tools).
pub fn get_recipe_local_version(recipe: &Recipe) -> Option<String> {
    if recipe.is_tool() {
        let cache = crate::cache::load_cache_or_empty().ok()?;
        let entry = cache.find_by_type(&recipe.name, PackageType::Tool)?;
        if !entry.managed || entry.local_version.is_empty() || entry.local_version.eq_ignore_ascii_case("not installed") {
            return None;
        }
        let prefix = crate::paths::tool_prefix_abs();
        let root_exists = entry
            .install_root
            .as_ref()
            .map(|r| prefix.join(r).exists())
            .unwrap_or(false);
        let files_exist = entry
            .installed_files
            .iter()
            .any(|f| std::fs::symlink_metadata(prefix.join(f)).is_ok());
        if root_exists || files_exist {
            return Some(entry.local_version.clone());
        }
        return None;
    }

    let clean_bundle = if recipe.bundle_name.ends_with(".app") {
        recipe.bundle_name.clone()
    } else {
        format!("{}.app", recipe.bundle_name)
    };

    let app_path = PathBuf::from(format!("/Applications/{}", clean_bundle));
    if !app_path.exists() {
        return None;
    }

    let is_snapshot = matches!(recipe.source, SourceConfig::ChromiumSnapshot { .. });
    if is_snapshot {
        return get_bundle_local_version(&recipe.bundle_name, true);
    }

    // 1. Check bundle extended attribute
    if let Some(xattr_ver) = get_bundle_rpm_version(&clean_bundle) {
        return Some(xattr_ver);
    }

    let base_plist_ver = get_bundle_local_version(&recipe.bundle_name, false);

    // 2. Check if cache has a full package version matching the bundle's base plist version
    if let Ok(cache) = crate::cache::load_cache_or_empty() {
        if let Some(cached) = cache.find(&recipe.name) {
            if cached.managed {
                if let Some(ref base) = base_plist_ver {
                    if (cached.remote_version.starts_with(base) && cached.remote_version.contains(['-', '_']))
                        || (cached.local_version.starts_with(base) && cached.local_version.contains(['-', '_']))
                    {
                        let full = if cached.local_version.contains(['-', '_']) {
                            cached.local_version.clone()
                        } else {
                            cached.remote_version.clone()
                        };
                        set_bundle_rpm_version(&clean_bundle, &full);
                        return Some(full);
                    }
                }
            }
        }
    }

    base_plist_ver
}

fn read_plist_key(plist_path: &str, key: &str) -> Option<String> {
    let output = Command::new("defaults")
        .args(["read", plist_path, key])
        .output()
        .ok()?;

    if output.status.success() {
        let text = String::from_utf8(output.stdout).ok()?;
        let trimmed = text.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    None
}

/// Checks whether an app is currently running using macOS `pgrep`.
pub fn is_app_running(bundle_name: &str) -> bool {
    let proc_name = bundle_name.strip_suffix(".app").unwrap_or(bundle_name);
    let output = Command::new("pgrep")
        .args(["-ix", proc_name])
        .output();

    match output {
        Ok(o) => o.status.success(),
        Err(_) => false,
    }
}

/// Attempts to gracefully request an application to quit via AppleScript.
pub fn request_quit(bundle_name: &str) -> Result<(), String> {
    let app_name = bundle_name.strip_suffix(".app").unwrap_or(bundle_name);
    let script = format!("tell application \"{}\" to quit", app_name);
    let output = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .map_err(|e| format!("Failed to execute osascript: {}", e))?;

    if output.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&output.stderr);
        Err(format!("Could not quit {}: {}", app_name, err.trim()))
    }
}

struct TreeWriteGuard {
    restores: Vec<(PathBuf, u32)>,
}

impl TreeWriteGuard {
    fn grant_recursive(root: &Path) -> Self {
        let mut restores = Vec::new();
        Self::walk(root, &mut restores);
        Self { restores }
    }

    fn walk(path: &Path, restores: &mut Vec<(PathBuf, u32)>) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        let orig_mode = meta.permissions().mode();
        if orig_mode & 0o200 == 0 {
            let mut perms = meta.permissions();
            perms.set_mode(orig_mode | 0o200);
            if fs::set_permissions(path, perms).is_ok() {
                restores.push((path.to_path_buf(), orig_mode));
            }
        }
        if meta.is_dir() {
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    Self::walk(&entry.path(), restores);
                }
            }
        }
    }
}

impl Drop for TreeWriteGuard {
    fn drop(&mut self) {
        // Restore children before parents
        for (path, orig_mode) in self.restores.iter().rev() {
            if let Ok(meta) = fs::symlink_metadata(path) {
                let mut perms = meta.permissions();
                perms.set_mode(*orig_mode);
                let _ = fs::set_permissions(path, perms);
            }
        }
    }
}

/// Removes the Apple Gatekeeper quarantine flag from an app bundle or tool path.
/// Temporarily grants owner write permission to read-only files (e.g. `0o444`/`0o555` in bottles)
/// if `xattr -drs` initially encounters `Permission denied`, restoring modes afterwards.
pub fn remove_quarantine(bundle_path: &Path) -> Result<(), String> {
    if !bundle_path.exists() {
        return Err(format!(
            "Cannot remove quarantine: {} does not exist.",
            bundle_path.display()
        ));
    }

    let path_str = bundle_path.to_str().unwrap_or_default();
    let out = Command::new("xattr")
        .args(["-drs", "com.apple.quarantine", path_str])
        .output()
        .map_err(|e| format!("Failed to execute xattr command: {}", e))?;

    if out.status.success() {
        return Ok(());
    }

    // Retry with temporary owner write bits on read-only entries inside the tree
    let _guard = TreeWriteGuard::grant_recursive(bundle_path);
    let retry = Command::new("xattr")
        .args(["-drs", "com.apple.quarantine", path_str])
        .output()
        .map_err(|e| format!("Failed to execute xattr command: {}", e))?;

    if retry.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&retry.stderr);
        Err(format!(
            "xattr command failed to strip quarantine from {}: {}",
            bundle_path.display(),
            stderr.trim()
        ))
    }
}

/// Backward compatibility helper taking an app name string.
#[allow(dead_code)]
pub fn remove_quarantine_by_name(app_name: &str) -> Result<(), String> {
    let clean_bundle = if app_name.ends_with(".app") {
        app_name.to_string()
    } else {
        format!("{}.app", app_name)
    };
    let path = Path::new("/Applications").join(clean_bundle);
    remove_quarantine(&path)
}

/// Validates that an extracted directory is a structurally valid macOS .app bundle.
pub fn validate_app_bundle(bundle_path: &Path) -> Result<(), String> {
    if !bundle_path.is_dir() {
        return Err(format!("{} is not a directory", bundle_path.display()));
    }

    let plist = bundle_path.join("Contents/Info.plist");
    if !plist.exists() {
        return Err(format!("Missing Contents/Info.plist in {}", bundle_path.display()));
    }

    let macos_dir = bundle_path.join("Contents/MacOS");
    if !macos_dir.exists() {
        return Err(format!("Missing Contents/MacOS in {}", bundle_path.display()));
    }

    Ok(())
}

/// Registers an installed .app bundle with macOS system services (Launch Services & Spotlight).
/// 1. Updates modification time via `touch` to refresh FSEvents.
/// 2. Registers with Launch Services via `lsregister -f` so it immediately appears in Launchpad and "Open With".
/// 3. Re-indexes metadata with `mdimport` so it immediately appears in Spotlight search.
pub fn register_app_with_system(bundle_path: &Path) -> Result<(), String> {
    if !bundle_path.exists() {
        return Err(format!(
            "Cannot register non-existent path: {}",
            bundle_path.display()
        ));
    }

    let path_str = bundle_path.to_str().unwrap_or_default();

    // 1. Touch the bundle to refresh modification time for FSEvents
    let _ = Command::new("touch").arg(path_str).status();

    // 2. Register with Launch Services (lsregister)
    let lsregister_paths = [
        "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
        "/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/lsregister",
    ];

    for lsr in &lsregister_paths {
        if Path::new(lsr).exists() {
            let _ = Command::new(lsr).args(["-f", path_str]).status();
            break;
        }
    }

    // 3. Force Spotlight indexing (mdimport)
    let _ = Command::new("mdimport").arg(path_str).status();

    Ok(())
}

/// Unregisters a removed .app bundle from Launch Services.
pub fn unregister_app_from_system(bundle_path: &Path) {
    let path_str = bundle_path.to_str().unwrap_or_default();
    let lsregister_paths = [
        "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
        "/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/lsregister",
    ];

    for lsr in &lsregister_paths {
        if Path::new(lsr).exists() {
            let _ = Command::new(lsr).args(["-u", path_str]).status();
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_validate_app_bundle_structure() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("Sample.app");
        assert!(validate_app_bundle(&app).is_err());

        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        assert!(validate_app_bundle(&app).is_err());

        fs::write(app.join("Contents/Info.plist"), "fake plist").unwrap();
        assert!(validate_app_bundle(&app).is_ok());
    }

    #[test]
    fn test_register_app_with_system_dummy() {
        let tmp = tempfile::tempdir().unwrap();
        let dummy = tmp.path().join("TestApp.app");
        fs::create_dir_all(&dummy).unwrap();

        // Calling register on a real directory should succeed without errors
        let res = register_app_with_system(&dummy);
        assert!(res.is_ok());

        // Calling register on a non-existent directory should return an error
        let missing = tmp.path().join("Missing.app");
        assert!(register_app_with_system(&missing).is_err());
    }

    #[test]
    fn test_remove_quarantine_readonly_files_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        let lib_dir = tmp.path().join("lib");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&lib_dir).unwrap();

        let exe_path = bin_dir.join("tool");
        let dylib_path = lib_dir.join("libfoo.1.dylib");
        let link_path = lib_dir.join("libfoo.dylib");

        fs::write(&exe_path, b"binary").unwrap();
        fs::write(&dylib_path, b"dylib").unwrap();
        std::os::unix::fs::symlink("libfoo.1.dylib", &link_path).unwrap();

        // Stamp quarantine before locking permissions
        for p in [&exe_path, &dylib_path] {
            let status = Command::new("xattr")
                .args([
                    "-w",
                    "com.apple.quarantine",
                    "0081;00000000;Safari;",
                    p.to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(status.success());
        }

        // Set read-only modes matching Homebrew bottles (0o555 and 0o444)
        fs::set_permissions(&exe_path, PermissionsExt::from_mode(0o555)).unwrap();
        fs::set_permissions(&dylib_path, PermissionsExt::from_mode(0o444)).unwrap();

        remove_quarantine(tmp.path()).expect("remove_quarantine should handle read-only files");

        // Quarantine attribute should be removed on both read-only files
        for p in [&exe_path, &dylib_path] {
            let check = Command::new("xattr")
                .args(["-p", "com.apple.quarantine", p.to_str().unwrap()])
                .output()
                .unwrap();
            assert!(!check.status.success(), "quarantine should be stripped");
        }

        // Original read-only permissions must be restored
        assert_eq!(
            fs::metadata(&exe_path).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert_eq!(
            fs::metadata(&dylib_path).unwrap().permissions().mode() & 0o777,
            0o444
        );
    }
}
