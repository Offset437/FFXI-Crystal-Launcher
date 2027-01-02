//! `XIris` archive staging, Linux/Proton D3D12 shim sync, Windower/Ashita addon sync, and removal.

use super::managed::Action;
use super::xiris::{
    collect_xiris_candidate_files, fetch_latest_xiris_release, find_xiris_helper,
    find_xiris_unpacked_root, is_allowed_xiris_staged_file, is_safe_relative_path,
    is_xiris_template, known_xiris_template, normalize_manifest_rel, paths_refer_to_same_dir,
    resolve_manual_xiris_root, template_matches,
    resolve_real_subdir_ci, validate_xiris_release, xiris_dir, xiris_fallback_release,
    xiris_installed, xiris_installed_version, XIrisAddonStatus, XIrisInstallOutcome,
    XIrisManifest, XIrisReleaseInfo, MAX_XIRIS_ARCHIVE_BYTES,
};
use super::{
    make_stage_dir, publish_graphics_file, remove_file_or_rename_aside_if_locked,
    replace_graphics_file, set_host_exec_permissions, sweep_stale_old_host_binaries,
    write_host_exe_resilient,
};
use crate::installer::{download_file_resumable, extract_zip_archive};
use crate::util::{
    check_zip_archive_safe, is_real_file, is_valid_pe, join_case_insensitive,
    reject_symlink_ancestors_in_root, sha256_file_hex, sha256_hex, verify_file_sha256_hex, write_private_atomic,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

#[cfg(not(target_os = "windows"))]
use super::xiris::XIRIS_LINUX_D3D12_SHIM64;
#[cfg(not(target_os = "windows"))]
pub(super) const XIRIS_LINUX_D3D12_SHIM32: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/xiris_d3d12_shim32.dll"));

fn is_shader_cache(lower: &str) -> bool {
    matches!(lower, "shader-cache.bin" | "xiris/cache/shader-cache.bin")
}

/// Reuse the spelling of manual installations on case-sensitive Wine filesystems.
fn wrapper_path(dir: &Path, relative: &str) -> io::Result<PathBuf> {
    let mut path = dir.to_owned();
    for segment in relative.split('/') {
        path = join_case_insensitive(&path, segment.as_ref());
        crate::util::reject_if_symlink(&path)?;
    }
    Ok(path)
}

fn is_release_binary(lower: &str) -> bool {
    lower != "pol.exe" && (lower.ends_with(".dll") || lower.ends_with(".exe"))
}

// An explicit XIris install can update writable vendor files. A read-only
// companion may still share its inode with an older Linux helper copy.
fn release_binary(path: &Path, bytes: &[u8]) -> io::Result<Action> {
    super::managed::plan_if(path, &sha256_hex(bytes), |_| true).ok_or_else(|| {
        io::Error::other("Kept an unreadable, read-only or ambiguous XIris binary. Check the graphics folder.")
    })
}

fn install_release_binary(dst: &Path, bytes: &[u8], action: Action) -> io::Result<()> {
    match action {
        Action::Current => return verify_file_sha256_hex(dst, &sha256_hex(bytes)),
        Action::Create => publish_graphics_file(dst, bytes)?,
        Action::Update(old) => {
            let unchanged = || Ok(sha256_file_hex(dst)? == old);
            if let Err(err) = replace_graphics_file(dst, bytes, unchanged) {
                // A loaded Windows DLL can allow a rename but block replacement.
                // Recheck before moving it aside. Never clear its read-only attribute.
                if !cfg!(windows) || !super::is_locked_file_error(&err)
                    || !matches!(release_binary(dst, bytes)?, Action::Update(hash) if hash == old)
                {
                    return Err(err);
                }
                let name = dst.file_name().expect("XIris binary").to_string_lossy();
                let aside = dst.with_file_name(format!("{name}.old-{:016x}", rand::random::<u64>()));
                crate::util::move_new_file(dst, &aside)?;
                if let Err(err) = publish_graphics_file(dst, bytes) {
                    let _ = crate::util::move_new_file(&aside, dst);
                    return Err(err);
                }
                let _ = fs::remove_file(aside);
            }
        }
    }
    if dst.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) {
        set_host_exec_permissions(dst);
    }
    Ok(())
}

// Old manifests list only names. They cannot claim arbitrary files in the wrapper
// folder, in particular a separately installed ReShade proxy or a player's presets.
fn removable_manifest_file(dir: &Path, manifest: &XIrisManifest, rel: &str) -> Option<PathBuf> {
    let lower = rel.to_ascii_lowercase();
    if !is_safe_relative_path(Path::new(rel))
        || !is_allowed_xiris_staged_file(&lower)
        || is_shader_cache(&lower)
    {
        return None;
    }
    let path = dir.join(rel);
    reject_symlink_ancestors_in_root(dir, &path).ok()?;
    if is_xiris_template(&lower) {
        let installed = manifest.addon_sha256.get(&lower)?;
        if fs::symlink_metadata(&path).ok()?.permissions().readonly()
            || !template_matches(Some(manifest), &lower, installed)
        {
            return None;
        }
        verify_file_sha256_hex(&path, installed).ok()?;
    }
    let meta = fs::symlink_metadata(&path).ok()?;
    (meta.is_file() && !(is_release_binary(&lower) && meta.permissions().readonly())).then_some(path)
}

pub(super) fn stage_xiris_files(
    dir: &Path,
    host_exe: &Path,
    unpacked: &Path,
    release: &XIrisReleaseInfo,
) -> io::Result<()> {
    let src_root = find_xiris_unpacked_root(unpacked).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Extracted XIris archive is missing d3d8.dll or xiris-helper.exe.",
        )
    })?;
    let helper_src = find_xiris_helper(&src_root).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Extracted XIris archive is missing d3d8.dll or xiris-helper.exe.",
        )
    })?;
    let d3d8_src = join_case_insensitive(&src_root, OsStr::new("d3d8.dll"));
    let d3d8_bytes = fs::read(&d3d8_src)?;
    let helper_bytes = fs::read(&helper_src)?;
    if !is_valid_pe(&d3d8_bytes) || !is_valid_pe(&helper_bytes) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Extracted XIris binaries failed PE header validation.",
        ));
    }

    if let Some(parent) = dir.parent() {
        crate::util::reject_if_symlink(parent)?;
    }
    reject_symlink_ancestors_in_root(dir, &dir.join("xiris-manifest.json"))?;
    let old_manifest: Option<XIrisManifest> = fs::read_to_string(dir.join("xiris-manifest.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    let mut rel_files = Vec::new();
    collect_xiris_candidate_files(&src_root, &mut rel_files)?;

    // Pass 1: Read and PE-validate ALL allowlisted archive payloads BEFORE touching any live file
    // so a corrupt/tampered binary never leaves a mixed-version install on disk.
    let mut validated_files = Vec::new();
    let mut addon_sha256 = BTreeMap::new();
    let manual = release.sha256.is_none();
    let mut saw_d3d8 = false;
    let mut saw_helper = false;
    for rel in &rel_files {
        if !is_safe_relative_path(rel) {
            continue;
        }
        let norm = normalize_manifest_rel(rel);
        if !is_allowed_xiris_staged_file(&norm) {
            continue;
        }
        let bytes = fs::read(src_root.join(rel))?;
        let lower = norm.to_ascii_lowercase();
        let binary = is_release_binary(&lower);
        if binary && !is_valid_pe(&bytes) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Extracted XIris binary '{norm}' failed PE header validation."),
            ));
        }
        if lower == "d3d8.dll" {
            saw_d3d8 = true;
        } else if lower == "xiris-helper.exe" || lower == "xiris/xiris-helper.exe" {
            saw_helper = true;
        }
        let staged_norm = match norm.rsplit_once('/') {
            Some((dir_part, file_part)) => {
                let fname = if file_part.eq_ignore_ascii_case("xiris-helper.exe") {
                    "xiris-helper.exe"
                } else {
                    file_part
                };
                format!("{}/{fname}", dir_part.to_ascii_lowercase())
            }
            None if lower == "d3d8.dll" || lower == "xiris-helper.exe" => lower.clone(),
            None => norm,
        };
        let dst = wrapper_path(dir, &staged_norm)?;
        let actual = dst.strip_prefix(dir).map_err(io::Error::other)?;
        let action = binary.then(|| release_binary(&dst, &bytes)).transpose()?;
        validated_files.push((normalize_manifest_rel(actual), bytes, action));
    }
    if !saw_d3d8 || !saw_helper {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "XIris source is missing a non-symlink d3d8.dll or xiris-helper.exe.",
        ));
    }

    // Pass 2: Stage validated files atomically (renaming locked Windows DLLs/EXEs aside).
    fs::create_dir_all(dir)?;
    sweep_stale_old_host_binaries(dir);
    sweep_stale_old_host_binaries(&dir.join("xiris"));
    let mut staged_rel_set = BTreeSet::new();
    let mut staged_rel_lower_set = BTreeSet::new();
    for (staged_norm, bytes, action) in validated_files {
        let lower = staged_norm.to_ascii_lowercase();
        let dst = dir.join(Path::new(&staged_norm));
        if let Some(parent) = dst.parent() {
            crate::util::create_dirs_confined(dir, parent)?;
        }
        if is_shader_cache(&lower) {
            if dst.try_exists()? {
                continue;
            }
            publish_graphics_file(&dst, &bytes)?;
        } else if is_xiris_template(&lower) {
            // Check the live file immediately before publication. A player may have
            // edited it while the rest of the archive was being validated.
            let installed = sha256_hex(&bytes);
            if manual && !known_xiris_template(&lower, &installed) {
                // Keep a player's own template on a fresh import. Never adopt it as
                // stock, replace a destination with it, or sync it into a launch tool.
                if !dst.try_exists()? {
                    publish_graphics_file(&dst, &bytes)?;
                }
                continue;
            }
            if dst.try_exists()? {
                let current = crate::util::sha256_file_hex(&dst)?;
                if current != installed {
                    if !template_matches(old_manifest.as_ref(), &lower, &current) {
                        continue;
                    }
                    if fs::symlink_metadata(&dst)?.permissions().readonly() {
                        // Retain the baseline for a later retry, but omit the stale file
                        // from the active list so it cannot downgrade a tool's addon.
                        addon_sha256.insert(lower, current);
                        continue;
                    }
                    replace_graphics_file(&dst, &bytes, || {
                        Ok(crate::util::sha256_file_hex(&dst)? == current)
                    })?;
                }
            } else {
                publish_graphics_file(&dst, &bytes)?;
            }
            addon_sha256.insert(lower.clone(), installed);
        } else if let Some(action) = action {
            install_release_binary(&dst, &bytes, action)?;
        } else {
            write_private_atomic(&dst, &bytes)?;
        }
        staged_rel_lower_set.insert(lower);
        staged_rel_set.insert(staged_norm);
    }

    // Prune files that belonged to an older XIris release and were dropped/renamed in the new
    // release, without touching user logs (`xiris*.log`), `shader-cache.bin`, or settings.
    // Match case-insensitively on Windows NTFS so filename-casing changes never delete new files.
    if let Some(prev) = &old_manifest {
        for old_rel in &prev.files {
            let lower = old_rel.to_ascii_lowercase();
            if is_xiris_template(&lower) && (manual || addon_sha256.contains_key(&lower)) {
                continue;
            }
            let still_present = if cfg!(windows) {
                staged_rel_lower_set.contains(&lower)
            } else {
                staged_rel_set.contains(old_rel)
            };
            if !still_present && let Some(target) = removable_manifest_file(dir, prev, old_rel) {
                let _ = remove_file_or_rename_aside_if_locked(&target);
            }
        }
    }

    let host_bytes = fs::read(host_exe)?;
    let dst_host = dir.join("pol.exe");
    write_host_exe_resilient(&dst_host, &host_bytes)?;
    let linux_sha256 = old_manifest.map(|m| m.linux_sha256).unwrap_or_default();
    #[cfg(not(windows))]
    let linux_sha256 = linux::sync(dir, Some(linux_sha256))?;

    let manifest = XIrisManifest {
        version: release.tag.clone(),
        asset_name: release.asset_name.clone(),
        sha256: release.sha256.clone(),
        files: staged_rel_set.into_iter().collect(),
        addon_sha256,
        linux_sha256,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
    write_private_atomic(&dir.join("xiris-manifest.json"), &manifest_bytes)?;
    Ok(())
}

fn rescue_subdir_logs(dir: &Path, subdir: &str) {
    let helper_dir = dir.join(subdir);
    if !crate::util::is_real_dir(&helper_dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(&helper_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let src = entry.path();
        if !is_real_file(&src) {
            continue;
        }
        let Some(name) = src.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.to_ascii_lowercase().ends_with(".log") {
            continue;
        }
        let dst = dir.join(name);
        // If the same log exists at the root, preserve both originals.
        let _ = crate::util::move_new_file(&src, &dst);
    }
}

#[cfg(not(windows))]
#[path = "xiris_linux.rs"]
mod linux;

/// Synchronize `pol.exe` inside the isolated `XIris` folder without touching any XIris binaries,
/// logs, or shader cache.
pub fn sync_xiris_host(dir: &Path, source_host: &Path) -> io::Result<PathBuf> {
    if !xiris_installed(dir) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            super::WrapperHostIssue::MissingRenderer("XIris"),
        ));
    }
    sweep_stale_old_host_binaries(dir);
    #[cfg(not(windows))]
    linux::sync(dir, None)?;
    super::sync_host_copy(dir, source_host)
}

fn has_xiris_addon(tool_dir: &Path) -> bool {
    resolve_real_subdir_ci(tool_dir, &["addons", "xiris"])
        .is_some_and(|(dir, _)| is_real_file(&join_case_insensitive(&dir, "xiris.lua".as_ref())))
}

fn copy_xiris_addon(dir: &Path, source: &str, tool_dir: &Path) -> io::Result<usize> {
    let (src, prefix) = resolve_real_subdir_ci(dir, &[source, "xiris"])
        .filter(|(path, _)| is_real_file(&join_case_insensitive(path, "xiris.lua".as_ref())))
        .ok_or_else(|| io::Error::new(
            io::ErrorKind::NotFound,
            format!("XIris addon missing at '{}/{source}/xiris'", dir.display()),
        ))?;
    let is_lua = |rel: &Path| {
        rel.components().count() == 1 && rel.extension().is_some_and(|e| e.eq_ignore_ascii_case("lua"))
    };
    for entry in fs::read_dir(&src)? {
        let name = entry?.file_name();
        let rel = normalize_manifest_rel(&prefix.join(&name));
        if is_lua(Path::new(&name)) && !super::xiris::xiris_addon_template_valid(dir, &rel) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Kept local XIris addon. Could not verify '{rel}' as an unmodified release file."),
            ));
        }
    }
    if !crate::util::is_real_dir(tool_dir) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Expected a real launch tool directory at '{}'", tool_dir.display()),
        ));
    }
    let addons = join_case_insensitive(tool_dir, "addons".as_ref());
    let dst = join_case_insensitive(&addons, "xiris".as_ref());
    let scope = if source == "windower" { "xiris:windower" } else { "xiris:ashita" };
    let previous = super::xiris::xiris_legacy_template_hash(&format!("{source}/xiris/xiris.lua"))
        .map(|digest| {
            crate::util::addons::Previous::Verified(BTreeMap::from([
                ("xiris.lua".to_string(), digest.to_owned()),
            ]))
        });
    let report = crate::util::addons::protected_merge(&src, &dst, scope, previous, is_lua)?;
    if let Some(path) = report.preserved {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("Kept local XIris addon. Review '{}' before updating.", path.display()),
        ));
    }
    Ok(report.copied)
}

/// Probe whether the XIris settings addon (`addons/xiris/xiris.lua`) is already present in the
/// configured Windower 4 and/or Ashita v4 directories.
pub fn xiris_addon_status(
    windower_dir: Option<&Path>,
    ashita_dir: Option<&Path>,
) -> XIrisAddonStatus {
    XIrisAddonStatus {
        windower_installed: windower_dir.is_some_and(has_xiris_addon),
        ashita_installed: ashita_dir.is_some_and(has_xiris_addon),
    }
}

/// Install or refresh the official XIris Lua settings addon (`//xiris` in Windower 4 and/or
/// `/xiris` in Ashita v4) from the staged XIris folder without overwriting user settings.
pub fn install_xiris_addons(
    data_dir: &Path,
    windower_dir: Option<&Path>,
    ashita_dir: Option<&Path>,
) -> io::Result<Vec<String>> {
    let dir = xiris_dir(data_dir);
    if !xiris_installed(&dir) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Install XIris first before installing its in-game settings addon.",
        ));
    }
    let mut installed = Vec::new();
    if let Some(wdir) = windower_dir {
        copy_xiris_addon(&dir, "windower", wdir)?;
        installed.push("Windower 4 (//xiris)".to_string());
    }
    if let Some(adir) = ashita_dir {
        copy_xiris_addon(&dir, "addons", adir)?;
        installed.push("Ashita v4 (/xiris)".to_string());
    }
    if installed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Configure Windower 4 or Ashita v4 first to install the XIris settings addon.",
        ));
    }
    Ok(installed)
}

pub(super) fn refresh_existing_xiris_addons(
    dir: &Path,
    windower_dir: Option<&Path>,
    ashita_dir: Option<&Path>,
) -> (Vec<&'static str>, Vec<String>) {
    let mut refreshed = Vec::new();
    let mut warnings = Vec::new();
    for (tool, source, target) in [
        ("Windower 4", "windower", windower_dir),
        ("Ashita v4", "addons", ashita_dir),
    ] {
        let Some(target) = target.filter(|d| has_xiris_addon(d)) else { continue };
        match copy_xiris_addon(dir, source, target) {
            Ok(0) => {}
            Ok(_) => refreshed.push(tool),
            Err(err) => warnings.push(format!("{tool} · {err}")),
        }
    }
    (refreshed, warnings)
}

/// Download, SHA-256 verify, and stage the latest official `XIris` release from
/// `github.com/KraturLabs/XIris` beside a synchronized `pol.exe`, automatically refreshing any
/// already-installed Windower 4 / Ashita v4 `/xiris` addons while preserving user settings.
pub fn install_xiris_with_progress(
    data_dir: &Path,
    host_exe: &Path,
    target_release: Option<&XIrisReleaseInfo>,
    windower_dir: Option<&Path>,
    ashita_dir: Option<&Path>,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(&str, u8),
) -> io::Result<XIrisInstallOutcome> {
    let dir = xiris_dir(data_dir);
    let already_installed = xiris_installed(&dir);
    let installed_ver = xiris_installed_version(data_dir);

    let release = match target_release {
        Some(rel) => {
            validate_xiris_release(rel)?;
            rel.clone()
        }
        None => {
            on_progress("Checking latest XIris release on GitHub…", 3);
            match fetch_latest_xiris_release() {
                Ok(rel) => rel,
                Err(_) if !already_installed => xiris_fallback_release(),
                Err(err) => return Err(err),
            }
        }
    };

    // Beta 6 skipped nested data files. A manual copy can also be missing templates.
    let needs_data = release.tag.eq_ignore_ascii_case("v1.0.21")
        && [
            "xiris/material-labels.bin",
            "xiris/material-labels-NextHD.bin",
            "addons/xiris/xiris.lua",
            "windower/xiris/xiris.lua",
        ]
        .iter()
        .any(|rel| !wrapper_path(&dir, rel).is_ok_and(|path| is_real_file(&path)));
    if already_installed
        && !needs_data
        && installed_ver
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case(&release.tag))
    {
        on_progress("Syncing host binary…", 85);
        let _ = sync_xiris_host(&dir, host_exe)?;
        let (refreshed_addons, addon_warnings) = refresh_existing_xiris_addons(&dir, windower_dir, ashita_dir);
        on_progress(&format!("XIris {} ready", release.tag), 100);
        return Ok(XIrisInstallOutcome {
            dir,
            version: release.tag,
            refreshed_addons,
            addon_warnings,
        });
    }

    let stage = make_stage_dir(&dir)?;
    let tmp = stage.path();
    let zip = tmp.join(&release.asset_name);
    let mib = (release.size as f64) / (1024.0 * 1024.0);
    let dl_label = format!("Downloading XIris {} ({mib:.1} MiB)…", release.tag);
    on_progress(&dl_label, 5);
    let mut last_pct = 5u8;
    let expected = (release.size > 0).then_some(release.size);
    download_file_resumable(
        &release.download_url,
        &zip,
        expected,
        cancel,
        |done, _bps| {
            let denom = if release.size > 0 {
                release.size
            } else {
                done.saturating_mul(2).max(1)
            };
            let pct = 5 + ((done.saturating_mul(75) / denom).min(75) as u8);
            if pct > last_pct {
                last_pct = pct;
                on_progress(&dl_label, pct);
            }
        },
    )
    .map_err(io::Error::other)?;

    let expected_sha = release.sha256.as_deref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "XIris release metadata is missing a required SHA-256 digest.",
        )
    })?;
    on_progress("Verifying SHA-256…", 84);
    verify_file_sha256_hex(&zip, expected_sha)?;
    check_zip_archive_safe(&zip, MAX_XIRIS_ARCHIVE_BYTES)?;
    on_progress("Extracting XIris files…", 90);
    let unpacked = tmp.join("unpacked");
    fs::create_dir(&unpacked)?;
    extract_zip_archive(&zip, &unpacked).map_err(io::Error::other)?;
    on_progress("Staging XIris runtime…", 96);
    stage_xiris_files(&dir, host_exe, &unpacked, &release)?;
    drop(stage);

    let (refreshed_addons, addon_warnings) = refresh_existing_xiris_addons(&dir, windower_dir, ashita_dir);
    on_progress(&format!("XIris {} ready", release.tag), 100);
    Ok(XIrisInstallOutcome {
        dir,
        version: release.tag,
        refreshed_addons,
        addon_warnings,
    })
}

/// Copy safe non-binary user customizations (`lamp-places.txt`, `vr-settings.ini`,
/// `xiris/settings/*`) from a manual `XIris` directory into Crystal's managed `XIris` folder
/// without changing the source, following links, or replacing a player's settings.
fn copy_manual_xiris_user_files(src_root: &Path, dst_dir: &Path) {
    const MAX_USER_TEXT_BYTES: u64 = 16 * 1024 * 1024;
    const MAX_SETTINGS_FILES: usize = 64;

    for name in ["lamp-places.txt", "vr-settings.ini"] {
        let src = join_case_insensitive(src_root, OsStr::new(name));
        if let Ok(meta) = fs::symlink_metadata(&src)
            && !meta.file_type().is_symlink()
            && meta.is_file()
            && meta.len() <= MAX_USER_TEXT_BYTES
            && let Ok(bytes) = fs::read(&src)
        {
            let _ = publish_graphics_file(&dst_dir.join(name), &bytes);
        }
    }

    if let Some((src_settings, _)) = resolve_real_subdir_ci(src_root, &["xiris", "settings"])
        && let Ok(entries) = fs::read_dir(&src_settings)
    {
        let dst_settings = dst_dir.join("xiris").join("settings");
        if crate::util::create_dirs_confined(dst_dir, &dst_settings).is_err() {
            return;
        }
        let mut copied = 0usize;
        for entry in entries.flatten() {
            if copied >= MAX_SETTINGS_FILES {
                break;
            }
            let src_file = entry.path();
            let Ok(fmeta) = fs::symlink_metadata(&src_file) else {
                continue;
            };
            if fmeta.file_type().is_symlink()
                || !fmeta.is_file()
                || fmeta.len() > 4 * 1024 * 1024
            {
                continue;
            }
            let Some(name) = src_file.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            let allowed_ext = lower.ends_with(".ini")
                || lower.ends_with(".json")
                || lower.ends_with(".toml")
                || lower.ends_with(".txt")
                || lower.ends_with(".cfg");
            if !allowed_ext || !is_safe_relative_path(Path::new(name)) {
                continue;
            }
            if let Ok(bytes) = fs::read(&src_file) {
                let _ = publish_graphics_file(&dst_settings.join(name), &bytes);
                copied += 1;
            }
        }
    }
}

/// Non-destructively import an existing manual `XIris` installation (e.g. from `PlayOnlineViewer`
/// or a custom folder) into Crystal's isolated `<data_dir>/graphics/xiris` directory with full
/// PE validation, preserving `shader-cache.bin`, `lamp-places.txt`, and `xiris/settings/`.
pub fn import_xiris_from_dir(
    src_dir: &Path,
    data_dir: &Path,
    host_exe: &Path,
    windower_dir: Option<&Path>,
    ashita_dir: Option<&Path>,
) -> io::Result<XIrisInstallOutcome> {
    let src_root = resolve_manual_xiris_root(src_dir).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "No XIris installation found in '{}' (expected d3d8.dll and xiris\\xiris-helper.exe).",
                src_dir.display()
            ),
        )
    })?;
    let dst_dir = xiris_dir(data_dir);
    if paths_refer_to_same_dir(&src_root, &dst_dir) {
        let _ = sync_xiris_host(&dst_dir, host_exe)?;
        let version = xiris_installed_version(data_dir).unwrap_or_else(|| "manual".into());
        let (refreshed_addons, addon_warnings) = refresh_existing_xiris_addons(&dst_dir, windower_dir, ashita_dir);
        return Ok(XIrisInstallOutcome {
            dir: dst_dir,
            version,
            refreshed_addons,
            addon_warnings,
        });
    }

    let manifest_src = src_root.join("xiris-manifest.json");
    let existing_ver = is_real_file(&manifest_src)
        .then(|| fs::read_to_string(&manifest_src).ok())
        .flatten()
        .and_then(|raw| serde_json::from_str::<XIrisManifest>(&raw).ok())
        .map(|m| m.version.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "manual".into());
    let release = XIrisReleaseInfo {
        tag: existing_ver.clone(),
        asset_name: "manual-import".into(),
        download_url: String::new(),
        size: 0,
        sha256: None,
        html_url: String::new(),
    };
    stage_xiris_files(&dst_dir, host_exe, &src_root, &release)?;
    copy_manual_xiris_user_files(&src_root, &dst_dir);
    let (refreshed_addons, addon_warnings) = refresh_existing_xiris_addons(&dst_dir, windower_dir, ashita_dir);
    Ok(XIrisInstallOutcome {
        dir: dst_dir,
        version: existing_ver,
        refreshed_addons,
        addon_warnings,
    })
}

fn remove_empty_dirs_bottom_up(dir: &Path) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if fs::symlink_metadata(&p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
                remove_empty_dirs_bottom_up(&p);
            }
        }
    }
    let _ = fs::remove_dir(dir);
}

/// Remove managed `XIris` binaries without touching FFXI's folder, preserving user runtime logs,
/// shader caches, and `xiris/settings/` (`xiris*.log`, `shader-cache.bin`, `vr-settings.ini`,
/// `xiris/settings/*`) if present. Returns `Err` if a managed binary cannot be removed or renamed aside.
pub fn remove_xiris(data_dir: &Path) -> io::Result<()> {
    let dir = xiris_dir(data_dir);
    if !dir.is_dir() {
        return Ok(());
    }
    reject_symlink_ancestors_in_root(data_dir, &dir.join("xiris"))?;
    reject_symlink_ancestors_in_root(&dir, &dir.join("linux-helper"))?;
    sweep_stale_old_host_binaries(&dir);
    sweep_stale_old_host_binaries(&dir.join("xiris"));
    rescue_subdir_logs(&dir, "linux-helper");
    rescue_subdir_logs(&dir, "xiris");
    let manifest = is_real_file(&dir.join("xiris-manifest.json"))
        .then(|| fs::read(dir.join("xiris-manifest.json")).ok())
        .flatten()
        .and_then(|raw| serde_json::from_slice::<XIrisManifest>(&raw).ok());
    #[cfg(not(windows))]
    linux::remove(&dir, manifest.as_ref());
    if let Some(manifest) = manifest {
        for rel in &manifest.files {
            if let Some(path) = removable_manifest_file(&dir, &manifest, rel) {
                remove_file_or_rename_aside_if_locked(&path)?;
            }
        }
    }
    for name in [
        "d3d8.dll",
        "xiris-helper.exe",
        "amd_fidelityfx_denoiser_dx12.dll",
        "amd_fidelityfx_loader_dx12.dll",
        "amd_fidelityfx_upscaler_dx12.dll",
        "amd_fidelityfx_framegeneration_dx12.dll",
        "nvngx_dlss.dll",
        "nvngx_dlssg.dll",
        "nvngx_dlssd.dll",
        "dxcompiler.dll",
        "dxil.dll",
        "material-labels.bin",
        "material-labels-NextHD.bin",
        "pol.exe",
        "xiris-manifest.json",
        "README.md",
        "CHANGELOG.md",
        "CREDITS.md",
        "xiris/xiris-helper.exe",
        "xiris/amd_fidelityfx_denoiser_dx12.dll",
        "xiris/amd_fidelityfx_loader_dx12.dll",
        "xiris/amd_fidelityfx_upscaler_dx12.dll",
        "xiris/amd_fidelityfx_framegeneration_dx12.dll",
        "xiris/nvngx_dlss.dll",
        "xiris/nvngx_dlssg.dll",
        "xiris/nvngx_dlssd.dll",
        "xiris/dxcompiler.dll",
        "xiris/dxil.dll",
    ] {
        let p = wrapper_path(&dir, name)?;
        if let Ok(meta) = fs::symlink_metadata(&p)
            && !(is_release_binary(name) && meta.permissions().readonly())
        {
            remove_file_or_rename_aside_if_locked(&p)?;
        }
    }
    let _ = fs::remove_dir(dir.join("linux-helper"));
    // Prune ONLY empty directories bottom-up so user settings under `xiris/settings/` and any
    // other user files survive unharmed.
    for sub in ["xiris", "addons", "windower", "licenses", "shaders"] {
        remove_empty_dirs_bottom_up(&join_case_insensitive(&dir, sub.as_ref()));
    }
    let _ = fs::remove_dir(&dir);
    Ok(())
}

