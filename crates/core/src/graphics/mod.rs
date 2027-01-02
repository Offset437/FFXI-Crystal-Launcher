//! Managed `dgVoodoo2`, ReShade, `dxvk.conf`, and `XIris` staging with SHA-256 verification.
//!
//! Keeps wrapper DLLs (`D3D8.dll`, `dgVoodoo.conf`, ReShade presets, `XIris`) isolated under
//! `<data_dir>/graphics/` alongside a synchronized `pol.exe` copy without modifying FFXI's folder.

mod managed;
mod reshade;
mod reshade_check;
#[cfg(test)]
mod tests;
mod xiris;
mod xiris_install;
mod xiris_reshade;
#[cfg(test)]
pub(crate) mod xiris_tests;

pub use reshade::*;
pub use reshade_check::{ReShadeFiles, ReShadePreset};
pub use xiris::*;
pub use xiris_install::*;
pub use xiris_reshade::*;

use crate::installer::{download_file_resumable, extract_zip_archive};
use crate::util::{
    check_zip_archive_safe, is_real_file, sha256_hex,
    verify_file_sha256_hex, write_private_atomic, ScratchDir,
};
#[cfg(test)]
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

struct DgRelease {
    version: &'static str,
    url: &'static str,
    bytes: u64,
    archive: &'static str,
    d3d8: &'static str,
    cpl: &'static str,
    config: &'static str,
    tuned: &'static str,
}

// Also the version imported from Crystal 1.2.x on both platforms.
const DG_2876: DgRelease = DgRelease {
    version: "2.87.6",
    url: "https://github.com/dege-diosg/dgVoodoo2/releases/download/2.87.6/dgVoodoo2_87_6.zip",
    bytes: 9_244_362,
    archive: "9afa493396feec7108f42a2d97661eef96bbaac5addf0dfb5cfbc3001cd76a0a",
    d3d8: "25a0ceeb85fcc4675c6f964442eecc14fedd504effd39c931a627249ad4685e2",
    cpl: "db43fd68878de5a088897cc2dbabc4b2254cfc32bb29a3d2c2dc60e5512eb9a1",
    config: "45cc0eb8e6ed4f067aca1b2e4ac1268dfbd164bbbd06d264c53e8a60642c4dbf",
    tuned: "d6c965302e5f6483f21b067738df0351c990100567b8635de4a4e2707a1737a4",
};

// 2.87.6 faults during D3D8 CreateDevice on Proton, even without FFXI or a hook layer.
#[cfg(target_os = "linux")]
const DG: DgRelease = DgRelease {
    version: "2.63",
    url: "https://github.com/dege-diosg/dgVoodoo2/releases/download/v2.63/dgVoodoo2_63.zip",
    bytes: 2_205_918,
    archive: "84382bb8a92b4ad289908ebd58350189a774f5a46f1f0de935880f094a602321",
    d3d8: "6fcf623a2ccdbc63ef008c9c33a61985f9697bd238dd1d1aa22c2b10fa44622e",
    cpl: "b8d28c0d5a37789ce9610fd96a1062a19ce28002d612dec9b425728ccbac2c50",
    config: "615503b9ff097e35b3c5035adf5c519d57111d5ed250057ae04d9a1a11c7a367",
    tuned: "d42b3c24bbb426a53c41c2c99a13da318d406a1cb197de2f77d4152a28bfb868",
};
#[cfg(not(target_os = "linux"))]
const DG: DgRelease = DG_2876;

pub const DG_D3D8_SHA256: &str = DG.d3d8;
pub const DG_CPL_SHA256: &str = DG.cpl;
const MAX_DGVOODOO_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
pub(super) const MAX_INI_BYTES: u64 = 1024 * 1024;
pub(super) const MAX_COPY_DEPTH: usize = 16;
pub(super) const PORTABLE_RESHADE_PRESET_PATH: &str = r".\CrystalPreset.ini";

/// Clean tuned fallback `dgVoodoo.default.conf` used when migrating a user-customized v1
/// `dgVoodoo.conf` that lacks `dgVoodoo.conf.stock`, so "Reset to defaults" never re-applies
/// the user's old custom overrides (`Resolution = 2x`, custom `VRAM`, etc.).
pub(super) const FALLBACK_TUNED_DG_DEFAULT_CONF: &str = "\
; Crystal Launcher tuned dgVoodoo2 2.87.6 baseline\r\n\
[General]\r\n\
OutputAPI                            = d3d11_fl11_0\r\n\
CaptureMouse                         = false\r\n\
\r\n\
[GeneralExt]\r\n\
FullscreenAttributes                 = fake\r\n\
\r\n\
[DirectX]\r\n\
Resolution                           = unforced\r\n\
VRAM                                 = 1024\r\n\
dgVoodooWatermark                    = false\r\n\
FastVideoMemoryAccess                = true\r\n";

/// Crystal's tuned `dgVoodoo.conf` defaults for FFXI (ported from Crystal Launcher v1.2.9).
const DG_CONF_DEFAULTS: &[(&str, &str, &str)] = &[
    ("General", "OutputAPI", "d3d11_fl11_0"),
    ("General", "CaptureMouse", "false"),
    ("GeneralExt", "FullscreenAttributes", "fake"),
    ("DirectX", "VRAM", "1024"),
    ("DirectX", "dgVoodooWatermark", "false"),
    ("DirectX", "FastVideoMemoryAccess", "true"),
];

/// SHA-256 hashes of untouched past stock/watermark-off configs seeded by Crystal:
/// 2.87.5/6 stock with watermark off, and untouched vendor configurations.
const DG_CONF_PAST_SEEDS: &[&str] = &[
    "74931eed2e09702a75343b9aa5fe141c350d14381e3c2db1bcdc9954c57b48e4",
    DG_2876.config,
    #[cfg(target_os = "linux")]
    DG.config,
];

pub const RESHADE_OFFICIAL_URL: &str = "https://reshade.me/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DgVoodooProgress {
    pub active: bool,
    pub step: String,
    pub percent: u8,
    pub error: Option<String>,
}

/// Crystal's managed `dxvk.conf` baseline for FINAL FANTASY XI under DXVK D3D8.
///
/// `d3d8.batching = True` is intentionally NOT enabled yet: FFXI updates dynamic vertex buffers
/// mid-frame across vanilla/HD DATs and Windower/Ashita overlays, so batching must remain at
/// DXVK's default until live cross-driver verification confirms zero dynamic-VB corruption.
const MANAGED_DXVK_CONF_DEFAULT: &str = "\
# Crystal Launcher managed DXVK configuration for FINAL FANTASY XI\n\
# User edits are preserved automatically; delete this file to regenerate defaults.\n\
# Note: d3d8.batching is intentionally left at DXVK's default until live dynamic-VB\n\
# safety is verified across vanilla/HD DATs, Windower, and Ashita.\n\
d3d9.maxFrameLatency = 1\n\
dxvk.enableGraphicsPipelineLibrary = Auto\n";

pub fn dxvk_conf_path(data_dir: &Path) -> PathBuf {
    data_dir.join("graphics").join("dxvk.conf")
}

/// Ensure Crystal's managed `<data_dir>/graphics/dxvk.conf` exists without overwriting user edits.
pub fn ensure_managed_dxvk_conf(data_dir: &Path) -> io::Result<PathBuf> {
    let folder = data_dir.join("graphics");
    fs::create_dir_all(data_dir)?;
    crate::util::create_dirs_confined(data_dir, &folder)?;
    let path = wrapper_file(&folder, "dxvk.conf")?;
    if !is_real_file(&path) {
        publish_graphics_file(&path, MANAGED_DXVK_CONF_DEFAULT.as_bytes())?;
    }
    Ok(path)
}

/// Avoid shadowing a player's folders or files on a case-sensitive Wine drive.
fn wrapper_file(dir: &Path, name: &str) -> io::Result<PathBuf> {
    let path = crate::util::join_case_insensitive(dir, name.as_ref());
    crate::util::reject_if_symlink(&path)?;
    if crate::util::case_conflict(&path)? {
        return Err(io::Error::other(format!(
            "Multiple copies of {name}. Check the wrapper folder."
        )));
    }
    Ok(path)
}

pub fn dgvoodoo_dir(data_dir: &Path) -> PathBuf {
    let root = data_dir.join("graphics");
    let current = root.join(format!("dgVoodoo2-{}", DG.version));
    // Keep absolute and relative ReShade paths valid when upgrading an existing installation.
    #[cfg(target_os = "linux")]
    if fs::symlink_metadata(&current).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        let previous = root.join("dgVoodoo2-2.87.6");
        if fs::symlink_metadata(&previous).is_ok() {
            return previous;
        }
    }
    current
}

pub fn dgvoodoo_installed(dir: &Path) -> bool {
    let dll = dir.join("D3D8.dll");
    if !is_real_file(&dll) || !dir.join("pol.exe").is_file() || !dir.join("dgVoodoo.conf").is_file() {
        return false;
    }
    // Block an old stock renderer before even a standby host can preload it.
    // A manual renderer with the same filename is not eligible for auto-update.
    #[cfg(target_os = "linux")]
    if fs::metadata(&dll).is_ok_and(|m| m.len() == 414_208)
        && verify_file_sha256_hex(&dll, DG_2876.d3d8).is_ok()
    {
        return false;
    }
    true
}

pub fn reshade_preset_staged(data_dir: &Path) -> bool {
    let dir = dgvoodoo_dir(data_dir);
    ["CrystalPreset.ini", "ReShade.ini"]
        .iter()
        .any(|name| is_real_file(&crate::util::join_case_insensitive(&dir, name.as_ref())))
}

/// Verify that `dgVoodooCpl.exe` inside `dgvoodoo_dir(data_dir)` is a regular non-symlink file
/// matching the platform’s pinned dgVoodoo2 SHA-256 (`DG_CPL_SHA256`) before launching it.
pub fn verify_dgvoodoo_cpl(data_dir: &Path) -> io::Result<PathBuf> {
    let cpl = dgvoodoo_dir(data_dir).join("dgVoodooCpl.exe");
    let meta = fs::symlink_metadata(&cpl)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dgVoodooCpl.exe is missing or is a symbolic link.",
        ));
    }
    verify_file_sha256_hex(&cpl, DG_CPL_SHA256)?;
    Ok(cpl)
}

fn entries(conf: &str) -> Vec<(&str, &str, &str)> {
    let mut section = "";
    let mut out = Vec::new();
    for line in conf.lines() {
        let line = line.trim();
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|l| l.split_once(']'))
            .map(|(n, _)| n.trim())
        {
            section = name;
        } else if let Some((key, value)) = line.split_once('=').filter(|_| !line.starts_with(';')) {
            out.push((section, key.trim(), value.trim()));
        }
    }
    out
}

#[cfg(test)]
fn meaning(conf: &str) -> BTreeMap<(String, String), String> {
    entries(conf)
        .into_iter()
        .map(|(s, k, v)| {
            (
                (s.to_ascii_lowercase(), k.to_ascii_lowercase()),
                v.to_ascii_lowercase(),
            )
        })
        .collect()
}

/// Apply `(section, key, value)` edits in-place while preserving key alignment, comments,
/// and original CRLF/LF line endings.
fn set_values(conf: &str, edits: &[(&str, &str, &str)]) -> String {
    let mut out = String::with_capacity(conf.len() + 64);
    let mut section = String::new();
    for line in conf.split_inclusive('\n') {
        let trimmed = line.trim();
        if let Some((name, _)) = trimmed.strip_prefix('[').and_then(|l| l.split_once(']')) {
            section = name.trim().to_owned();
        }
        let edit = line
            .split_once('=')
            .filter(|_| !trimmed.starts_with(';'))
            .and_then(|(head, rest)| {
                let key = head.trim();
                edits
                    .iter()
                    .find(|(s, k, _)| {
                        s.eq_ignore_ascii_case(&section) && k.eq_ignore_ascii_case(key)
                    })
                    .map(|(_, _, value)| (head, rest, *value))
            });
        match edit {
            Some((head, rest, value)) => {
                let ending = if rest.ends_with("\r\n") {
                    "\r\n"
                } else if rest.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                let body = &rest[..rest.len() - ending.len()];
                let pad = &body[..body.len() - body.trim_start().len()];
                out.push_str(&format!("{head}={pad}{value}{ending}"));
            }
            None => out.push_str(line),
        }
    }
    out
}

/// Crystal's starting `dgVoodoo.conf`: stock config with `DG_CONF_DEFAULTS` applied.
pub(super) fn baseline(stock: &str) -> String {
    set_values(stock, DG_CONF_DEFAULTS)
}

fn is_seed(bytes: &[u8], seeds: &[&str]) -> bool {
    seeds.contains(&sha256_hex(bytes).as_str())
}

fn backup_path(dir: &Path, name: &str) -> PathBuf {
    for n in 0u32..10_000 {
        let cand = dir.join(if n == 0 {
            format!("{name}.crystal-backup")
        } else {
            format!("{name}.crystal-backup-{n}")
        });
        if !cand.exists() {
            return cand;
        }
    }
    dir.join(format!("{name}.crystal-backup-{:016x}", rand::random::<u64>()))
}

// Only exact Crystal seeds can be updated automatically. A player's comments,
// formatting or custom keys are meaningful even when the effective values match.
fn upgrade_stock_conf(dir: &Path, seeds: &[&str]) -> io::Result<()> {
    for name in ["dgVoodoo.conf", "dgVoodoo.default.conf"] {
        let path = dir.join(name);
        if !is_real_file(&path) || fs::metadata(&path)?.len() > MAX_INI_BYTES {
            continue;
        }
        let bytes = fs::read(&path)?;
        if !is_seed(&bytes, seeds) || fs::metadata(&path)?.permissions().readonly() {
            continue;
        }
        let tuned = baseline(&String::from_utf8_lossy(&bytes));
        if tuned.as_bytes() == bytes {
            continue;
        }
        if name == "dgVoodoo.conf" {
            publish_graphics_file(&backup_path(dir, name), &bytes)?;
        }
        replace_graphics_file(&path, tuned.as_bytes(), || Ok(fs::read(&path)? == bytes))?;
    }
    Ok(())
}

// Older Crystal installations also copied Direct3D Immediate Mode. Keep any
// unknown file at that name, even when the rest of the wrapper is stock.
fn remove_stock_d3dimm(dir: &Path) {
    let path = dir.join("D3DImm.dll");
    if fs::symlink_metadata(&path).is_ok_and(|m| {
        m.is_file() && m.len() == 208_384 && !m.permissions().readonly()
    }) && verify_file_sha256_hex(&path, "85aa1d15d6880dbe927458f6a045a631264ba128528010b7296ec5c3a640e0ac").is_ok()
    {
        let _ = fs::remove_file(path);
    }
}

/// Publish a complete new file without replacing anything that arrived while
/// the picker or worker was running, including differently cased Wine paths.
fn publish_graphics_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    stage_graphics_file(path, bytes, |_, file| {
        crate::util::move_new_file(file, path)
    })
}

fn replace_graphics_file(
    path: &Path,
    bytes: &[u8],
    unchanged: impl FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    stage_graphics_file(path, bytes, |dir, file| {
        crate::util::replace_verified(dir, file, path, unchanged)
    })
}

fn stage_graphics_file(
    path: &Path,
    bytes: &[u8],
    commit: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing wrapper folder"))?;
    crate::util::reject_if_symlink(parent)?;
    let stage = ScratchDir::new_in(parent, ".graphics")?;
    let file = stage.path().join("new");
    write_private_atomic(&file, bytes)?;
    commit(parent, &file)
}

pub(super) fn make_stage_dir(dir: &Path) -> io::Result<ScratchDir> {
    let parent = dir
        .parent()
        .ok_or_else(|| io::Error::other("missing graphics directory parent"))?;
    fs::create_dir_all(parent)?;
    ScratchDir::new_in(parent, ".dg-stage")
}

pub(super) fn set_host_exec_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn is_locked_file_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied || matches!(err.raw_os_error(), Some(5 | 32))
}

pub(super) fn sweep_stale_old_host_binaries(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_str().is_some_and(|s| {
            let low = s.to_ascii_lowercase();
            let Some((binary, nonce)) = low.rsplit_once(".old-") else { return false };
            matches!(nonce.len(), 8 | 16)
                && nonce.bytes().all(|c| c.is_ascii_hexdigit())
                && (matches!(binary, "pol.exe" | "dgvoodoocpl.exe" | "d3d12.dll" | "d3dimm.dll")
                    || ((binary.ends_with(".dll") || binary.ends_with(".exe"))
                        && xiris::is_allowed_xiris_staged_file(binary)))
        }) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Atomically write a binary file (`.exe` / `.dll`) at `dst`, falling back to renaming an in-use
/// Windows-locked binary aside to `<name>.old-<nonce>` before replacing it.
pub(super) fn write_binary_resilient(dst: &Path, expected: &[u8]) -> io::Result<()> {
    match write_private_atomic(dst, expected) {
        Ok(()) => Ok(()),
        Err(err) if is_locked_file_error(&err) && dst.exists() => {
            let parent = dst.parent().unwrap_or_else(|| Path::new("."));
            let fname = dst
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("binary.dll");
            let aside = parent.join(format!("{fname}.old-{:016x}", rand::random::<u64>()));
            if fs::rename(dst, &aside).is_ok() {
                match write_private_atomic(dst, expected) {
                    Ok(()) => {
                        let _ = fs::remove_file(&aside);
                        Ok(())
                    }
                    Err(retry_err) => {
                        let _ = fs::rename(&aside, dst);
                        Err(retry_err)
                    }
                }
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

/// Atomically update `pol.exe` at `dst`, falling back to renaming a Windows-locked in-use
/// `pol.exe` aside to `pol.exe.old-<nonce>` before replacing it (and sweeping retired `.old-*`
/// binaries once their processes have exited).
pub(super) fn write_host_exe_resilient(dst: &Path, expected: &[u8]) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        sweep_stale_old_host_binaries(parent);
    }
    write_binary_resilient(dst, expected)?;
    set_host_exec_permissions(dst);
    Ok(())
}

pub(super) fn remove_file_or_rename_aside_if_locked(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err)
            if is_locked_file_error(&err)
                && path.file_name().and_then(|n| n.to_str()).is_some_and(|s| {
                    let low = s.to_ascii_lowercase();
                    low.ends_with(".exe") || low.ends_with(".dll")
                }) =>
        {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            let fname = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("binary.dll");
            let aside = parent.join(format!("{fname}.old-{:016x}", rand::random::<u64>()));
            fs::rename(path, &aside)?;
            let _ = fs::remove_file(&aside);
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub(super) fn dgvoodoo_complete_and_verified_with_hashes(
    dir: &Path,
    expected_d3d8_sha256: &str,
    expected_cpl_sha256: &str,
) -> bool {
    let d3d8 = dir.join("D3D8.dll");
    let cpl = dir.join("dgVoodooCpl.exe");
    let default_conf = dir.join("dgVoodoo.default.conf");
    dgvoodoo_installed(dir)
        && is_real_file(&d3d8)
        && is_real_file(&cpl)
        && is_real_file(&default_conf)
        && (!cfg!(target_os = "linux")
            || [default_conf, dir.join("dgVoodoo.conf")].iter().all(|p| {
                matches!(older_wine_seed(p), Ok(None))
            }))
        && verify_file_sha256_hex(&d3d8, expected_d3d8_sha256).is_ok()
        && verify_file_sha256_hex(&cpl, expected_cpl_sha256).is_ok()
}

/// Download, SHA-256 verify, and stage `dgVoodoo2` beside a copy of 32-bit `pol.exe`,
/// reporting percentage progress (`0..=100`) to `on_progress`.
pub fn install_dgvoodoo_with_progress(
    data_dir: &Path,
    host_exe: &Path,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(&str, u8),
) -> io::Result<PathBuf> {
    let dir = dgvoodoo_dir(data_dir);
    crate::util::reject_symlink_ancestors_in_root(data_dir, &dir)?;
    if dgvoodoo_complete_and_verified_with_hashes(&dir, DG_D3D8_SHA256, DG_CPL_SHA256) {
        on_progress("Syncing host binary…", 85);
        let _ = sync_wrapper_host(&dir, host_exe)?;
        on_progress("dgVoodoo2 ready", 100);
        return Ok(dir);
    }
    let stage = make_stage_dir(&dir)?;
    let tmp = stage.path();
    let zip = tmp.join("dgVoodoo2.zip");
    on_progress(&format!("Downloading dgVoodoo2 {}…", DG.version), 5);
    let mut last_pct = 5u8;
    download_file_resumable(
        DG.url,
        &zip,
        Some(DG.bytes),
        cancel,
        |done, _bps| {
            let denom = DG.bytes.max(1);
            let pct = 5 + ((done.saturating_mul(75) / denom).min(75) as u8);
            if pct > last_pct {
                last_pct = pct;
                on_progress("Downloading dgVoodoo2…", pct);
            }
        },
    )
    .map_err(io::Error::other)?;
    on_progress("Verifying SHA-256…", 84);
    verify_file_sha256_hex(&zip, DG.archive)?;
    check_zip_archive_safe(&zip, MAX_DGVOODOO_ARCHIVE_BYTES)?;
    on_progress("Extracting files…", 90);
    let unpacked = tmp.join("unpacked");
    fs::create_dir(&unpacked)?;
    extract_zip_archive(&zip, &unpacked).map_err(io::Error::other)?;
    on_progress("Verifying extracted files…", 95);
    verify_file_sha256_hex(&unpacked.join("MS/x86/D3D8.dll"), DG_D3D8_SHA256)?;
    verify_file_sha256_hex(&unpacked.join("dgVoodooCpl.exe"), DG_CPL_SHA256)?;
    verify_file_sha256_hex(&unpacked.join("dgVoodoo.conf"), DG.config)?;
    stage_dgvoodoo_files(&dir, host_exe, &unpacked, &tmp.join("ready"))?;
    if !dgvoodoo_complete_and_verified_with_hashes(&dir, DG_D3D8_SHA256, DG_CPL_SHA256) {
        return Err(io::Error::other("dgVoodoo2 files changed during setup. Check the graphics folder."));
    }
    on_progress("dgVoodoo2 ready", 100);
    Ok(dir)
}

/// Remove managed `dgVoodoo2` binaries without touching FFXI's folder, preserving the user's
/// `dgVoodoo.conf` and any staged ReShade files (`dxgi.dll`, `ReShade.ini`, presets, shaders).
pub fn remove_dgvoodoo(data_dir: &Path) -> io::Result<()> {
    remove_managed_dgvoodoo(data_dir, DG.d3d8, DG.cpl, DG.tuned)
}

fn remove_managed_dgvoodoo(
    data_dir: &Path,
    driver: &str,
    panel: &str,
    default_config: &str,
) -> io::Result<()> {
    let dir = dgvoodoo_dir(data_dir);
    crate::util::reject_symlink_ancestors_in_root(data_dir, &dir)?;
    if !dir.is_dir() {
        return Ok(());
    }
    // Check both binaries before touching either. A custom control panel or renderer
    // may be part of a setup that is still in use outside Crystal.
    let mut files = Vec::new();
    for (name, allowed) in [
        ("D3D8.dll", [driver, DG_2876.d3d8]),
        ("dgVoodooCpl.exe", [panel, DG_2876.cpl]),
        ("dgVoodoo.default.conf", [default_config, DG_2876.tuned]),
    ] {
        let path = dir.join(name);
        if fs::symlink_metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            continue;
        }
        let digest = if is_real_file(&path) && !crate::util::case_conflict(&path)?
            && !fs::metadata(&path)?.permissions().readonly()
        {
            Some(crate::util::sha256_file_hex(&path)?)
        } else {
            None
        };
        if let Some(digest) = digest.filter(|h| allowed.contains(&h.as_str())) {
            files.push((path, digest));
        } else if name != "dgVoodoo.default.conf" {
            return Err(io::Error::other(format!(
                "Kept the existing {name}. Check the dgVoodoo2 folder for custom or read-only files."
            )));
        }
    }
    for (path, digest) in files {
        crate::util::reject_if_symlink(&path)?;
        verify_file_sha256_hex(&path, &digest)?;
        remove_file_or_rename_aside_if_locked(&path)?;
    }
    let host = dir.join("pol.exe");
    if is_real_file(&host) {
        remove_file_or_rename_aside_if_locked(&host)?;
    }
    sweep_stale_old_host_binaries(&dir);
    remove_stock_d3dimm(&dir);
    let _ = fs::remove_dir(&dir);
    Ok(())
}

fn stage_dgvoodoo_files(
    dir: &Path,
    host_exe: &Path,
    unpacked: &Path,
    staged: &Path,
) -> io::Result<()> {
    fs::create_dir_all(staged)?;
    for (src_rel, dst_name) in [
        ("MS/x86/D3D8.dll", "D3D8.dll"),
        ("dgVoodooCpl.exe", "dgVoodooCpl.exe"),
    ] {
        fs::copy(unpacked.join(src_rel), staged.join(dst_name))?;
    }
    let stock_conf = fs::read_to_string(unpacked.join("dgVoodoo.conf"))?;
    let tuned_conf = baseline(&stock_conf);
    fs::write(staged.join("dgVoodoo.conf"), tuned_conf.as_bytes())?;
    fs::write(staged.join("dgVoodoo.default.conf"), tuned_conf.as_bytes())?;
    fs::copy(host_exe, staged.join("pol.exe"))?;
    set_host_exec_permissions(&staged.join("pol.exe"));

    if !dir.exists() {
        match fs::rename(staged, dir) {
            Ok(()) => return Ok(()),
            Err(err) if !dir.is_dir() => return Err(err),
            Err(_) => {}
        }
    }

    merge_dgvoodoo_files(dir, staged, DG_2876.d3d8, DG_2876.cpl)
}

// 2.63 can ignore the newer config format, including its watermark and VRAM
// settings. Use the matched template only for byte-identical Crystal seeds.
fn older_wine_seed(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.permissions().readonly() || meta.len() > MAX_INI_BYTES {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    let hash = sha256_hex(&bytes);
    let old = hash == DG_2876.tuned
        || (hash != DG.config && DG_CONF_PAST_SEEDS.contains(&hash.as_str()))
        || bytes == FALLBACK_TUNED_DG_DEFAULT_CONF.as_bytes();
    Ok(old.then_some(bytes))
}

// The renderer is the readiness check, so publish it last. Keep the whole player
// directory in place, including disabled proxies, custom presets and shaders.
fn merge_dgvoodoo_files(
    dir: &Path,
    staged: &Path,
    previous_driver: &str,
    previous_panel: &str,
) -> io::Result<()> {
    use crate::util::{case_conflict, reject_if_symlink, sha256_file_hex};

    reject_if_symlink(dir)?;
    let conflict = |name: &str| {
        io::Error::other(format!(
            "Kept the existing {name}. Check the dgVoodoo2 folder for custom or read-only files."
        ))
    };
    let plan = |name: &str, previous: &str| {
        let wanted = sha256_file_hex(&staged.join(name))?;
        managed::plan(&dir.join(name), &wanted, None, Some(previous))
            .ok_or_else(|| conflict(name))
    };
    let driver = plan("D3D8.dll", previous_driver)?;
    let panel = plan("dgVoodooCpl.exe", previous_panel)?;
    for name in ["pol.exe", "dgVoodoo.conf", "dgVoodoo.default.conf"] {
        let path = dir.join(name);
        if case_conflict(&path)? || fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
            return Err(conflict(name));
        }
    }
    for name in ["dgVoodoo.conf", "dgVoodoo.default.conf"] {
        let path = dir.join(name);
        if !path.try_exists()? {
            publish_graphics_file(&path, &fs::read(staged.join(name))?)?;
        } else if cfg!(target_os = "linux") && let Some(previous) = older_wine_seed(&path)? {
            replace_graphics_file(&path, &fs::read(staged.join(name))?, || {
                Ok(fs::read(&path)? == previous)
            })?;
        }
    }
    sync_host_copy(dir, &staged.join("pol.exe"))?;
    for (name, action) in [("dgVoodooCpl.exe", panel), ("D3D8.dll", driver)] {
        managed::write(&dir.join(name), action, &fs::read(staged.join(name))?)?;
    }
    Ok(())
}

/// Preserve the cause for the launch UI. Missing renderers and host files can both
/// report NotFound, and the underlying OS message may be localized.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WrapperHostIssue {
    #[error("Install {0} in Settings -> Graphics before launching with {0}.")]
    MissingRenderer(&'static str),
    #[error("Crystal's host executable '{0}' is missing or inaccessible")]
    MissingCopy(PathBuf),
    #[error("Cannot {operation} Crystal's host executable '{path}': {source}")]
    Access {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}

fn sync_host_copy(dir: &Path, source_host: &Path) -> io::Result<PathBuf> {
    let access_error = |operation, path: &Path, source: io::Error| {
        io::Error::new(
            source.kind(),
            WrapperHostIssue::Access { operation, path: path.to_path_buf(), source },
        )
    };
    let dst = dir.join("pol.exe");
    let expected = fs::read(source_host).map_err(|err| access_error("read", source_host, err))?;
    if fs::read(&dst).ok().as_deref() != Some(expected.as_slice()) {
        write_host_exe_resilient(&dst, &expected).map_err(|err| access_error("update", &dst, err))?;
    }
    Ok(dst)
}

/// Return the synchronized `pol.exe` inside the isolated `dgVoodoo2` folder without overwriting
/// any user-customized `dgVoodoo.conf` or ReShade settings.
///
/// Automatically cleans up verified stock `D3DImm.dll` and upgrades untouched stock `dgVoodoo.conf` files
/// from earlier builds to Crystal's tuned baseline (backing up the prior file first).
pub fn sync_wrapper_host(dir: &Path, source_host: &Path) -> io::Result<PathBuf> {
    if !dgvoodoo_installed(dir) {
        let issue = if dir.join("D3D8.dll").is_file() && dir.join("dgVoodoo.conf").is_file()
            && !dir.join("pol.exe").is_file()
        {
            WrapperHostIssue::MissingCopy(dir.join("pol.exe"))
        } else {
            WrapperHostIssue::MissingRenderer("dgVoodoo2")
        };
        return Err(io::Error::new(io::ErrorKind::NotFound, issue));
    }
    crate::util::reject_if_symlink(dir)?;
    remove_stock_d3dimm(dir);
    let _ = upgrade_stock_conf(dir, DG_CONF_PAST_SEEDS);

    sweep_stale_old_host_binaries(dir);
    sync_host_copy(dir, source_host)
}

/// Windows-1252 (`CP1252`) mapping for `0x80..=0x9F` (undefined C1 slots preserve `U+008x`/`U+009x`
/// lossless byte identity so 8-bit Windows ANSI INI paths never degrade to `U+FFFD`).
const CP1252_80_9F: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

fn decode_windows_1252(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + 16);
    for &b in bytes {
        let ch = if (0x80..=0x9F).contains(&b) {
            CP1252_80_9F[(b - 0x80) as usize]
        } else {
            char::from(b)
        };
        out.push(ch);
    }
    out
}

pub(super) fn read_text_ini(path: &Path) -> io::Result<String> {
    let mut raw = Vec::new();
    fs::File::open(path)?
        .take(MAX_INI_BYTES + 1)
        .read_to_end(&mut raw)?;
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Selected file is not a valid text INI/configuration file.",
        )
    };
    if raw.len() as u64 > MAX_INI_BYTES {
        return Err(invalid());
    }
    // A BOM declares an encoding. Reject truncated or invalid input before
    // writing a preset path, so we never replace the player's text with U+FFFD.
    let text = if raw.starts_with(&[0xff, 0xfe]) || raw.starts_with(&[0xfe, 0xff]) {
        let (pairs, trailing) = raw[2..].as_chunks::<2>();
        if !trailing.is_empty() {
            return Err(invalid());
        }
        let decode = if raw[0] == 0xff {
            u16::from_le_bytes
        } else {
            u16::from_be_bytes
        };
        let units: Vec<_> = pairs.iter().copied().map(decode).collect();
        String::from_utf16(&units).map_err(|_| invalid())?
    } else if raw.starts_with(&[0xef, 0xbb, 0xbf]) {
        String::from_utf8(raw).map_err(|_| invalid())?
    } else {
        String::from_utf8(raw).unwrap_or_else(|e| decode_windows_1252(e.as_bytes()))
    };
    if text.contains('\0') {
        return Err(invalid());
    }
    Ok(text)
}

/// The Wine renderer can ignore an entire config if it contains newer keys.
#[derive(Default)]
pub(crate) struct DgConfig {
    pub forced_resolution: Option<String>,
    pub newer_format: bool,
}

pub(crate) fn read_dgvoodoo_config(data_dir: &Path) -> DgConfig {
    let dir = dgvoodoo_dir(data_dir);
    let path = dir.join("dgVoodoo.conf");
    let mut config = DgConfig::default();
    if !is_real_file(&path) {
        return config;
    }
    let Ok(text) = read_text_ini(&path) else {
        return config;
    };
    let rows = entries(&text);
    if cfg!(target_os = "linux")
        && rows.iter().any(|(section, key, value)| {
            (section.is_empty() && key.eq_ignore_ascii_case("Version")
                && u32::from_str_radix(value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")).unwrap_or(value), 16)
                    .is_ok_and(|v| v > 0x263))
                || (section.eq_ignore_ascii_case("GeneralExt")
                    && key.eq_ignore_ascii_case("FullscreenAttributes"))
        })
        && verify_file_sha256_hex(&dir.join("D3D8.dll"), DG.d3d8).is_ok()
    {
        config.newer_format = true;
        return config;
    }
    for (section, key, value) in rows {
        if section.eq_ignore_ascii_case("DirectX") && key.eq_ignore_ascii_case("Resolution") {
            if !value.is_empty() && !value.eq_ignore_ascii_case("unforced") {
                config.forced_resolution = Some(value.to_string());
            }
            break;
        }
    }
    config
}

/// Read the active DirectX resolution. Disregard templates this renderer cannot parse.
pub fn read_dgvoodoo_forced_resolution(data_dir: &Path) -> Option<String> {
    read_dgvoodoo_config(data_dir).forced_resolution
}

/// Save the previous bytes before any explicit import or reset. Keep existing
/// backups numbered and never overwrite a file that changed while we staged it.
pub fn apply_dgvoodoo_config(data_dir: &Path, custom_conf: Option<&Path>) -> io::Result<()> {
    let dir = dgvoodoo_dir(data_dir);
    crate::util::reject_symlink_ancestors_in_root(data_dir, &dir)?;
    let dst = dir.join("dgVoodoo.conf");
    let text = match custom_conf {
        Some(path) => read_text_ini(path)?,
        None => {
            let default = dir.join("dgVoodoo.default.conf");
            if !is_real_file(&default) {
                return Err(io::Error::other("Re-sync dgVoodoo2 to restore its default config."));
            }
            let raw = read_text_ini(&default)?;
            if is_seed(raw.as_bytes(), DG_CONF_PAST_SEEDS) {
                baseline(&raw)
            } else {
                raw
            }
        }
    };
    crate::util::create_dirs_confined(data_dir, &dir)?;
    if !dst.try_exists()? {
        return publish_graphics_file(&dst, text.as_bytes());
    }
    let meta = fs::symlink_metadata(&dst)?;
    if !is_real_file(&dst) || meta.permissions().readonly() || meta.len() > MAX_INI_BYTES
        || crate::util::case_conflict(&dst)?
    {
        return Err(io::Error::other("Kept the existing dgVoodoo.conf. Check the wrapper folder."));
    }
    let previous = fs::read(&dst)?;
    if previous == text.as_bytes() {
        return Ok(());
    }
    publish_graphics_file(&backup_path(&dir, "dgVoodoo.conf"), &previous)?;
    replace_graphics_file(&dst, text.as_bytes(), || Ok(fs::read(&dst)? == previous))
}
