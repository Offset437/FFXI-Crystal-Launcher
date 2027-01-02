//! Merge one addon at a time. Never infer ownership from an addon name, a timestamp, or
//! the upstream revision alone. A player can edit any file in an otherwise stock addon.

use super::{
    ScratchDir, case_conflict, create_dirs_confined, is_real_dir, join_case_insensitive,
    reject_if_symlink, reject_symlink_ancestors_in_root, replace_verified, sha256_file_hex,
    write_private_atomic,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const MARKER: &str = ".crystal-addon-files.json";
pub(crate) type Files = BTreeMap<String, String>;

/// An independently verified baseline for installs made before per-file tracking.
pub(crate) enum Previous<'a> {
    Directory(&'a Path),
    Verified(Files),
}

#[derive(Serialize, Deserialize)]
struct Baseline {
    scope: String,
    files: Files,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    retired: BTreeSet<String>,
}

#[derive(Default, Debug)]
pub(crate) struct MergeReport {
    pub copied: usize,
    pub preserved: Option<PathBuf>,
    /// A blocked tree or missing tracked library can leave dependencies unavailable.
    pub incomplete: Option<PathBuf>,
}

impl MergeReport {
    fn preserved(path: PathBuf) -> Self {
        Self {
            copied: 0,
            preserved: Some(path.clone()),
            incomplete: Some(path),
        }
    }
}

pub(crate) fn marker_present(dst: &Path) -> bool {
    fs::symlink_metadata(join_case_insensitive(dst, MARKER.as_ref())).is_ok()
}

/// A changed entry script proves a local edit. A matching one cannot vouch for sibling files.
pub(crate) fn windower_script_modified(dir: &Path, id: &str, bytes: &[u8]) -> bool {
    let marker = join_case_insensitive(dir, MARKER.as_ref());
    let Ok(Some((baseline, _))) = read_baseline(&marker, &format!("windower:{id}")) else {
        return false;
    };
    baseline.files.get(&format!("{id}.lua")).is_some_and(|hash| {
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && !hash.eq_ignore_ascii_case(&super::sha256_hex(bytes))
    })
}

fn read_baseline(marker: &Path, scope: &str) -> io::Result<Option<(Baseline, Vec<u8>)>> {
    let meta = fs::symlink_metadata(marker)?;
    if !meta.is_file() || meta.len() > 4 * 1024 * 1024 {
        return Ok(None);
    }
    let bytes = fs::read(marker)?;
    Ok(serde_json::from_slice::<Baseline>(&bytes)
        .ok()
        .filter(|b| b.scope == scope)
        .map(|b| (b, bytes)))
}

// Size and SHA-256 of the nine addons/libs entries in Windower/Lua 5a35aeffa01aa47ea2a7898a7015fccb586728a0
// (final live) that differ in e3db0bfad7b6fad2394eefd2555d16a2f41fd08a (stable).
// Diagnostic only. An exact match under a current stamp may be an intentional local pin.
const FINAL_LIVE_LIBRARIES: &[(&str, u64, &str)] = &[
    ("extdata.lua", 126034, "a9febc79ae7d7c675546b22f3073d51865534c0f279ecd43025c03e30649fe4c"),
    ("files.lua", 7023, "b03881ff334049fe2c33d4afdf1498b33b75a33ce33ec55da2a852737e6020f6"),
    ("packets.lua", 15273, "c8c5cf24c808e94671b13eef70e4b0168589eb863bc48a56fb482c6c5bbdebab"),
    ("packets/data.lua", 28468, "d99270509259111a425585d26ac7f92f402c94079ac3dc3c22a189dc0415c79b"),
    ("packets/fields.lua", 236307, "5c926521b08bcb93f28f177116a2d6090246cb38403206e09761ad135d8e3de1"),
    ("resources.lua", 6809, "fb09405922307e656bb7e59e233344ea27ea1edd22302837f4beeac4443efd16"),
    ("slips.lua", 33037, "33b6e83785ddeec79536d3e3657a56da3acc996440f81941d4592fe6feffaf63"),
    ("strings.lua", 41855, "ac533cf249157bdf08adce4ece6f2851ded862d8019b9cca86c53817812e6de2"),
    ("texts.lua", 21407, "e1fdcabc2b4e70b7752dec7a5b7a2e5629329cbef8bd93a3ed5b6f99803ca892"),
];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LibraryIssue {
    Missing(String),
    Legacy(&'static str),
}

/// Inspect only paths from the actual inventory, never names supplied by a marker.
pub(crate) fn windower_library_issue(dst: &Path) -> io::Result<Option<LibraryIssue>> {
    reject_if_symlink(dst)?;
    let marker = join_case_insensitive(dst, MARKER.as_ref());
    let stock = if marker.try_exists()? {
        let (baseline, _) = read_baseline(&marker, "windower:libs")?
            .ok_or_else(|| io::Error::other("Unrecognized library metadata"))?;
        Some(baseline)
    } else {
        None
    };
    let present = inventory(dst, &|_| true, false)?;
    if let Some(stock) = &stock
        && let Some(key) = stock.files.keys()
            .find(|key| !stock.retired.contains(*key) && !present.contains_key(*key))
    {
        return Ok(Some(LibraryIssue::Missing(key.clone())));
    }
    // No healthy library in the audited stable archive has its old length.
    for &(key, len, hash) in FINAL_LIVE_LIBRARIES {
        if let Some(path) = present.get(key)
            && stock.as_ref().is_none_or(|s| s.files.contains_key(key) && !s.retired.contains(key))
            && fs::symlink_metadata(path)?.len() == len
            && sha256_file_hex(path)? == hash
        {
            return Ok(Some(LibraryIssue::Legacy(key)));
        }
    }
    Ok(None)
}

/// Only files from our private staging directory may move. Never overwrite
/// a script that appeared while the catalog was being updated.
fn publish_staged(root: &Path, staged: &Path, target: &Path) -> io::Result<()> {
    reject_symlink_ancestors_in_root(root, target)?;
    reject_symlink_ancestors_in_root(root, staged)?;
    super::move_new_file(staged, target)
}

fn player_file(key: &str) -> bool {
    key.rsplit('/').next() == Some("settings.xml") || key.split('/').any(|seg| seg == "data")
}

fn inventory(
    root: &Path,
    include: &impl Fn(&Path) -> bool,
    defaults: bool,
) -> io::Result<BTreeMap<String, PathBuf>> {
    let mut out = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    reject_if_symlink(root)?;
    while let Some(dir) = dirs.pop() {
        let mut names = HashSet::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let rel = path.strip_prefix(root).expect("entry under root");
            let Some(name) = entry.file_name().to_str().map(str::to_lowercase) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid addon filename",
                ));
            };
            let ty = entry.file_type()?;
            if name.contains(['\\', ':'])
                || !names.insert(name)
                || (!ty.is_dir() && !ty.is_file())
                || rel.iter().count() > 64
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Unusable or ambiguous addon path: {}", path.display()),
                ));
            }
            let key = rel.to_string_lossy().replace('\\', "/").to_lowercase();
            if key == MARKER || (!defaults && player_file(&key)) {
                continue;
            }
            if ty.is_dir() {
                dirs.push(path);
            } else if include(rel) {
                out.insert(key, path);
            }
        }
    }
    Ok(out)
}

fn hashes(paths: &BTreeMap<String, PathBuf>) -> io::Result<Files> {
    paths
        .iter()
        .filter(|(key, _)| !player_file(key))
        .map(|(key, path)| Ok((key.clone(), sha256_file_hex(path)?)))
        .collect()
}

/// A verified previous version is considered on first migration. A Windower
/// rollback may also supply the pinned older archive alongside a valid marker.
/// A marker from a different provider, a local edit, or an unrecognized installation
/// protects the entire addon, including files that would otherwise be newly installed.
/// `include` receives file paths relative to the addon root.
pub(crate) fn protected_merge(
    src: &Path,
    dst: &Path,
    scope: &str,
    previous: Option<Previous<'_>>,
    include: impl Fn(&Path) -> bool,
) -> io::Result<MergeReport> {
    merge(src, dst, Package::Addon(scope), previous, include)
}

/// Shared libraries are independent files. An explicit install may supply missing
/// dependencies, while an automatic update respects deliberate removals.
pub(crate) fn merge_windower_libraries(
    src: &Path,
    dst: &Path,
    previous: Option<&Path>,
    install: bool,
) -> io::Result<MergeReport> {
    merge(
        src,
        dst,
        Package::Libraries { install },
        previous.map(Previous::Directory),
        |_| true,
    )
}

enum Package<'a> {
    Addon(&'a str),
    Libraries { install: bool },
}

fn merge(
    src: &Path,
    dst: &Path,
    package: Package<'_>,
    previous: Option<Previous<'_>>,
    include: impl Fn(&Path) -> bool,
) -> io::Result<MergeReport> {
    let scope = match package {
        Package::Addon(scope) => scope,
        Package::Libraries { .. } => "windower:libs",
    };
    let shared = matches!(package, Package::Libraries { .. });
    if let Some(parent) = dst.parent() {
        reject_if_symlink(parent)?;
        if case_conflict(parent)? {
            return Ok(MergeReport::preserved(dst.to_owned()));
        }
    }
    reject_if_symlink(dst)?;
    let existing = dst.try_exists()?;
    if (existing && !is_real_dir(dst)) || case_conflict(dst)? {
        return Ok(MergeReport::preserved(dst.to_owned()));
    }
    let incoming = inventory(src, &include, true)?;
    let mut next = hashes(&incoming)?;
    let marker = join_case_insensitive(dst, MARKER.as_ref());
    reject_if_symlink(&marker)?;
    let tracked = marker.try_exists()?;
    let mut marker_bytes = Vec::new();
    let mut previously_retired = BTreeSet::new();
    let mut rollback = Files::new();
    let old = if tracked {
        let Some((baseline, bytes)) = read_baseline(&marker, scope)? else {
            return Ok(MergeReport::preserved(marker));
        };
        // Beta 6 can restore final-live files and leave beta 7's marker in place.
        // Only independently verified stock at the same owned path can qualify.
        if scope.starts_with("windower:") && let Some(Previous::Directory(stock)) = previous {
            rollback = hashes(&inventory(stock, &include, false)?)?;
        }
        marker_bytes = bytes;
        previously_retired = baseline.retired;
        baseline.files
    } else {
        match previous {
            Some(Previous::Directory(stock)) => hashes(&inventory(stock, &include, false)?)?,
            Some(Previous::Verified(mut files)) => {
                files.retain(|key, _| !player_file(key));
                files
            }
            None => Files::new(),
        }
    };

    let current = if existing {
        inventory(dst, &include, false)?
    } else {
        BTreeMap::new()
    };
    // Never interpret paths from the marker as filesystem paths.
    let mut report = MergeReport::default();
    let mut verified = Files::new();
    for (key, path) in &current {
        if shared && !next.contains_key(key) {
            continue; // Unrelated player libraries are never added to the stock manifest.
        }
        if !next.contains_key(key) && !old.contains_key(key) {
            return Ok(MergeReport::preserved(path.clone()));
        }
        let hash = sha256_file_hex(path)?;
        let from_rollback = old.contains_key(key) && next.contains_key(key)
            && !previously_retired.contains(key) && rollback.get(key) == Some(&hash);
        if next.get(key) != Some(&hash)
            && ((old.get(key) != Some(&hash) && !from_rollback)
                || (next.contains_key(key) && fs::symlink_metadata(path)?.permissions().readonly()))
        {
            if !shared {
                return Ok(MergeReport::preserved(path.clone()));
            }
            report.preserved.get_or_insert_with(|| path.clone());
            // Keep the stock reference, never the player's edited hash.
            if let Some(stock) = old.get(key) {
                next.insert(key.clone(), stock.clone());
            }
            continue;
        }
        // Leave retired files in place, retaining their original ownership checks.
        next.entry(key.clone()).or_insert_with(|| hash.clone());
        verified.insert(key.clone(), hash);
    }

    // A player may have removed part of a package. Only a fresh install (including a
    // data-only directory) may populate missing files without a known previous version.
    let expected = if tracked || !old.is_empty() {
        &old
    } else {
        &next
    };
    if !shared
        && (tracked || !current.is_empty())
        && expected.keys().any(|key| !current.contains_key(key))
    {
        return Ok(MergeReport::preserved(dst.to_owned()));
    }

    // Resolve all paths before copying. In particular, never patch half an edited addon
    // or add a default to an existing data directory.
    let mut changes = Vec::new();
    'file: for (key, source) in &incoming {
        if let Some(target) = current.get(key) {
            if let Some(hash) = verified.get(key)
                && Some(hash) != next.get(key)
            {
                changes.push((key, source, target.clone()));
            }
            continue;
        }
        if matches!(package, Package::Libraries { install: false })
            && let Some(stock) = old.get(key)
        {
            report.incomplete.get_or_insert_with(|| dst.join(key));
            next.insert(key.clone(), stock.clone());
            continue;
        }
        let mut target = dst.to_owned();
        for name in source.strip_prefix(src).expect("source under addon").iter() {
            target = join_case_insensitive(&target, name);
            reject_if_symlink(&target)?;
            if target.try_exists()? {
                if name.eq_ignore_ascii_case("data") || name.eq_ignore_ascii_case("settings.xml") {
                    continue 'file;
                }
                if !is_real_dir(&target) {
                    return Ok(MergeReport::preserved(target));
                }
            }
        }
        if target.is_dir() {
            return Ok(MergeReport::preserved(target));
        }
        changes.push((key, source, target));
    }
    let mut retired = BTreeSet::new();
    if shared {
        // Keep deletions recognizable if upstream reintroduces a library later.
        for (key, stock) in &old {
            if !incoming.contains_key(key) {
                retired.insert(key.clone());
                next.insert(key.clone(), stock.clone());
            }
        }
    }
    if incoming.is_empty()
        || (changes.is_empty() && tracked && next == old && previously_retired == retired)
    {
        return Ok(report);
    }

    // A read-only baseline cannot record an update. Leave the package intact.
    if tracked && fs::symlink_metadata(&marker)?.permissions().readonly() {
        return Ok(MergeReport::preserved(marker));
    }

    fs::create_dir_all(dst)?;
    reject_if_symlink(dst)?;
    // Unique staging avoids collisions with player files, including .part names.
    let stage = ScratchDir::new_in(dst, ".crystal-addon")?;
    for (index, (key, source, target)) in changes.iter().enumerate() {
        create_dirs_confined(dst, target.parent().expect("addon file parent"))?;
        let temp = stage.path().join(index.to_string());
        fs::copy(source, &temp)?;
        if let Some(expected) = verified.get(*key) {
            replace_verified(dst, &temp, target, || {
                Ok(sha256_file_hex(target)? == *expected)
            })?;
        } else {
            publish_staged(dst, &temp, target)?;
        }
    }
    report.copied = changes.len();
    // A failed legacy lookup must remain retryable. An explicit install can still
    // publish absent files exclusively without taking ownership of the existing set.
    if shared && !tracked && old.is_empty() {
        return Ok(report);
    }
    reject_if_symlink(&marker)?;
    let baseline = Baseline {
        scope: scope.to_owned(),
        files: next,
        retired,
    };
    let bytes = serde_json::to_vec(&baseline)?;
    let temp = stage.path().join("metadata");
    write_private_atomic(&temp, &bytes)?;
    if tracked {
        replace_verified(dst, &temp, &marker, || {
            Ok(fs::read(&marker)? == marker_bytes)
        })?;
    } else {
        publish_staged(dst, &temp, &marker)?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TestDir;

    fn put(root: &Path, file: &str, bytes: &str) {
        let p = root.join(file);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, bytes).unwrap();
    }

    #[test]
    fn stock_updates_whole_addon_while_preserving_player_data_and_case() {
        let tmp = TestDir::new("addon-stock");
        let (src, dst) = (tmp.join("src"), tmp.join("dst"));
        put(&src, "Addon.lua", "stock1");
        put(&src, "Data/default.txt", "example");
        put(&src, "dir/settings.xml", "defaults");
        put(&dst, "ADDON.LUA", "stock1");
        put(&dst, "data/player.txt", "keep");
        put(&dst, "Dir/Settings.XML", "player");
        let merge = || protected_merge(&src, &dst, "test", None, |_| true).unwrap();
        assert_eq!(merge().copied, 0);
        assert!(marker_present(&dst));
        put(&src, "Addon.lua", "stock2");
        put(&src, "dir/helper.lua", "new");
        assert_eq!(merge().copied, 2);
        assert_eq!(fs::read(dst.join("ADDON.LUA")).unwrap(), b"stock2");
        assert_eq!(fs::read(dst.join("Dir/helper.lua")).unwrap(), b"new");
        assert_eq!(fs::read(dst.join("Dir/Settings.XML")).unwrap(), b"player");
        assert_eq!(fs::read(dst.join("data/player.txt")).unwrap(), b"keep");
        assert!(!dst.join("data/default.txt").exists());
        assert_eq!(merge().copied, 0);
    }

    #[test]
    fn nested_edit_or_deleted_file_blocks_whole_update_and_leaves_previous_marker_intact() {
        let tmp = TestDir::new("addon-edited");
        let (src, dst) = (tmp.join("src"), tmp.join("dst"));
        put(&src, "lib/side.xml", "old");
        put(&src, "main.lua", "old");
        put(&src, "data/settings.xml", "defaults");
        let merge = || protected_merge(&src, &dst, "test", None, |_| true).unwrap();
        assert_eq!(merge().copied, 3);
        let marker = fs::read(dst.join(MARKER)).unwrap();
        put(&dst, "lib/side.xml", "hand edited");
        put(&src, "a-new-file.lua", "new");
        put(&src, "main.lua", "new");
        let report = merge();
        assert_eq!(report.preserved, Some(dst.join("lib/side.xml")));
        assert_eq!(report.copied, 0);
        assert_eq!(fs::read(dst.join("lib/side.xml")).unwrap(), b"hand edited");
        fs::remove_file(dst.join("lib/side.xml")).unwrap();
        assert!(merge().preserved.is_some());
        assert!(!dst.join("a-new-file.lua").exists());
        assert_eq!(fs::read(dst.join("main.lua")).unwrap(), b"old");
        assert_eq!(fs::read(dst.join(MARKER)).unwrap(), marker);
        put(&dst, "lib/side.xml", "old");
        assert_eq!(merge().copied, 2);
    }

    #[test]
    fn conflicting_owner_corrupt_marker_and_unknown_custom_tree_are_preserved() {
        let tmp = TestDir::new("addon-conflicts");
        let (src, dst) = (tmp.join("src"), tmp.join("dst"));
        put(&src, "official.lua", "stock");
        put(&dst, "personal.lua", "custom");
        let merge = |scope| protected_merge(&src, &dst, scope, None, |_| true).unwrap();
        assert!(merge("official").preserved.is_some());
        assert!(!dst.join("official.lua").exists());
        assert!(!marker_present(&dst));
        fs::remove_file(dst.join("personal.lua")).unwrap();
        put(&dst, "data/player.txt", "user");
        assert_eq!(merge("github").copied, 1);
        put(&src, "official.lua", "new");
        assert!(merge("official").preserved.is_some());
        put(&dst, MARKER, "user file");
        assert!(merge("github").preserved.is_some());
        assert_eq!(fs::read(dst.join(MARKER)).unwrap(), b"user file");
        assert_eq!(fs::read(dst.join("official.lua")).unwrap(), b"stock");
        assert_eq!(fs::read(dst.join("data/player.txt")).unwrap(), b"user");
    }

    #[test]
    fn a_file_appearing_after_preflight_wins_even_with_different_case() {
        let tmp = TestDir::new("addon-concurrent");
        put(&tmp, "staged", "stock");
        put(&tmp, "Extra.lua", "user-created");
        for name in ["extra.lua", "Extra.lua"] {
            let err = publish_staged(&tmp, &tmp.join("staged"), &tmp.join(name)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        }
        assert_eq!(fs::read(tmp.join("Extra.lua")).unwrap(), b"user-created");
    }

    #[test]
    fn a_late_edit_or_removal_invalidates_a_staged_replacement() {
        let tmp = TestDir::new("addon-late-edit");
        let staged = tmp.join("staged");
        put(&tmp, "staged", "stock");
        for name in ["addon.lua", MARKER] {
            let file = tmp.join(name);
            put(&tmp, name, "saved by player");
            let replace =
                || replace_verified(&tmp, &staged, &file, || Ok(fs::read(&file)? == b"old"));
            assert!(replace().is_err());
            assert_eq!(fs::read(&file).unwrap(), b"saved by player");
            fs::remove_file(&file).unwrap();
            assert!(replace().is_err());
            assert!(!file.exists());
            assert_eq!(fs::read(&staged).unwrap(), b"stock");
        }
    }

    #[test]
    fn read_only_script_keeps_the_whole_addon_intact() {
        let tmp = TestDir::new("addon-locked");
        let (src, dst) = (tmp.join("src"), tmp.join("dst"));
        put(&src, "main.lua", "old");
        let merge = || protected_merge(&src, &dst, "test", None, |_| true).unwrap();
        assert_eq!(merge().copied, 1);
        let script = dst.join("main.lua");
        let original = fs::metadata(&script).unwrap().permissions();
        let mut locked = original.clone();
        locked.set_readonly(true);
        fs::set_permissions(&script, locked).unwrap();
        put(&src, "main.lua", "update");
        put(&src, "extra.lua", "new");
        assert_eq!(merge().preserved.as_ref(), Some(&script));
        assert!(!dst.join("extra.lua").exists());
        assert!(fs::metadata(&script).unwrap().permissions().readonly());
        assert_eq!(fs::read(&script).unwrap(), b"old");
        // A retired script is kept, so its read-only flag no longer blocks an update.
        fs::remove_file(src.join("main.lua")).unwrap();
        assert_eq!(merge().copied, 1);
        assert_eq!(fs::read(&script).unwrap(), b"old");
        assert!(fs::metadata(&script).unwrap().permissions().readonly());
        fs::set_permissions(&script, original).unwrap();
        put(&src, "main.lua", "update");
        assert_eq!(merge().copied, 1);
        assert_eq!(fs::read(&script).unwrap(), b"update");
    }

    #[test]
    fn read_only_marker_prevents_partial_script_and_library_updates() {
        let tmp = TestDir::new("addon-marker-locked");
        let src = tmp.join("src");
        for shared in [false, true] {
            let dst = tmp.join(if shared { "libs" } else { "addon" });
            let scope = if shared { "windower:libs" } else { "test" };
            let merge = || {
                // Windower uses the regular install path until it has a baseline.
                if shared && marker_present(&dst) {
                    merge_windower_libraries(&src, &dst, None, true)
                } else {
                    protected_merge(&src, &dst, scope, None, |_| true)
                }
                .unwrap()
            };
            put(&src, "main.lua", "old");
            assert_eq!(merge().copied, 1);
            let marker = dst.join(MARKER);
            let original = fs::metadata(&marker).unwrap().permissions();
            let mut locked = original.clone();
            locked.set_readonly(true);
            fs::set_permissions(&marker, locked).unwrap();
            put(&src, "main.lua", "new");
            assert_eq!(merge().preserved.as_ref(), Some(&marker));
            assert_eq!(fs::read(dst.join("main.lua")).unwrap(), b"old");
            assert!(fs::metadata(&marker).unwrap().permissions().readonly());
            fs::set_permissions(&marker, original).unwrap();
            assert_eq!(merge().copied, 1);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_save_during_a_windows_sharing_violation_wins() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        let tmp = TestDir::new("addon-windows-retry");
        for name in ["addon.lua", MARKER] {
            put(&tmp, "staged", "new");
            put(&tmp, name, "old");
            let file = tmp.join(name);
            // An editor holds the file without FILE_SHARE_DELETE on the first rename.
            let mut editor = Some(
                fs::OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .open(&file)
                    .unwrap(),
            );
            let mut checks = 0;
            let result = replace_verified(&tmp, &tmp.join("staged"), &file, || {
                checks += 1;
                if checks == 2 {
                    drop(editor.take());
                    fs::write(&file, b"player edit")?;
                }
                Ok(fs::read(&file)? == b"old")
            });
            assert!(result.is_err());
            assert_eq!(checks, 2);
            assert_eq!(fs::read(&file).unwrap(), b"player edit");
        }
    }

    #[cfg(unix)]
    #[test]
    fn case_conflicts_above_the_addon_prevent_shadow_installations() {
        let tmp = TestDir::new("addon-root-case");
        let (src, dst) = (tmp.join("src"), tmp.join("addons/Sample"));
        put(&src, "Sample.lua", "stock");
        fs::create_dir_all(&dst).unwrap();
        put(&tmp, "Addons/Sample/Sample.lua", "user");
        let merge = || protected_merge(&src, &dst, "test", None, |_| true).unwrap();
        assert_eq!(merge().preserved, Some(dst.clone()));
        fs::rename(tmp.join("Addons"), tmp.join("backup")).unwrap();
        put(&tmp, "addons/SAMPLE/Sample.lua", "another user");
        assert_eq!(merge().preserved, Some(dst.clone()));
        assert!(!dst.join("Sample.lua").exists());
        assert!(!marker_present(&dst));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_ambiguous_case_never_redirect_a_copy() {
        use std::os::unix::fs::symlink;
        let tmp = TestDir::new("addon-symlinks");
        let (src, dst) = (tmp.join("src"), tmp.join("dst"));
        put(&src, "nested/file.lua", "stock");
        put(&tmp, "outside/file.lua", "personal");
        fs::create_dir(&dst).unwrap();
        let merge = || protected_merge(&src, &dst, "test", None, |_| true);
        symlink(tmp.join("outside"), dst.join("nested")).unwrap();
        assert!(merge().is_err());
        fs::remove_file(dst.join("nested")).unwrap();
        symlink(tmp.join("outside/file.lua"), dst.join(MARKER)).unwrap();
        assert!(merge().is_err());
        fs::remove_file(dst.join(MARKER)).unwrap();
        put(&src, "NESTED/other.lua", "conflict");
        assert!(merge().is_err());
        assert_eq!(fs::read(tmp.join("outside/file.lua")).unwrap(), b"personal");
        assert!(!marker_present(&dst));
    }
}
