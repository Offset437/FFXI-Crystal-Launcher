//! Windower 4 native HTTPS update checker and parallel updater (core, plugins, resources, Lua).

use super::{
    curl_https_get_with_headers, fetch_github_commit, find_case_insensitive_dir,
    find_case_insensitive_file, is_safe_manifest_token, parse_windower_manifest,
    parse_dotted_version, parse_windower_resources_manifest, read_pe_file_version,
    read_windower_stamp, write_windower_stamp, WindowerStamp,
    WindowerUpdatePlan, MAX_MANIFEST_BYTES,
    WINDOWER_FILES_BASE, WINDOWER_LUA_ARCHIVE_URL, WINDOWER_LUA_COMMIT_API, WINDOWER_MANIFEST_URL,
    WINDOWER_RES_LUA_BASE, WINDOWER_RES_MANIFEST_URL,
};
use crate::installer::{download_file_resumable, extract_zip_archive};
use crate::util::{
    addons::{marker_present, merge_windower_libraries, protected_merge, LibraryIssue, Previous}, inspect_pe32_file, is_real_dir,
    join_case_insensitive, reject_if_symlink, rename_with_retry, write_private_atomic, ScratchDir,
};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub fn check_windower_updates(windower_dir: &Path) -> Result<WindowerUpdatePlan, String> {
    let (_, manifest_bytes) =
        curl_https_get_with_headers(WINDOWER_MANIFEST_URL, &[], MAX_MANIFEST_BYTES, false)?;
    let raw_manifest_xml = String::from_utf8(manifest_bytes)
        .map_err(|e| format!("Non-UTF-8 Windower manifest.xml: {e}"))?;
    let manifest = parse_windower_manifest(&raw_manifest_xml)?;

    let (res_hdrs, res_bytes) =
        curl_https_get_with_headers(WINDOWER_RES_MANIFEST_URL, &[], 512 * 1024, false)?;
    let res_manifest_xml = String::from_utf8(res_bytes)
        .map_err(|e| format!("Non-UTF-8 Windower resources manifest: {e}"))?;
    let resource_files = parse_windower_resources_manifest(&res_manifest_xml);
    let res_etag = res_hdrs.get("etag").cloned().unwrap_or_default();
    let res_last_modified = res_hdrs.get("last-modified").cloned().unwrap_or_default();

    // Probe `res/lua/items.lua` length via lightweight HEAD so pre-existing Windower installs
    // without a Crystal stamp file don't trigger a false-positive first-run resource download.
    let res_items_size = curl_https_get_with_headers(
        &format!("{WINDOWER_RES_LUA_BASE}/items.lua"),
        &[],
        0,
        true,
    )
    .ok()
    .and_then(|(h, _)| h.get("content-length").and_then(|v| v.parse::<u64>().ok()))
    .unwrap_or(0);

    // Query Windower/Lua `stable` commit (best-effort; never fail core/resource check on GitHub rate limit).
    let (lua_commit_sha, lua_tree_sha) = fetch_github_commit(WINDOWER_LUA_COMMIT_API)
        .map(|(sha, tree, _, _)| (sha, tree))
        .unwrap_or_default();

    let stamp = read_windower_stamp(windower_dir);

    // 1. Hook.dll version comparison via PE VS_FIXEDFILEINFO
    let hook_path = find_case_insensitive_file(windower_dir, "Hook.dll")
        .unwrap_or_else(|| windower_dir.join("Hook.dll"));
    let local_hook_ver = read_pe_file_version(&hook_path);
    let remote_hook_ver = parse_dotted_version(&manifest.hook_version);
    let update_hook = !hook_path.is_file()
        || match (local_hook_ver, remote_hook_ver) {
            (Some(loc), Some(rem)) => loc < rem,
            (None, Some(_)) => true,
            _ => false,
        };

    // 2. Windower.exe version comparison (against stamp or local updates/manifest.xml)
    let launcher_path = find_case_insensitive_file(windower_dir, "Windower.exe")
        .unwrap_or_else(|| windower_dir.join("Windower.exe"));
    let updates_dir = find_case_insensitive_dir(windower_dir, "updates")
        .unwrap_or_else(|| windower_dir.join("updates"));
    let local_manifest_path = find_case_insensitive_file(&updates_dir, "manifest.xml")
        .unwrap_or_else(|| updates_dir.join("manifest.xml"));
    let local_manifest_launcher_ver = fs::read_to_string(&local_manifest_path)
        .ok()
        .and_then(|s| parse_windower_manifest(&s).ok())
        .map(|m| m.launcher_version);
    let known_launcher_ver = stamp
        .as_ref()
        .map(|s| s.launcher_version.as_str())
        .filter(|s| !s.is_empty())
        .or(local_manifest_launcher_ver.as_deref());
    let update_launcher = !manifest.launcher_version.is_empty()
        && (!launcher_path.is_file()
            || known_launcher_ver.is_some_and(|loc| {
                match (
                    parse_dotted_version(loc),
                    parse_dotted_version(&manifest.launcher_version),
                ) {
                    (Some(lv), Some(rv)) => lv < rv,
                    _ => loc != manifest.launcher_version,
                }
            }));

    // 3. Installed or required plugins (`plugins/<Name>.dll`, case-insensitive on Linux)
    let plugins_dir = find_case_insensitive_dir(windower_dir, "plugins")
        .unwrap_or_else(|| windower_dir.join("plugins"));
    let mut plugins_to_update = Vec::new();
    for spec in &manifest.plugins {
        let filename = format!("{}.dll", spec.name);
        let existing = find_case_insensitive_file(&plugins_dir, &filename);
        if existing.is_none() && !spec.required {
            continue;
        }
        let needs = match (
            existing.as_deref().and_then(read_pe_file_version),
            parse_dotted_version(&spec.version),
        ) {
            (Some(loc), Some(rem)) => loc < rem,
            (None, _) => true,
            _ => false,
        };
        if needs {
            plugins_to_update.push(spec.clone());
        }
    }

    // 4. Lua resources (`res/*.lua`, case-insensitive on Linux)
    let res_dir =
        find_case_insensitive_dir(windower_dir, "res").unwrap_or_else(|| windower_dir.join("res"));
    let any_res_missing = !res_dir.is_dir()
        || resource_files.iter().any(|stem| {
            let fname = format!("{stem}.lua");
            find_case_insensitive_file(&res_dir, &fname).is_none()
        });
    let update_resources = if any_res_missing {
        true
    } else if let Some(ref st) = stamp {
        (!res_etag.is_empty() && st.res_etag != res_etag)
            || (!res_last_modified.is_empty() && st.res_last_modified != res_last_modified)
            || (res_items_size > 0 && st.res_items_size > 0 && st.res_items_size != res_items_size)
    } else {
        // Pre-existing Windower install with no Crystal stamp: compare local `res/items.lua` size
        // AND `updates/resources.xml` content directly so freshly-updated installs stay Up to Date.
        let items_path = find_case_insensitive_file(&res_dir, "items.lua")
            .unwrap_or_else(|| res_dir.join("items.lua"));
        let local_items_size = fs::metadata(&items_path).map(|m| m.len()).unwrap_or(0);
        let res_xml_path = find_case_insensitive_file(&updates_dir, "resources.xml")
            .unwrap_or_else(|| updates_dir.join("resources.xml"));
        let local_res_xml = fs::read_to_string(&res_xml_path).ok();
        let size_mismatch = res_items_size > 0 && local_items_size != res_items_size;
        let xml_mismatch = local_res_xml
            .as_deref()
            .is_some_and(|local| local.trim() != res_manifest_xml.trim());
        size_mismatch || xml_mismatch
    };

    // 5. Lua addons & libs (`addons/libs/*` + already-installed addons, case-insensitive)
    let addons_dir = find_case_insensitive_dir(windower_dir, "addons")
        .unwrap_or_else(|| windower_dir.join("addons"));
    let addons_libs_dir =
        find_case_insensitive_dir(&addons_dir, "libs").unwrap_or_else(|| addons_dir.join("libs"));
    // A recent directory timestamp can come from copying an old installation. Check
    // untracked installs once against actual stock content before stamping the branch.
    let update_lua_addons = !addons_libs_dir.is_dir()
        || (!lua_commit_sha.is_empty()
            && stamp.as_ref().is_none_or(|st| st.lua_commit_sha != lua_commit_sha));

    let library_note = if update_lua_addons {
        None
    } else {
        match crate::util::addons::windower_library_issue(&addons_libs_dir) {
            Ok(None) => None,
            Ok(Some(LibraryIssue::Legacy(key))) => Some(format!(
                "addons/libs/{key} matches the older Windower live branch. Kept it unchanged. Review it if you did not pin this version."
            )),
            Ok(Some(LibraryIssue::Missing(key))) => Some(format!(
                "Missing addons/libs/{}. Install an addon to restore missing stock libraries.",
                key.replace(char::is_control, "?")
            )),
            Err(_) => Some("Could not verify addons/libs. Check the folder and its metadata.".into()),
        }
    };

    let plan = WindowerUpdatePlan {
        windower_dir: windower_dir.to_path_buf(),
        hook_version_remote: manifest.hook_version,
        update_hook,
        launcher_version_remote: manifest.launcher_version,
        update_launcher,
        plugins_to_update,
        update_resources,
        resource_files,
        res_manifest_xml,
        res_etag,
        res_last_modified,
        res_items_size,
        update_lua_addons,
        library_note,
        lua_commit_sha,
        lua_tree_sha,
        raw_manifest_xml,
    };

    // If everything is already up to date and no stamp existed yet (or an earlier stamp lacked
    // the Lua SHA due to a GitHub rate limit), seed/backfill the stamp cleanly.
    let needs_seed = stamp.is_none()
        || stamp
            .as_ref()
            .is_some_and(|st| st.lua_commit_sha.is_empty() && !plan.lua_commit_sha.is_empty());
    if !plan.has_updates() && needs_seed {
        let prev = stamp.unwrap_or_default();
        let _ = write_windower_stamp(windower_dir, &WindowerStamp::merged_from_plan(prev, &plan));
    }

    Ok(plan)
}

/// Apply all pending Windower 4 updates natively (core PE binaries, plugins, parallel `res/*.lua`,
/// and non-destructive `addons/libs` + installed addons preserving `data/` and `settings.xml`).
pub fn apply_windower_updates(
    plan: &WindowerUpdatePlan,
    cancel: Arc<AtomicBool>,
    on_progress: impl FnMut(u8, String),
) -> Result<String, String> {
    apply_windower_updates_report(plan, cancel, on_progress).map(|report| report.summary)
}

pub(crate) struct WindowerUpdateReport {
    pub summary: String,
    pub review_addons: bool,
}

pub(crate) fn apply_windower_updates_report(
    plan: &WindowerUpdatePlan,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(u8, String),
) -> Result<WindowerUpdateReport, String> {
    let root = &plan.windower_dir;
    fs::create_dir_all(root).map_err(|e| format!("Create Windower dir failed: {e}"))?;
    let mut updated_notes: Vec<String> = Vec::new();

    // 1. Hook.dll
    if plan.update_hook {
        if cancel.load(Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        on_progress(10, format!("Updating Hook.dll ({})…", plan.hook_version_remote));
        let url = format!("{WINDOWER_FILES_BASE}/Hook.dll");
        let dst = find_case_insensitive_file(root, "Hook.dll")
            .unwrap_or_else(|| root.join("Hook.dll"));
        download_pe_atomic(&url, &dst, &cancel)?;
        updated_notes.push(format!("Hook {}", plan.hook_version_remote));
    }

    // 2. Windower.exe
    if plan.update_launcher {
        if cancel.load(Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        on_progress(
            20,
            format!("Updating Windower.exe ({})…", plan.launcher_version_remote),
        );
        let url = format!("{WINDOWER_FILES_BASE}/Windower.exe");
        let dst = find_case_insensitive_file(root, "Windower.exe")
            .unwrap_or_else(|| root.join("Windower.exe"));
        download_pe_atomic(&url, &dst, &cancel)?;
        updated_notes.push(format!("Windower {}", plan.launcher_version_remote));
    }

    // 3. Installed / required plugins
    if !plan.plugins_to_update.is_empty() {
        let plugins_dir = find_case_insensitive_dir(root, "plugins")
            .unwrap_or_else(|| root.join("plugins"));
        fs::create_dir_all(&plugins_dir).map_err(|e| format!("Create plugins dir failed: {e}"))?;
        let total = plan.plugins_to_update.len();
        for (idx, plugin) in plan.plugins_to_update.iter().enumerate() {
            if cancel.load(Ordering::Acquire) {
                return Err("Cancelled".into());
            }
            if !is_safe_manifest_token(&plugin.name) {
                continue;
            }
            let pct = 25 + (((idx + 1) * 20) / total.max(1)) as u8;
            on_progress(pct, format!("Updating plugin {} ({})…", plugin.name, plugin.version));
            let filename = format!("{}.dll", plugin.name);
            let url = format!("{WINDOWER_FILES_BASE}/plugins/{filename}");
            let dst = find_case_insensitive_file(&plugins_dir, &filename)
                .unwrap_or_else(|| plugins_dir.join(&filename));
            download_pe_atomic(&url, &dst, &cancel)?;
        }
        updated_notes.push(format!("{} plugin(s)", total));
    }

    // 4. Parallel Lua resources (`res/*.lua`)
    if plan.update_resources && !plan.resource_files.is_empty() {
        let res_dir =
            find_case_insensitive_dir(root, "res").unwrap_or_else(|| root.join("res"));
        fs::create_dir_all(&res_dir).map_err(|e| format!("Create res dir failed: {e}"))?;
        on_progress(
            50,
            format!("Updating {} Windower resource files…", plan.resource_files.len()),
        );
        let total = plan.resource_files.len();
        let next_idx = AtomicUsize::new(0);
        let done_count = AtomicUsize::new(0);
        let first_err: Mutex<Option<String>> = Mutex::new(None);
        let worker_count = 6usize.min(total.max(1));

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                let next_idx = &next_idx;
                let done_count = &done_count;
                let first_err = &first_err;
                let cancel = &cancel;
                let res_dir = &res_dir;
                let files = &plan.resource_files;
                scope.spawn(move || loop {
                    if cancel.load(Ordering::Acquire)
                        || first_err.lock().ok().is_some_and(|e| e.is_some())
                    {
                        break;
                    }
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= files.len() {
                        break;
                    }
                    let stem = &files[i];
                    if !is_safe_manifest_token(stem) {
                        continue;
                    }
                    let url = format!("{WINDOWER_RES_LUA_BASE}/{stem}.lua");
                    let part = res_dir.join(format!(".crystal-{stem}.lua.part"));
                    let fname = format!("{stem}.lua");
                    let dst = find_case_insensitive_file(res_dir, &fname)
                        .unwrap_or_else(|| res_dir.join(&fname));
                    let _ = fs::remove_file(&part);
                    match download_file_resumable(&url, &part, None, cancel, |_, _| {}) {
                        Ok(_) => {
                            if let Err(err) = rename_with_retry(&part, &dst) {
                                let _ = fs::remove_file(&part);
                                if let Ok(mut g) = first_err.lock() {
                                    *g = Some(format!("Failed to replace {stem}.lua: {err}"));
                                }
                                break;
                            }
                            done_count.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(err) => {
                            let _ = fs::remove_file(&part);
                            if let Ok(mut g) = first_err.lock() {
                                *g = Some(format!("Failed to download {stem}.lua: {err}"));
                            }
                            break;
                        }
                    }
                });
            }
        });

        if cancel.load(Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        if let Some(err) = first_err.into_inner().ok().flatten() {
            return Err(err);
        }
        let updates_dir =
            find_case_insensitive_dir(root, "updates").unwrap_or_else(|| root.join("updates"));
        let _ = fs::create_dir_all(&updates_dir);
        let res_xml_dst = find_case_insensitive_file(&updates_dir, "resources.xml")
            .unwrap_or_else(|| updates_dir.join("resources.xml"));
        let _ = write_private_atomic(&res_xml_dst, plan.res_manifest_xml.as_bytes());
        updated_notes.push(format!("{} resources", done_count.load(Ordering::Relaxed)));
        on_progress(75, "Windower resources updated".into());
    }

    let mut retry_lua = false;
    let mut protected_addons = None;
    let mut review_addons = plan.library_note.is_some();
    if let Some(note) = &plan.library_note {
        updated_notes.push(note.clone());
    }
    if plan.update_lua_addons {
        on_progress(80, "Checking Windower Lua addons and libraries against stable…".into());
        let result = apply_windower_lua(root, &plan.lua_commit_sha, None, &cancel)?;
        retry_lua = result.retry_legacy;
        review_addons = retry_lua || result.libs_incomplete.is_some() || result.preserved_path("libs").is_some();
        updated_notes.push(result.summary());
        protected_addons = Some(result.preserved.iter()
            .filter_map(|path| path.split('/').next())
            .filter(|name| !name.eq_ignore_ascii_case("libs"))
            .map(str::to_ascii_lowercase)
            .collect());
    }

    // Persist manifests & Crystal state stamp atomically, preserving prior valid Lua/resource
    // fields when a transient GitHub rate limit or HEAD failure produced empty values.
    let updates_dir =
        find_case_insensitive_dir(root, "updates").unwrap_or_else(|| root.join("updates"));
    let _ = fs::create_dir_all(&updates_dir);
    let manifest_dst = find_case_insensitive_file(&updates_dir, "manifest.xml")
        .unwrap_or_else(|| updates_dir.join("manifest.xml"));
    let _ = write_private_atomic(&manifest_dst, plan.raw_manifest_xml.as_bytes());
    let prev = read_windower_stamp(root).unwrap_or_default();
    // A failed comparison must not erase evidence of a beta 5/6 rollback.
    let rollback_revision = (retry_lua && prev.lua_commit_sha == LEGACY_LUA_COMMIT)
        .then(|| (prev.lua_commit_sha.clone(), prev.lua_tree_sha.clone()));
    let mut stamp = WindowerStamp::merged_from_plan(prev, plan);
    if let Some(names) = protected_addons {
        stamp.protected_addons = names;
    }
    if retry_lua {
        // The stable archive was applied only where independent ownership checks passed.
        (stamp.lua_commit_sha, stamp.lua_tree_sha) = rollback_revision.unwrap_or_default();
    }
    let _ = write_windower_stamp(root, &stamp);

    let summary = if updated_notes.is_empty() {
        "Windower 4 is already up to date".into()
    } else {
        format!("Windower 4 update: {}", updated_notes.join(", "))
    };
    on_progress(100, summary.clone());
    Ok(WindowerUpdateReport { summary, review_addons })
}

pub(crate) fn download_pe_atomic(url: &str, dst: &Path, cancel: &Arc<AtomicBool>) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(dst)
        && meta.file_type().is_symlink()
    {
        return Err(format!("Refusing to overwrite symlink {}", dst.display()));
    }
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let fname = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("binary.dll");
    let part = parent.join(format!(".crystal-{fname}.part"));
    let _ = fs::remove_file(&part);
    if let Err(e) = download_file_resumable(url, &part, None, cancel, |_, _| {}) {
        let _ = fs::remove_file(&part);
        if matches!(e, crate::installer::InstallerError::Cancelled)
            || cancel.load(Ordering::Acquire)
        {
            return Err("Cancelled".into());
        }
        return Err(format!("Download {fname} failed: {e}"));
    }
    if inspect_pe32_file(&part).is_none() {
        let _ = fs::remove_file(&part);
        return Err(format!("Downloaded {fname} is not a valid 32-bit Windows PE binary"));
    }
    rename_with_retry(&part, dst).map_err(|e| {
        let _ = fs::remove_file(&part);
        format!("Replace {fname} failed (close FFXI/Windower first): {e}")
    })
}

// Final live revision distributed by beta 6. Fetch only when an untracked addon differs
// from stable. Never use an installed stamp or the working copy itself as proof of stock.
const LEGACY_LUA_COMMIT: &str = "5a35aeffa01aa47ea2a7898a7015fccb586728a0";

fn download_lua_archive(stage: &Path, commit: &str, cancel: &AtomicBool) -> Result<PathBuf, String> {
    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled".into());
    }
    let (url, revision) = if commit.is_empty() {
        (WINDOWER_LUA_ARCHIVE_URL.to_string(), "stable")
    } else if commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        (format!("https://github.com/Windower/Lua/archive/{commit}.zip"), commit)
    } else {
        return Err("Invalid Windower Lua commit.".into());
    };
    let zip = stage.join(format!("{revision}.zip"));
    download_file_resumable(&url, &zip, None, cancel, |_, _| {}).map_err(|e| {
        if cancel.load(Ordering::Acquire) {
            "Cancelled".to_owned()
        } else {
            format!("Download Windower Lua archive failed: {e}")
        }
    })?;
    let unpacked = stage.join(revision);
    fs::create_dir(&unpacked).map_err(|e| format!("Create Windower staging folder failed: {e}"))?;
    extract_zip_archive(&zip, &unpacked)
        .map_err(|e| format!("Extract Windower Lua archive failed: {e}"))?;
    let addons = unpacked.join(format!("Lua-{revision}")).join("addons");
    if !is_real_dir(&addons.join("libs")) {
        return Err("Unexpected Windower Lua archive revision or missing addons/libs.".into());
    }
    Ok(addons)
}

pub(crate) fn apply_windower_lua(
    root: &Path,
    commit: &str,
    requested: Option<&str>,
    cancel: &AtomicBool,
) -> Result<LuaReport, String> {
    if !is_real_dir(root) {
        return Err("Windower 4 folder was not found.".into());
    }
    let stage = ScratchDir::new_in(root, ".crystal-windower-lua")
        .map_err(|e| format!("Create Windower staging folder failed: {e}"))?;
    let src = download_lua_archive(stage.path(), commit, cancel)?;
    let dst = join_case_insensitive(root, "addons".as_ref());
    let report = merge_lua(&src, &dst, requested, cancel, || {
        download_lua_archive(stage.path(), LEGACY_LUA_COMMIT, cancel)
            .map(Some).map_err(io::Error::other)
    }).map_err(|err| {
        if cancel.load(Ordering::Acquire) {
            "Cancelled".to_owned()
        } else {
            format!("Windower Lua update failed: {err}")
        }
    })?;
    if let Some(name) = requested
        && let Some(path) = report.preserved_path(name)
    {
        return Err(format!("Kept local addon '{name}' unchanged. Review addons/{path} before updating."));
    }
    Ok(report)
}

#[derive(Default)]
pub(crate) struct LuaReport {
    updated: usize,
    libs_updated: bool,
    libs_incomplete: Option<String>,
    retry_legacy: bool,
    preserved: Vec<String>,
}

impl LuaReport {
    pub(crate) fn preserved_path(&self, name: &str) -> Option<&str> {
        self.preserved.iter().map(String::as_str)
            .find(|path| path.split('/').next().is_some_and(|dir| dir.eq_ignore_ascii_case(name)))
    }

    fn summary(&self) -> String {
        let mut note = format!("{} Lua addon(s) updated", self.updated);
        if self.libs_updated {
            note.push_str(", libraries updated");
        }
        if !self.preserved.is_empty() {
            note.push_str(&format!(", kept local files in {}", self.preserved.join(", ")));
        }
        if let Some(path) = &self.libs_incomplete {
            note.push_str(&format!(". Some shared libraries may be missing. Review addons/{path} before loading addons"));
        }
        if self.retry_legacy {
            note.push_str(". Could not verify the older archive. Crystal will retry on the next check.");
        }
        note
    }
}

/// Update shared libraries and already-installed official addons. Untracked files must
/// match the incoming stock archive before Crystal takes ownership on subsequent updates.
pub fn merge_windower_addons_preserving_user_data(
    src_addons: &Path,
    dst_addons: &Path,
) -> io::Result<usize> {
    Ok(merge_lua(src_addons, dst_addons, None, &AtomicBool::new(false), || Ok(None))?.updated)
}

fn merge_lua(
    src: &Path,
    dst: &Path,
    requested: Option<&str>,
    cancel: &AtomicBool,
    mut legacy: impl FnMut() -> io::Result<Option<PathBuf>>,
) -> io::Result<LuaReport> {
    reject_if_symlink(src)?;
    reject_if_symlink(dst)?;
    fs::create_dir_all(dst)?;

    let mut report = LuaReport::default();
    // Wine can expose two folders with the same case-insensitive name. Never choose
    // one arbitrarily, and never follow links when checking whether an addon is present.
    let mut installed = BTreeMap::new();
    for entry in fs::read_dir(dst)? {
        let entry = entry?;
        let key = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let dir = entry.file_type()?.is_dir().then(|| entry.path());
        installed.entry(key).and_modify(|slot| *slot = None).or_insert(dir);
    }
    let mut candidates = BTreeMap::new();
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let key = name.to_ascii_lowercase();
        let libs = key == "libs";
        if !libs && requested.is_some_and(|selected| !selected.eq_ignore_ascii_case(&name)) {
            continue;
        }
        if candidates.insert((libs, key), (name, entry.path())).is_some() {
            return Err(io::Error::other("Ambiguous Windower addon names in archive"));
        }
    }
    if let Some(name) = requested {
        let Some((_, source)) = candidates.get(&(false, name.to_ascii_lowercase())) else {
            return Err(io::Error::other(format!(
                "Addon '{name}' was not found in the stable archive."
            )));
        };
        if find_case_insensitive_file(source, &format!("{name}.lua")).is_none() {
            return Err(io::Error::other(format!(
                "Addon '{name}' is missing its entry script in the stable archive."
            )));
        }
    }
    let previous = std::cell::OnceCell::new();
    // Only a full update after a beta 5/6 write may reconsider tracked files.
    // The stamp permits a comparison, never a replacement by itself.
    let rollback = requested.is_none() && dst.parent().and_then(read_windower_stamp)
        .is_some_and(|stamp| stamp.lua_commit_sha == LEGACY_LUA_COMMIT);
    // Process the requested addon first so a protected direct install has no side effects.
    for ((libs, key), (name, source)) in candidates {
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }
        let dest = match installed.remove(&key) {
            Some(Some(dir)) => dir,
            Some(None) => {
                if libs {
                    report.libs_incomplete = Some(name.clone());
                }
                report.preserved.push(name);
                if requested.is_some() && !libs {
                    break;
                }
                continue;
            }
            None if !libs && requested.is_none() => continue,
            None => dst.join(&name),
        };
        if !libs && requested.is_none() {
            // Uninstall leaves a data-only directory behind. Never resurrect the addon.
            let main = join_case_insensitive(&dest, format!("{name}.lua").as_ref());
            if fs::symlink_metadata(main).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
                continue;
            }
        }
        let scope = format!("windower:{key}");
        let tracked = marker_present(&dest);
        let verified = if rollback && tracked {
            // On failure, keep unverified files, defer the comparison and allow Play.
            let prior = previous.get_or_init(&mut legacy);
            report.retry_legacy = prior.is_err();
            if cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
            }
            prior.as_ref().ok().and_then(Option::as_ref)
                .and_then(|root| find_case_insensitive_dir(root, &name))
        } else {
            None
        };
        let mut result = if libs && tracked {
            merge_windower_libraries(&source, &dest, verified.as_deref(), requested.is_some())
        } else {
            protected_merge(&source, &dest, &scope, verified.as_deref().map(Previous::Directory), |_| true)
        };
        if !tracked && result.as_ref().is_ok_and(|r| r.preserved.is_some()) && !marker_present(&dest) {
            let prior = previous.get_or_init(&mut legacy);
            if cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
            }
            let old = prior.as_ref().ok().and_then(Option::as_ref)
                .and_then(|root| find_case_insensitive_dir(root, &name));
            if libs && (old.is_some() || requested.is_some()) {
                result = merge_windower_libraries(&source, &dest, old.as_deref(), requested.is_some());
            } else if let Some(old) = old {
                result = protected_merge(&source, &dest, &scope, Some(Previous::Directory(&old)), |_| true);
            }
            report.retry_legacy = prior.is_err();
        }
        // Report only the relative path, never a player's full install location.
        let relative = |path: &Path| path.strip_prefix(dst)
            .map(|rel| rel.to_string_lossy().replace('\\', "/").replace(char::is_control, "?"))
            .unwrap_or_else(|_| name.clone());
        match result {
            Ok(r) => {
                if libs {
                    report.libs_updated = r.copied > 0;
                    report.libs_incomplete = r.incomplete.as_deref().map(relative);
                } else {
                    report.updated += usize::from(r.copied > 0);
                }
                let Some(path) = r.preserved else { continue };
                report.preserved.push(relative(&path));
            }
            Err(e) if e.kind() != io::ErrorKind::InvalidData => return Err(e),
            Err(_) => {
                if libs {
                    report.libs_incomplete = Some(name.clone());
                }
                report.preserved.push(name);
            }
        }
        if requested.is_some() && !libs {
            break;
        }
    }
    if let (Some(name), Some(path)) = (requested, &report.libs_incomplete) {
        return Err(io::Error::other(format!(
            "Shared libraries for '{name}' may be missing. Review addons/{path} before enabling. Autoload was left unchanged."
        )));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TestDir;

    fn put(dir: &Path, name: &str, contents: &str) {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn migration_checks_stock_bytes_and_leaves_edited_and_uninstalled_addons_alone() {
        let tmp = TestDir::new("windower-migrate");
        let (old, src, dst) = (tmp.join("live"), tmp.join("stable"), tmp.join("addons"));
        for path in ["GearSwap/GearSwap.lua", "GearSwap/helper.lua", "cancel/cancel.lua", "libs/packets.lua"] {
            put(&old, path, "old");
            put(&src, path, "stable");
            put(&dst, path, "old");
        }
        put(&src, "GearSwap/new.lua", "new");
        put(&dst, "GearSwap/helper.lua", "edited");
        put(&dst, "libs/packets.lua", "my library");
        put(&src, "widescan/widescan.lua", "new addon");
        put(&dst, "widescan/data/PLD.lua", "player data");
        put(&dst, "ThirdParty/ThirdParty.lua", "custom");
        let cancel = AtomicBool::new(false);
        let report = merge_lua(&src, &dst, None, &cancel, || Ok(Some(old.clone()))).unwrap();
        assert_eq!(report.updated, 1);
        assert!(!report.libs_updated);
        assert_eq!(report.preserved_path("libs"), Some("libs/packets.lua"));
        assert_eq!(report.preserved, ["GearSwap/helper.lua", "libs/packets.lua"]);
        assert!(report.summary().contains("kept local files in GearSwap/helper.lua, libs/packets.lua"));
        assert_eq!(fs::read(dst.join("cancel/cancel.lua")).unwrap(), b"stable");
        assert_eq!(fs::read(dst.join("GearSwap/GearSwap.lua")).unwrap(), b"old");
        assert_eq!(fs::read(dst.join("GearSwap/helper.lua")).unwrap(), b"edited");
        assert!(!dst.join("GearSwap/new.lua").exists());
        assert!(!dst.join("widescan/widescan.lua").exists());
        assert_eq!(fs::read(dst.join("libs/packets.lua")).unwrap(), b"my library");
        assert_eq!(fs::read(dst.join("ThirdParty/ThirdParty.lua")).unwrap(), b"custom");
    }

    #[test]
    fn unavailable_old_archive_keeps_unknown_files_and_still_updates_tracked_stock() {
        let tmp = TestDir::new("windower-archive-unavailable");
        let (src, dst) = (tmp.join("stable"), tmp.join("addons"));
        put(&src, "libs/packets.lua", "old");
        merge_windower_addons_preserving_user_data(&src, &dst).unwrap();
        put(&src, "libs/packets.lua", "new");
        for addon in ["one", "two"] {
            let script = format!("{addon}/{addon}.lua");
            put(&dst, &script, "unknown");
            put(&src, &script, "new");
        }
        let mut calls = 0;
        let report = merge_lua(&src, &dst, None, &AtomicBool::new(false), || {
            calls += 1;
            Err(io::Error::other("unavailable"))
        }).unwrap();
        assert_eq!(calls, 1);
        assert!(report.retry_legacy);
        assert_eq!(report.preserved, ["one/one.lua", "two/two.lua"]);
        assert_eq!(fs::read(dst.join("one/one.lua")).unwrap(), b"unknown");
        assert_eq!(fs::read(dst.join("libs/packets.lua")).unwrap(), b"new");
    }

    #[test]
    fn direct_install_requires_the_entry_script_before_copying_helpers() {
        let tmp = TestDir::new("windower-direct-incomplete");
        let (src, dst) = (tmp.join("source"), tmp.join("installed"));
        put(&src, "Sample/metadata.lua", "helper");
        put(&src, "libs/shared.lua", "shared");
        put(&dst, "Sample/data/user.xml", "player data");
        let install = || {
            merge_lua(&src, &dst, Some("sample"), &AtomicBool::new(false), || {
                Ok(None)
            })
        };
        assert!(install().is_err());
        assert!(!dst.join("Sample/metadata.lua").exists());
        assert!(!dst.join("libs").exists());
        put(&src, "Sample/SAMPLE.LUA", "entry");
        assert_eq!(install().unwrap().updated, 1);
        assert_eq!(
            fs::read(dst.join("Sample/data/user.xml")).unwrap(),
            b"player data"
        );
    }

    #[test]
    fn direct_install_skips_edited_target_before_touching_shared_libraries() {
        let tmp = TestDir::new("windower-direct");
        let (src, dst) = (tmp.join("src"), tmp.join("addons"));
        put(&src, "Cancel/Cancel.lua", "stock");
        put(&src, "libs/packets.lua", "stock");
        put(&dst, "cancel/CANCEL.LUA", "custom");
        let cancel = AtomicBool::new(false);
        let install = || merge_lua(&src, &dst, Some("CANCEL"), &cancel, || Ok(None)).unwrap();
        assert_eq!(install().preserved, ["cancel/CANCEL.LUA"]);
        assert!(!dst.join("libs").exists());
        assert_eq!(fs::read(dst.join("cancel/CANCEL.LUA")).unwrap(), b"custom");
        fs::remove_file(dst.join("cancel/CANCEL.LUA")).unwrap();
        put(&dst, "libs/packets.lua", "my library");
        let report = install();
        assert_eq!(report.updated, 1);
        assert_eq!(report.preserved_path("libs"), Some("libs/packets.lua"));
        assert_eq!(fs::read(dst.join("cancel/Cancel.lua")).unwrap(), b"stock");
        assert_eq!(fs::read(dst.join("libs/packets.lua")).unwrap(), b"my library");
    }

    #[test]
    fn beta_six_rollback_requires_a_live_stamp_and_verified_stock() {
        let tmp = TestDir::new("windower-rollback");
        let (old, src, root) = (tmp.join("live"), tmp.join("stable"), tmp.join("windower"));
        let dst = root.join("addons");
        let cancel = AtomicBool::new(false);
        let files = [
            "cancel/cancel.lua", "GearSwap/GearSwap.lua", "GearSwap/helper.lua",
            "Trial/Trial.lua", "Trial/removed.lua", "libs/resources.lua",
            "libs/packets/fields.lua", "libs/texts.lua",
        ];
        for file in files {
            put(&old, file, "live");
            put(&src, file, "stable");
            put(&dst, file, "stable");
        }
        let no_lookup = || panic!("unexpected live archive lookup");
        merge_lua(&src, &dst, None, &cancel, no_lookup).unwrap();
        for file in files {
            put(&dst, file, "live");
        }
        put(&dst, "GearSwap/helper.lua", "edited");
        put(&dst, "libs/packets/fields.lua", "edited");
        put(&dst, "libs/local.lua", "mine");
        put(&dst, "Custom/Custom.lua", "mine");
        fs::remove_file(dst.join("libs/texts.lua")).unwrap();
        fs::remove_file(dst.join("Trial/removed.lua")).unwrap();

        // A matching old file without a downgrade stamp can be a deliberate pin.
        let report = merge_lua(&src, &dst, None, &cancel, no_lookup).unwrap();
        assert_eq!(report.updated, 0);
        assert!(!report.libs_updated);
        assert_eq!(fs::read(dst.join("libs/resources.lua")).unwrap(), b"live");
        write_windower_stamp(&root, &WindowerStamp {
            lua_commit_sha: LEGACY_LUA_COMMIT.into(),
            ..Default::default()
        }).unwrap();
        let direct = merge_lua(&src, &dst, Some("cancel"), &cancel, no_lookup).unwrap();
        assert!(direct.preserved_path("cancel").is_some());
        let offline = merge_lua(&src, &dst, None, &cancel, || Err(io::Error::other("offline"))).unwrap();
        assert!(offline.retry_legacy && !offline.libs_updated && offline.updated == 0);
        assert_eq!(fs::read(dst.join("cancel/cancel.lua")).unwrap(), b"live");
        assert_eq!(read_windower_stamp(&root).unwrap().lua_commit_sha, LEGACY_LUA_COMMIT);

        let mut calls = 0;
        let report = merge_lua(&src, &dst, None, &cancel, || {
            calls += 1;
            Ok(Some(old.clone()))
        }).unwrap();
        assert_eq!(calls, 1);
        assert_eq!(report.updated, 1);
        assert!(report.libs_updated);
        assert_eq!(report.libs_incomplete.as_deref(), Some("libs/texts.lua"));
        for (file, expected) in [
            ("cancel/cancel.lua", "stable"), ("libs/resources.lua", "stable"),
            ("GearSwap/GearSwap.lua", "live"), ("GearSwap/helper.lua", "edited"),
            ("Trial/Trial.lua", "live"), ("libs/packets/fields.lua", "edited"),
            ("libs/local.lua", "mine"), ("Custom/Custom.lua", "mine"),
        ] {
            assert_eq!(fs::read_to_string(dst.join(file)).unwrap(), expected, "{file}");
        }
        assert!(!dst.join("Trial/removed.lua").exists());
        assert!(!dst.join("libs/texts.lua").exists());
    }

    #[test]
    fn shared_stock_migrates_beside_edits_and_only_explicit_installs_repair_deletions() {
        let tmp = TestDir::new("windower-shared");
        let (old, src, dst) = (tmp.join("live"), tmp.join("stable"), tmp.join("addons"));
        let cancel = AtomicBool::new(false);
        for name in ["libs/resources.lua", "libs/packets/fields.lua", "libs/texts.lua"] {
            put(&old, name, "live");
            put(&src, name, "stable");
        }
        put(&src, "libs/new.lua", "new library");
        put(&src, "Trial/Trial.lua", "require('resources')");
        put(&dst, "Libs/private.lua", "mine");
        put(&dst, "Libs/packets/FIELDS.lua", "edited");
        put(&dst, "Libs/texts.lua", "live");
        let sync = || merge_lua(&src, &dst, None, &cancel, || Ok(Some(old.clone()))).unwrap();
        let report = sync();
        assert!(report.libs_updated);
        assert_eq!(report.preserved_path("libs"), Some("Libs/packets/FIELDS.lua"));
        let missing = || crate::util::addons::windower_library_issue(&dst.join("Libs")).unwrap();
        assert_eq!(missing(), Some(LibraryIssue::Missing("resources.lua".into())));
        assert_eq!(report.libs_incomplete.as_deref(), Some("Libs/resources.lua"));
        assert!(report.summary().contains("Review addons/Libs/resources.lua"));
        assert_eq!(fs::read(dst.join("Libs/texts.lua")).unwrap(), b"stable");
        assert_eq!(fs::read(dst.join("Libs/new.lua")).unwrap(), b"new library");
        assert!(!dst.join("Libs/resources.lua").exists());

        let install = || merge_lua(&src, &dst, Some("Trial"), &cancel, || panic!("already tracked")).unwrap();
        let report = install();
        assert!(report.libs_updated && report.libs_incomplete.is_none());
        assert_eq!(missing(), None);
        assert_eq!(fs::read(dst.join("Libs/resources.lua")).unwrap(), b"stable");
        fs::remove_file(dst.join("Libs/resources.lua")).unwrap();
        fs::remove_file(src.join("libs/resources.lua")).unwrap();
        put(&src, "libs/texts.lua", "next");
        put(&src, "libs/packets/fields.lua", "new stock");
        assert!(sync().libs_incomplete.is_none());
        assert_eq!(missing(), None, "retired libraries are no longer required");
        put(&src, "libs/resources.lua", "reintroduced");
        assert!(sync().libs_incomplete.is_some());
        assert_eq!(missing(), Some(LibraryIssue::Missing("resources.lua".into())));
        assert!(!dst.join("Libs/resources.lua").exists());
        assert_eq!(fs::read(dst.join("Libs/texts.lua")).unwrap(), b"next");
        assert!(install().libs_updated);
        assert_eq!(fs::read(dst.join("Libs/resources.lua")).unwrap(), b"reintroduced");
        assert_eq!(fs::read(dst.join("Libs/packets/FIELDS.lua")).unwrap(), b"edited");
        assert_eq!(fs::read(dst.join("Libs/private.lua")).unwrap(), b"mine");
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
    }

    #[test]
    fn explicit_install_supplies_missing_libs_and_reports_blocked_dependencies() {
        let tmp = TestDir::new("windower-shared-install");
        let (src, dst) = (tmp.join("stable"), tmp.join("addons"));
        put(&src, "Trial/Trial.lua", "require('resources')");
        put(&src, "libs/resources.lua", "stock");
        put(&dst, "libs/private.lua", "custom");
        let cancel = AtomicBool::new(false);
        let install = || merge_lua(&src, &dst, Some("Trial"), &cancel, || Err(io::Error::other("offline")));
        let report = install().unwrap();
        assert!(report.libs_updated && report.retry_legacy);
        assert_eq!(fs::read(dst.join("libs/resources.lua")).unwrap(), b"stock");
        assert!(!marker_present(&dst.join("libs")));
        put(&src, "libs/packets/fields.lua", "dependency");
        put(&dst, "libs/packets", "local file");
        let err = install().err().unwrap().to_string();
        assert!(err.contains("Review addons/libs/packets") && err.contains("Autoload was left unchanged"));
        assert_eq!(fs::read(dst.join("libs/packets")).unwrap(), b"local file");
        assert_eq!(fs::read(dst.join("libs/private.lua")).unwrap(), b"custom");
    }

    #[cfg(unix)]
    #[test]
    fn ambiguous_and_linked_addons_do_not_block_independent_stock_updates() {
        let tmp = TestDir::new("windower-conflict");
        let (src, dst) = (tmp.join("src"), tmp.join("addons"));
        for name in ["Addon/Addon.lua", "Other/Other.lua", "Linked/Linked.lua", "libs/main.lua"] {
            put(&src, name, "stock");
        }
        put(&dst, "Addon/Addon.lua", "copy 1");
        put(&dst, "ADDON/Addon.lua", "copy 2");
        put(&dst, "Other/Other.lua", "stock");
        put(&dst, "Other/data/player.lua", "user");
        put(&dst, "Other/Data/player.lua", "user");
        std::os::unix::fs::symlink(tmp.join("outside"), dst.join("Linked")).unwrap();
        let report = merge_lua(&src, &dst, None, &AtomicBool::new(false), || Ok(None)).unwrap();
        assert_eq!(report.preserved, ["Addon", "Linked", "Other"]);
        assert!(report.libs_updated);
        assert_eq!(fs::read(dst.join("Addon/Addon.lua")).unwrap(), b"copy 1");
        assert_eq!(fs::read(dst.join("ADDON/Addon.lua")).unwrap(), b"copy 2");
        assert!(!tmp.join("outside").exists());
    }
}
