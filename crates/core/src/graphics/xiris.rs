//! Managed `XIris` (DirectX 12 path-tracing wrapper) release discovery, staging,
//! Linux/Proton D3D12 shim synchronization, and Windower 4 / Ashita v4 addon sync.

use crate::http::{fetch_https, RequestOpts};
use crate::util::{is_real_dir, is_real_file, join_case_insensitive, reject_if_symlink};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

pub const XIRIS_OFFICIAL_URL: &str = "https://github.com/KraturLabs/XIris";
pub const XIRIS_RELEASES_URL: &str = "https://github.com/KraturLabs/XIris/releases/latest";

const XIRIS_API_LATEST_URL: &str =
    "https://api.github.com/repos/KraturLabs/XIris/releases/latest";
const XIRIS_ALLOWED_DOWNLOAD_PREFIX: &str =
    "https://github.com/KraturLabs/XIris/releases/download/";
const XIRIS_ALLOWED_HTML_PREFIX: &str = "https://github.com/KraturLabs/XIris/";
const XIRIS_FALLBACK_TAG: &str = "v1.0.21";
const XIRIS_FALLBACK_ASSET: &str = "XIris-1.0.21.zip";
const XIRIS_FALLBACK_URL: &str =
    "https://github.com/KraturLabs/XIris/releases/download/v1.0.21/XIris-1.0.21.zip";
const XIRIS_FALLBACK_SHA256: &str =
    "897cfb0b9121150659a3ed78e160222b43eecea6a041be2a20c66fa5cb63b6e4";
const XIRIS_FALLBACK_BYTES: u64 = 121_411_570;
const MAX_XIRIS_RELEASE_JSON_BYTES: u64 = 512 * 1024;
pub(super) const MAX_XIRIS_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;


#[cfg(not(target_os = "windows"))]
pub(super) const XIRIS_LINUX_D3D12_SHIM64: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/xiris_d3d12_shim64.dll"));

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct XIrisReleaseInfo {
    /// GitHub release tag (e.g. `"v1.0.3"`).
    pub tag: String,
    /// Official release zip asset filename (e.g. `"XIris-1.0.3.zip"`).
    pub asset_name: String,
    /// Verified `https://github.com/KraturLabs/XIris/releases/download/...` URL.
    pub download_url: String,
    /// Expected zip byte length from GitHub Releases metadata.
    pub size: u64,
    /// Official GitHub SHA-256 hex digest when published on the release asset.
    pub sha256: Option<String>,
    /// GitHub release notes page URL.
    pub html_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum XIrisUpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        version: String,
    },
    Available(XIrisReleaseInfo),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XIrisInstallOutcome {
    pub dir: PathBuf,
    pub version: String,
    pub refreshed_addons: Vec<&'static str>,
    pub addon_warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct XIrisAddonStatus {
    pub windower_installed: bool,
    pub ashita_installed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct XIrisManifest {
    pub(super) version: String,
    pub(super) asset_name: String,
    #[serde(default)]
    pub(super) sha256: Option<String>,
    #[serde(default)]
    pub(super) files: Vec<String>,
    /// Only templates matching their installed digest may be refreshed or pruned.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) addon_sha256: BTreeMap<String, String>,
    /// Only confirmed copies of Crystal's Linux shims and legacy helper files.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) linux_sha256: BTreeMap<String, String>,
}

pub(super) fn is_xiris_template(lower: &str) -> bool {
    lower.starts_with("addons/xiris/") || lower.starts_with("windower/xiris/")
}

/// Verified fingerprints from the beta 6 fallback XIris-1.0.14.zip.
/// Older manifests recorded paths but no individual addon digests.
pub(super) fn xiris_legacy_template_hash(lower: &str) -> Option<&'static str> {
    match lower {
        "addons/xiris/xiris.lua" => Some("929bf7c048a46b11cfecd76594991945c0893f0fd3aeb44779d3b2f5c192bc2e"),
        "windower/xiris/xiris.lua" => Some("9881dd2b16571807f222fefa7cf80925618f3361e6eaebd449b10ea67de4e3a9"),
        _ => None,
    }
}

/// A copied release tag or a matching local file is not proof of a stock template.
/// Recognize both the previous fallback and the current v1.0.21 download.
pub(super) fn known_xiris_template(lower: &str, digest: &str) -> bool {
    xiris_legacy_template_hash(lower) == Some(digest)
        || matches!((lower, digest),
            ("addons/xiris/xiris.lua", "44165a5109cf00727932620d04c27282e64fb32658da36499309d5796ea741a9")
            | ("windower/xiris/xiris.lua", "4617ec9d739469e6f12ea9377de042b29b37118ca7750bdd5585685be37eb8ab"))
}

pub(super) fn template_matches(
    manifest: Option<&XIrisManifest>,
    lower: &str,
    digest: &str,
) -> bool {
    if let Some(manifest) = manifest
        && let Some(installed) = manifest.addon_sha256.get(lower)
    {
        return installed == digest && (manifest.sha256.is_some() || known_xiris_template(lower, digest));
    }
    known_xiris_template(lower, digest)
}

pub(super) fn xiris_addon_template_valid(dir: &Path, rel: &str) -> bool {
    let file = dir.join(rel);
    if !is_real_file(&file) {
        return false;
    }
    let Ok(digest) = crate::util::sha256_file_hex(&file) else {
        return false;
    };
    let lower = rel.to_ascii_lowercase();
    let path = dir.join("xiris-manifest.json");
    if !is_real_file(&path) {
        return fs::symlink_metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            && known_xiris_template(&lower, &digest);
    }
    let Some(manifest) = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<XIrisManifest>(&bytes).ok())
    else {
        return false;
    };
    manifest.files.iter().any(|name| name.eq_ignore_ascii_case(rel))
        && template_matches(Some(&manifest), &lower, &digest)
}

/// Stable isolated directory holding managed `XIris` binaries beside a synchronized `pol.exe`.
pub fn xiris_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("graphics").join("xiris")
}

/// Walk `segments` below `root` case-insensitively, requiring every directory hop to be a real
/// non-symlink directory (`is_real_dir`). Returns `(full_disk_path, relative_path_with_disk_names)`.
pub(super) fn resolve_real_subdir_ci(root: &Path, segments: &[&str]) -> Option<(PathBuf, PathBuf)> {
    if !is_real_dir(root) {
        return None;
    }
    let mut cur = root.to_path_buf();
    let mut rel = PathBuf::new();
    for &seg in segments {
        let next = join_case_insensitive(&cur, OsStr::new(seg));
        if !is_real_dir(&next) {
            return None;
        }
        let disk_name = next.file_name()?;
        rel.push(disk_name);
        cur = next;
    }
    Some((cur, rel))
}

/// Locate `xiris-helper.exe` in either the `v1.0.9+` nested `xiris/` layout or the legacy flat layout,
/// verifying every intermediate directory and the helper file itself are real non-symlinks.
pub(super) fn find_xiris_helper(root: &Path) -> Option<PathBuf> {
    if let Some((xiris_sub, _)) = resolve_real_subdir_ci(root, &["xiris"]) {
        let nested = join_case_insensitive(&xiris_sub, OsStr::new("xiris-helper.exe"));
        if is_real_file(&nested) {
            return Some(nested);
        }
    }
    let flat = join_case_insensitive(root, OsStr::new("xiris-helper.exe"));
    is_real_file(&flat).then_some(flat)
}

/// Returns `true` when core `XIris` runtime binaries (`d3d8.dll` and `xiris-helper.exe` or
/// `xiris/xiris-helper.exe`) are present as real non-symlink files inside `dir`. `pol.exe` is
/// synced on demand at launch so users who manually extract `XIris` into Crystal's managed folder
/// are recognized immediately.
pub fn xiris_installed(dir: &Path) -> bool {
    is_real_dir(dir)
        && is_real_file(&join_case_insensitive(dir, OsStr::new("d3d8.dll")))
        && find_xiris_helper(dir).is_some()
}

/// Resolve a user-supplied or discovered directory to the root folder holding `d3d8.dll` and
/// `xiris-helper.exe` (handling users who pick the nested `xiris/` subfolder directly).
pub fn resolve_manual_xiris_root(dir: &Path) -> Option<PathBuf> {
    if xiris_installed(dir) {
        return Some(dir.to_path_buf());
    }
    if dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("xiris"))
        && let Some(parent) = dir.parent()
        && xiris_installed(parent)
    {
        return Some(parent.to_path_buf());
    }
    None
}

pub(super) fn paths_refer_to_same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Probe candidate directories (e.g. `PlayOnlineViewer`, `FINAL FANTASY XI`, launcher directory)
/// for an existing manual `XIris` installation outside Crystal's managed `xiris_dir`.
pub fn detect_manual_xiris_dir(data_dir: &Path, candidates: &[PathBuf]) -> Option<PathBuf> {
    let managed = xiris_dir(data_dir);
    for cand in candidates {
        if cand.as_os_str().is_empty() || !cand.is_dir() {
            continue;
        }
        let Some(root) = resolve_manual_xiris_root(cand) else {
            continue;
        };
        if !paths_refer_to_same_dir(&root, &managed) {
            return Some(root);
        }
    }
    None
}

/// Return the installed `XIris` version tag recorded in `xiris-manifest.json` (e.g. `"v1.0.3"`).
pub fn xiris_installed_version(data_dir: &Path) -> Option<String> {
    let dir = xiris_dir(data_dir);
    if !xiris_installed(&dir) {
        return None;
    }
    let raw = fs::read_to_string(dir.join("xiris-manifest.json")).ok()?;
    let manifest: XIrisManifest = serde_json::from_str(&raw).ok()?;
    let ver = manifest.version.trim();
    (!ver.is_empty()).then(|| ver.to_string())
}

/// Known-good fallback release metadata used only if the GitHub Releases API is unreachable
/// or rate-limited during a fresh first-time install.
pub fn xiris_fallback_release() -> XIrisReleaseInfo {
    XIrisReleaseInfo {
        tag: XIRIS_FALLBACK_TAG.into(),
        asset_name: XIRIS_FALLBACK_ASSET.into(),
        download_url: XIRIS_FALLBACK_URL.into(),
        size: XIRIS_FALLBACK_BYTES,
        sha256: Some(XIRIS_FALLBACK_SHA256.into()),
        html_url: format!("{XIRIS_ALLOWED_HTML_PREFIX}releases/tag/{XIRIS_FALLBACK_TAG}"),
    }
}

fn is_clean_https_url_under_prefix(url: &str, prefix: &str) -> bool {
    if !url.starts_with(prefix) {
        return false;
    }
    if url
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\\' | '?' | '#' | '@'))
    {
        return false;
    }
    let tail = &url[prefix.len()..];
    !tail.is_empty() && !tail.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
}

fn is_single_safe_zip_asset_name(name: &str) -> bool {
    if name.is_empty()
        || name.contains(['/', '\\', '\0', ':'])
        || name.chars().any(|c| c.is_control())
        || !name.to_ascii_lowercase().ends_with(".zip")
    {
        return false;
    }
    let p = Path::new(name);
    p.components().count() == 1 && is_safe_relative_path(p)
}

pub(super) fn validate_xiris_release(info: &XIrisReleaseInfo) -> io::Result<()> {
    let tag = info.tag.trim();
    if tag.is_empty()
        || tag == "."
        || tag == ".."
        || tag.contains(['/', '\\', '\0'])
        || tag.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "XIris release metadata carries an invalid or missing version tag.",
        ));
    }
    if !is_single_safe_zip_asset_name(&info.asset_name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "XIris release metadata carries an unsafe asset filename.",
        ));
    }
    if !is_clean_https_url_under_prefix(&info.download_url, XIRIS_ALLOWED_DOWNLOAD_PREFIX) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Refusing XIris download URL outside github.com/KraturLabs/XIris.",
        ));
    }
    if !is_clean_https_url_under_prefix(&info.html_url, XIRIS_ALLOWED_HTML_PREFIX) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Refusing XIris release notes URL outside github.com/KraturLabs/XIris.",
        ));
    }
    if info.size == 0 || info.size > MAX_XIRIS_ARCHIVE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Unexpected XIris archive size ({} bytes).", info.size),
        ));
    }
    match info.sha256.as_deref() {
        Some(hex) if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) => Ok(()),
        Some(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "XIris release metadata contains a malformed SHA-256 digest.",
        )),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "XIris release metadata is missing a required SHA-256 digest.",
        )),
    }
}

/// Parse GitHub's `/repos/KraturLabs/XIris/releases/latest` JSON payload into validated release info.
pub fn parse_xiris_release_json(body: &str) -> io::Result<XIrisReleaseInfo> {
    let root: serde_json::Value = serde_json::from_str(body).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid GitHub release JSON for XIris: {e}"),
        )
    })?;
    let tag = root
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "XIris latest release JSON is missing tag_name.",
            )
        })?
        .to_string();
    let html_url = root
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|u| is_clean_https_url_under_prefix(u, XIRIS_ALLOWED_HTML_PREFIX))
        .unwrap_or(XIRIS_RELEASES_URL)
        .to_string();
    let assets = root
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "XIris latest release JSON is missing assets.",
            )
        })?;

    for asset in assets {
        let Some(name) = asset.get("name").and_then(|v| v.as_str()).map(str::trim) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !lower.starts_with("xiris-") || !lower.ends_with(".zip") || lower.contains("vr") {
            continue;
        }
        let Some(download_url) = asset
            .get("browser_download_url")
            .and_then(|v| v.as_str())
            .map(str::trim)
        else {
            continue;
        };
        let size = asset
            .get("size")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let sha256 = match asset.get("digest").and_then(|v| v.as_str()).map(str::trim) {
            Some(raw) if !raw.is_empty() => {
                let hex = raw
                    .strip_prefix("sha256:")
                    .or_else(|| raw.strip_prefix("SHA256:"))
                    .unwrap_or(raw)
                    .trim();
                if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    Some(hex.to_ascii_lowercase())
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "XIris release asset carries a malformed digest.",
                    ));
                }
            }
            _ => None,
        };
        let info = XIrisReleaseInfo {
            tag,
            asset_name: name.to_string(),
            download_url: download_url.to_string(),
            size,
            sha256,
            html_url,
        };
        validate_xiris_release(&info)?;
        return Ok(info);
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "No official XIris-*.zip release asset found on GitHub.",
    ))
}

fn parse_dotted_version(tag: &str) -> Option<(Vec<u64>, Option<String>)> {
    let trimmed = tag.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        return None;
    }
    let (core, pre) = match trimmed.split_once('-') {
        Some((c, p)) => (c, Some(p.to_ascii_lowercase())),
        None => (trimmed, None),
    };
    let mut parts = Vec::new();
    for seg in core.split('.') {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(seg.parse::<u64>().ok()?);
    }
    (!parts.is_empty()).then_some((parts, pre))
}

/// Returns `true` when `latest_tag` is strictly newer than `installed_tag`.
pub fn is_xiris_release_newer(installed_tag: &str, latest_tag: &str) -> bool {
    let inst = installed_tag.trim();
    let lat = latest_tag.trim();
    if inst.eq_ignore_ascii_case(lat) {
        return false;
    }
    match (parse_dotted_version(inst), parse_dotted_version(lat)) {
        (Some((a_nums, a_pre)), Some((b_nums, b_pre))) => {
            let max_len = a_nums.len().max(b_nums.len());
            for i in 0..max_len {
                let a = a_nums.get(i).copied().unwrap_or(0);
                let b = b_nums.get(i).copied().unwrap_or(0);
                if b != a {
                    return b > a;
                }
            }
            match (a_pre, b_pre) {
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some(ap), Some(bp)) => bp > ap,
                (None, None) => false,
            }
        }
        _ => true,
    }
}

/// Query GitHub Releases (`KraturLabs/XIris`) for the latest official release metadata.
pub fn fetch_latest_xiris_release() -> io::Result<XIrisReleaseInfo> {
    let opts = RequestOpts {
        connect_timeout_secs: 10,
        max_time_secs: 20,
        max_bytes: MAX_XIRIS_RELEASE_JSON_BYTES,
        headers: &[
            "Accept: application/vnd.github+json",
            "User-Agent: Crystal-Launcher",
        ],
        ..RequestOpts::default()
    };
    let resp = fetch_https(XIRIS_API_LATEST_URL, &opts, None, None).map_err(|e| {
        if matches!(e, crate::http::HttpError::MissingCurl) {
            io::Error::new(
                io::ErrorKind::NotFound,
                "System curl is required to check XIris releases.",
            )
        } else if matches!(e, crate::http::HttpError::TooLarge(_)) {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "GitHub release metadata exceeded size limit.",
            )
        } else {
            io::Error::other(format!("GitHub API request failed: {e}"))
        }
    })?;
    let text = String::from_utf8(resp.body).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Non-UTF-8 GitHub response: {e}"),
        )
    })?;
    parse_xiris_release_json(&text)
}

pub(super) fn find_xiris_unpacked_root(unpacked: &Path) -> Option<PathBuf> {
    if xiris_installed(unpacked) {
        return Some(unpacked.to_path_buf());
    }
    for entry in fs::read_dir(unpacked).ok()?.flatten() {
        let path = entry.path();
        if is_real_dir(&path) && xiris_installed(&path) {
            return Some(path);
        }
    }
    None
}

/// Collect regular non-symlink files from the root and the known `XIris` subdirectories only
/// (verifying every intermediate directory is a real non-symlink directory and matching
/// case-insensitively on Linux), avoiding deep recursion into unrelated game folders.
pub(super) fn collect_xiris_candidate_files(root: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    const SUBDIRS: &[&[&str]] = &[
        &[],
        &["xiris"],
        &["xiris", "lang"],
        &["xiris", "cache"],
        &["addons", "xiris"],
        &["windower", "xiris"],
        &["licenses"],
        &["shaders"],
    ];
    for segments in SUBDIRS {
        let (dir, rel_prefix) = if segments.is_empty() {
            if !is_real_dir(root) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("Cannot read XIris directory '{}'", root.display()),
                ));
            }
            (root.to_path_buf(), PathBuf::new())
        } else {
            let Some(found) = resolve_real_subdir_ci(root, segments) else {
                continue;
            };
            found
        };
        let Ok(entries) = fs::read_dir(&dir) else {
            if segments.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("Cannot read XIris directory '{}'", dir.display()),
                ));
            }
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_real_file(&path) {
                continue;
            }
            let rel = if rel_prefix.as_os_str().is_empty() {
                PathBuf::from(entry.file_name())
            } else {
                rel_prefix.join(entry.file_name())
            };
            out.push(rel);
        }
    }
    Ok(())
}

pub(super) fn is_safe_relative_path(rel: &Path) -> bool {
    let mut saw_normal = false;
    for comp in rel.components() {
        match comp {
            Component::Normal(_) => saw_normal = true,
            _ => return false,
        }
    }
    saw_normal
}

pub(super) fn normalize_manifest_rel(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn is_allowed_xiris_helper_binary(file_part: &str) -> bool {
    matches!(
        file_part,
        "xiris-helper.exe" | "dxcompiler.dll" | "dxil.dll"
    ) || (file_part.starts_with("amd_fidelityfx_") && file_part.ends_with("_dx12.dll"))
        || (file_part.starts_with("nvngx_dlss") && file_part.ends_with(".dll"))
}

/// Strict allowlist for files extracted from an `XIris-*.zip` archive into `<data_dir>/graphics/xiris`,
/// preventing arbitrary sidecar DLL search-order hijacking (`version.dll`, `winmm.dll`, `dxgi.dll`,
/// `d3d12.dll`, `polcore.dll`, `.bat`/`.cmd`/`.ps1`, etc.) even if an upstream release asset were poisoned.
pub(super) fn is_allowed_xiris_staged_file(norm_rel: &str) -> bool {
    let lower = norm_rel.to_ascii_lowercase();
    if let Some((dir_part, file_part)) = lower.rsplit_once('/') {
        if file_part.is_empty() || file_part.starts_with('.') {
            return false;
        }
        match dir_part {
            "xiris" => is_allowed_xiris_helper_binary(file_part)
                || file_part == "material-labels.bin"
                || (file_part.starts_with("material-labels-") && file_part.ends_with(".bin")),
            "xiris/cache" => file_part == "shader-cache.bin",
            "xiris/lang" => file_part.ends_with(".txt"),
            "addons/xiris" | "windower/xiris" => {
                file_part.ends_with(".lua")
                    || file_part.ends_with(".txt")
                    || file_part.ends_with(".md")
                    || file_part.ends_with(".xml")
            }
            "licenses" => file_part.ends_with(".md") || file_part.ends_with(".txt"),
            "shaders" => {
                file_part.ends_with(".cso")
                    || file_part.ends_with(".dxil")
                    || file_part.ends_with(".hlsl")
                    || file_part.ends_with(".hlsli")
            }
            _ => false,
        }
    } else {
        is_allowed_xiris_helper_binary(&lower)
            || matches!(
                lower.as_str(),
                "d3d8.dll"
                    | "shader-cache.bin"
                    | "material-labels.bin"
                    | "readme.md"
                    | "readme.txt"
                    | "changelog.md"
                    | "credits.md"
                    | "license"
                    | "license.md"
                    | "license.txt"
                    | "notice"
                    | "notice.md"
                    | "notice.txt"
            )
            || (lower.starts_with("material-labels-") && lower.ends_with(".bin"))
    }
}

/// Synchronize Crystal's explicit foreground FPS cap (`[native] fps_limit`) into
/// `<xiris_dir>/xiris.ini`.
///
/// - Only writes a numeric value when Crystal has an explicit cap (`Some(n)` with `n > 0`).
/// - Never clobbers user-configured `xiris.ini` values (including `fps_background`) when Crystal's
///   foreground cap is `None` (`Off`). Per-box Eco / 0-GPU / Ghost modes run natively per host.
/// - Preserves all other INI sections, keys, comments, and line endings; writes atomically.
/// - Returns `Ok(true)` if `xiris.ini` was created or modified, `Ok(false)` if untouched.
pub fn sync_xiris_fps_limits(xiris_dir: &Path, fg_cap: Option<u16>) -> Result<bool, String> {
    let Some(fg) = fg_cap.filter(|&v| v > 0) else {
        return Ok(false);
    };
    if !is_real_dir(xiris_dir) {
        return Err("XIris folder was not found.".into());
    }
    let ini_path = join_case_insensitive(xiris_dir, OsStr::new("xiris.ini"));
    reject_if_symlink(&ini_path)
        .map_err(|_| "Refused symbolic link for xiris.ini.".to_string())?;

    let existing = if is_real_file(&ini_path) {
        Some(
            super::read_text_ini(&ini_path)
                .map_err(|e| format!("Read xiris.ini failed: {e}"))?,
        )
    } else {
        None
    };

    let raw = existing.as_deref().unwrap_or("");
    let has_bom = raw.starts_with('\u{FEFF}');
    let body = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let nl = if body.contains("\r\n") {
        "\r\n"
    } else if body.contains('\n') {
        "\n"
    } else if cfg!(windows) {
        "\r\n"
    } else {
        "\n"
    };

    let mut lines: Vec<String> = if body.is_empty() {
        Vec::new()
    } else {
        body.split_inclusive('\n').map(str::to_string).collect()
    };

    let mut section = String::new();
    let mut saw_native = false;
    let mut native_end_idx = lines.len();
    let mut updated_fg = false;

    for (idx, line) in lines.iter_mut().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with([';', '#']) {
            continue;
        }
        if let Some(sec) = trimmed
            .strip_prefix('[')
            .and_then(|s| s.split_once(']'))
            .map(|(n, _)| n.trim())
        {
            if section.eq_ignore_ascii_case("native") && native_end_idx == usize::MAX {
                native_end_idx = idx;
            }
            section = sec.to_string();
            if section.eq_ignore_ascii_case("native") {
                saw_native = true;
                native_end_idx = usize::MAX;
            }
            continue;
        }
        if !section.eq_ignore_ascii_case("native") {
            continue;
        }
        let Some((head, rest)) = line.split_once('=') else {
            continue;
        };
        let key = head.trim();
        let replacement = if key.eq_ignore_ascii_case("fps_limit") {
            updated_fg = true;
            Some(fg.to_string())
        } else {
            None
        };
        if let Some(val) = replacement {
            let eol = if rest.ends_with("\r\n") {
                "\r\n"
            } else if rest.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let rest_body = &rest[..rest.len() - eol.len()];
            let pad_len = rest_body.len() - rest_body.trim_start().len();
            let pad = &rest_body[..pad_len];
            let comment = rest_body[pad_len..]
                .find([';', '#'])
                .map(|c| {
                    let prefix = &rest_body[pad_len..pad_len + c];
                    let ws = &prefix[prefix.trim_end().len()..];
                    format!("{ws}{}", &rest_body[pad_len + c..])
                })
                .unwrap_or_default();
            *line = format!("{head}={pad}{val}{comment}{eol}");
        }
    }
    if native_end_idx == usize::MAX {
        native_end_idx = lines.len();
    }

    let mut to_insert: Vec<String> = Vec::new();
    if !updated_fg {
        to_insert.push(format!("fps_limit = {fg}{nl}"));
    }

    if !to_insert.is_empty() {
        if saw_native {
            let mut ins = native_end_idx;
            while ins > 0 && lines[ins - 1].trim().is_empty() {
                ins -= 1;
            }
            if ins > 0 && !lines[ins - 1].ends_with('\n') {
                lines[ins - 1].push_str(nl);
            }
            for (offset, entry) in to_insert.into_iter().enumerate() {
                lines.insert(ins + offset, entry);
            }
        } else {
            if let Some(last) = lines.last_mut()
                && !last.ends_with('\n')
            {
                last.push_str(nl);
            }
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(nl.to_string());
            }
            lines.push(format!("[native]{nl}"));
            lines.extend(to_insert);
        }
    }

    let mut updated = if has_bom {
        String::from('\u{FEFF}')
    } else {
        String::new()
    };
    for line in &lines {
        updated.push_str(line);
    }
    if existing.as_deref() == Some(updated.as_str()) {
        return Ok(false);
    }
    if let Some(previous) = existing {
        super::replace_graphics_file(&ini_path, updated.as_bytes(), || {
            Ok(super::read_text_ini(&ini_path)? == previous)
        })
    } else {
        super::publish_graphics_file(&ini_path, updated.as_bytes())
    }
    .map_err(|e| format!("Save xiris.ini failed: {e}"))?;
    Ok(true)
}

