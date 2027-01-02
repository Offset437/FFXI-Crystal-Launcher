//! ReShade toggling/preset staging and Crystal Launcher v1.2.x dgVoodoo2/ReShade migration.

use super::{
    DG_2876, FALLBACK_TUNED_DG_DEFAULT_CONF, MAX_COPY_DEPTH,
    PORTABLE_RESHADE_PRESET_PATH, baseline, dgvoodoo_dir, dgvoodoo_installed,
    DG_CONF_PAST_SEEDS, MAX_INI_BYTES, is_seed, publish_graphics_file, read_text_ini, replace_graphics_file,
    wrapper_file, write_host_exe_resilient,
};
use crate::util::{
    TreeCopyAction, TreeCopyOpts, copy_tree_with, create_dirs_confined, is_real_file,
    join_case_insensitive, move_new_file, reject_if_symlink, sanitize_ini_single_line, sha256_hex,
    verify_file_sha256_hex,
};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ReShadeState {
    #[default]
    Missing,
    Enabled,
    Disabled,
    /// A manual, edited, ambiguous or unreadable proxy. Leave it alone.
    External,
}

impl ReShadeState {
    pub(super) fn from_enabled(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

// Wine searches case-insensitively. Never toggle multiple candidates together,
// including an active DLL and a backup, or a separate D3D11 wrapper.
pub(super) fn reshade_proxy(
    dir: &Path,
    allow_d3d11: bool,
    conflict: &'static str,
) -> io::Result<Option<(PathBuf, bool)>> {
    let mut found = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let enabled = name.eq_ignore_ascii_case("dxgi.dll")
            || (allow_d3d11 && name.eq_ignore_ascii_case("d3d11.dll"));
        let disabled = name.eq_ignore_ascii_case("dxgi.dll.disabled")
            || (allow_d3d11 && name.eq_ignore_ascii_case("d3d11.dll.disabled"));
        if enabled || disabled {
            if found.is_some() || !entry.file_type()?.is_file() {
                return Err(io::Error::other(conflict));
            }
            found = Some((entry.path(), enabled));
        }
    }
    Ok(found)
}

fn dg_proxy(data_dir: &Path) -> io::Result<Option<(PathBuf, bool)>> {
    let dir = dgvoodoo_dir(data_dir);
    reject_if_symlink(&data_dir.join("graphics"))?;
    reject_if_symlink(&dir)?;
    if !dir.try_exists()? {
        return Ok(None);
    }
    reshade_proxy(
        &dir,
        true,
        "Check the DXGI and D3D11 files in the dgVoodoo2 folder.",
    )
}

pub(crate) fn dg_reshade_state(data_dir: &Path) -> ReShadeState {
    match dg_proxy(data_dir) {
        Ok(None) => ReShadeState::Missing,
        Ok(Some((_, enabled))) => ReShadeState::from_enabled(enabled),
        Err(_) => ReShadeState::External,
    }
}

/// Return the state of a single unambiguous dgVoodoo2 proxy, if present.
pub fn detect_reshade_dll_state(data_dir: &Path) -> Option<bool> {
    dg_proxy(data_dir).ok().flatten().map(|(_, on)| on)
}

pub fn set_reshade_enabled(data_dir: &Path, enabled: bool) -> io::Result<()> {
    let (from, active) = dg_proxy(data_dir)?
        .ok_or_else(|| io::Error::other("ReShade DLL missing from the dgVoodoo2 folder."))?;
    if active == enabled {
        return Ok(());
    }
    move_reshade_proxy(from, enabled)
}

pub(super) fn move_reshade_proxy(from: PathBuf, enabled: bool) -> io::Result<()> {
    if fs::symlink_metadata(&from)?.permissions().readonly() {
        return Err(io::Error::other("The ReShade DLL is read-only."));
    }
    let mut to = from.clone();
    if enabled {
        to.set_extension("");
    } else {
        to.as_mut_os_string().push(".disabled");
    }
    move_new_file(&from, &to)
}

pub(super) fn set_reshade_preset_path(ini_text: &str, preset_value: &str) -> String {
    let safe_preset = sanitize_ini_single_line(preset_value);
    let target_line = format!("PresetPath={safe_preset}");
    let cleaned = ini_text.trim_start_matches('\u{feff}');
    let mut lines: Vec<String> = Vec::new();
    let mut section = String::new();
    let mut general_header_idx: Option<usize> = None;
    let mut general_last_content_idx: Option<usize> = None;
    let mut preset_idx_in_general: Option<usize> = None;

    for raw_line in cleaned.lines() {
        let trimmed = raw_line.trim();
        if let Some((name, _)) = trimmed.strip_prefix('[').and_then(|l| l.split_once(']')) {
            section = name.trim().to_owned();
            if section.eq_ignore_ascii_case("GENERAL") && general_header_idx.is_none() {
                general_header_idx = Some(lines.len());
                general_last_content_idx = Some(lines.len());
            }
            lines.push(raw_line.to_string());
            continue;
        }
        let is_preset_key = trimmed
            .split_once('=')
            .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("PresetPath"));
        if is_preset_key {
            if section.eq_ignore_ascii_case("GENERAL") {
                if preset_idx_in_general.is_none() {
                    preset_idx_in_general = Some(lines.len());
                    general_last_content_idx = Some(lines.len());
                    lines.push(target_line.clone());
                }
                continue;
            }
            // Drop only the stray settings written by older Crystal builds.
            if section.eq_ignore_ascii_case("INPUT") || section.eq_ignore_ascii_case("OVERLAY") {
                continue;
            }
        }
        if section.eq_ignore_ascii_case("GENERAL") && !trimmed.is_empty() {
            general_last_content_idx = Some(lines.len());
        }
        lines.push(raw_line.to_string());
    }

    if preset_idx_in_general.is_none() {
        if let Some(after_idx) = general_last_content_idx {
            lines.insert(after_idx + 1, target_line);
        } else {
            let mut prefix = vec!["[GENERAL]".to_string(), target_line];
            if !lines.is_empty() {
                prefix.push(String::new());
            }
            prefix.extend(lines);
            lines = prefix;
        }
    }

    let newline = if cleaned.contains("\r\n") { "\r\n" } else { "\n" };
    let bom = if ini_text.starts_with('\u{feff}') { "\u{feff}" } else { "" };
    format!("{bom}{}{newline}", lines.join(newline))
}

/// Players can edit imported presets. Reuse identical copies and give distinct
/// files their own names, keeping the chosen path portable between installations.
fn stage_named_preset(
    dir: &Path,
    source: &Path,
    preset: &str,
) -> io::Result<(PathBuf, String)> {
    let presets = wrapper_file(dir, "reshade-presets")?;
    create_dirs_confined(dir, &presets)?;
    let base = source
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| {
            !s.is_empty()
                && !s
                    .chars()
                    .any(|c| c.is_control() || r#":\/*?"<>|,"#.contains(c))
        })
        .unwrap_or("CrystalPreset");
    for index in 1..=1000 {
        let name = if index == 1 {
            format!("{base}.ini")
        } else {
            format!("{base} ({index}).ini")
        };
        let path = wrapper_file(&presets, &name)?;
        if !path.try_exists()? {
            publish_graphics_file(&path, preset.as_bytes())?;
        } else if !is_real_file(&path) || read_text_ini(&path).as_deref().ok() != Some(preset) {
            continue;
        }
        let disk_name = path.file_name().and_then(|n| n.to_str()).unwrap_or(&name);
        let value = format!(r".\reshade-presets\{disk_name}");
        return Ok((path, value));
    }
    Err(io::Error::other("Choose a different preset name."))
}

/// Copy a ReShade `.ini` preset into the managed wrapper directory and point `ReShade.ini`
/// (`[GENERAL] PresetPath=...`) at it.
pub fn apply_reshade_preset(data_dir: &Path, preset_src: &Path) -> io::Result<PathBuf> {
    let dir = dgvoodoo_dir(data_dir);
    fs::create_dir_all(data_dir)?;
    create_dirs_confined(data_dir, &dir)?;
    stage_reshade_preset(&dir, preset_src, "", true)
}

pub(super) fn stage_reshade_preset(
    dir: &Path,
    source: &Path,
    default_ini: &str,
    legacy_path: bool,
) -> io::Result<PathBuf> {
    reject_if_symlink(dir)?;
    if !is_real_file(source) || !source.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ini")) {
        return Err(io::Error::other("Choose a ReShade .ini preset."));
    }
    let text = read_text_ini(source)?;
    let ini = wrapper_file(dir, "ReShade.ini")?;
    if ini.try_exists()? {
        let meta = fs::symlink_metadata(&ini)?;
        if !meta.is_file() || meta.permissions().readonly() {
            return Err(io::Error::other("ReShade.ini is unavailable or read-only."));
        }
    }
    let settings = match read_text_ini(&ini) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };

    // Keep the first dgVoodoo preset at its historical path. Subsequent, distinct
    // imports use individual filenames so edits to that preset survive.
    let first = legacy_path
        .then(|| wrapper_file(dir, "CrystalPreset.ini"))
        .transpose()?;
    let (dst, value) = match first {
        Some(first) if !first.try_exists()? => {
            publish_graphics_file(&first, text.as_bytes())?;
            (first, PORTABLE_RESHADE_PRESET_PATH.to_owned())
        }
        Some(first)
            if is_real_file(&first) && read_text_ini(&first).ok().as_ref() == Some(&text) =>
        {
            (first, PORTABLE_RESHADE_PRESET_PATH.to_owned())
        }
        _ => stage_named_preset(dir, source, &text)?,
    };

    let updated = set_reshade_preset_path(settings.as_deref().unwrap_or(default_ini), &value);
    if let Some(previous) = settings {
        if updated != previous {
            replace_graphics_file(&ini, updated.as_bytes(), || {
                Ok(read_text_ini(&ini)? == previous)
            })?;
        } else if !is_real_file(&ini) || read_text_ini(&ini)? != previous {
            return Err(io::Error::other("ReShade.ini changed. Choose the preset again."));
        }
    } else {
        publish_graphics_file(&ini, updated.as_bytes())?;
    }
    Ok(dst)
}

/// Migrate cached `dgVoodoo2` 2.87.6 and ReShade files read-only from a Crystal Launcher 1.2.x
/// root directory (`<v1_root>/Runtime/dgvoodoo/2.87.6` or `<v1_root>/Data/crystal/dgvoodoo/2.87.6`
/// and `<v1_root>/Runtime/reshade`) into the active managed folder.
///
/// Returns `true` if `dgVoodoo2` was newly migrated and is now installed.
pub fn migrate_v1_dgvoodoo_and_reshade(
    v1_root: &Path,
    data_dir: &Path,
    host_exe: &Path,
    reshade_enabled: bool,
) -> bool {
    migrate_v1_dgvoodoo_and_reshade_inner(
        v1_root,
        data_dir,
        host_exe,
        reshade_enabled,
        DG_2876.d3d8,
        DG_2876.cpl,
        DG_CONF_PAST_SEEDS,
    )
}

pub(super) fn migrate_v1_dgvoodoo_and_reshade_inner(
    v1_root: &Path,
    data_dir: &Path,
    host_exe: &Path,
    reshade_enabled: bool,
    expected_d3d8_sha256: &str,
    expected_cpl_sha256: &str,
    seeds: &[&str],
) -> bool {
    let dst = dgvoodoo_dir(data_dir);
    let already_installed = dgvoodoo_installed(&dst);
    let prepare_dst = || fs::create_dir_all(data_dir).and_then(|()| create_dirs_confined(data_dir, &dst));

    if !already_installed {
        let candidates = [
            v1_root.join("Runtime").join("dgvoodoo").join("2.87.6"),
            v1_root
                .join("Data")
                .join("crystal")
                .join("dgvoodoo")
                .join("2.87.6"),
        ];
        for src in candidates {
            let Ok(src_meta) = fs::symlink_metadata(&src) else {
                continue;
            };
            if src_meta.file_type().is_symlink() || !src_meta.is_dir() {
                continue;
            }
            let src_dll = src.join("D3D8.dll");
            let src_conf = src.join("dgVoodoo.conf");
            if !is_real_file(&src_dll) || !is_real_file(&src_conf) || !is_real_file(host_exe) {
                continue;
            }
            let Ok(dll_bytes) = fs::read(&src_dll) else {
                continue;
            };
            if !sha256_hex(&dll_bytes).eq_ignore_ascii_case(expected_d3d8_sha256) {
                continue;
            }
            if !fs::metadata(&src_conf).is_ok_and(|m| m.len() <= MAX_INI_BYTES) {
                continue;
            }
            let Ok(conf_bytes) = fs::read(&src_conf) else {
                continue;
            };
            let Ok(host_bytes) = fs::read(host_exe) else {
                continue;
            };
            if prepare_dst().is_err() {
                continue;
            }
            // Startup can revisit migration after removal or a partial install.
            // Only fill missing files. Never adopt a different renderer as stock.
            let renderer = dst.join("D3D8.dll");
            if is_real_file(&renderer) {
                if verify_file_sha256_hex(&renderer, expected_d3d8_sha256).is_err() {
                    continue;
                }
            } else if publish_graphics_file(&renderer, &dll_bytes).is_err() {
                continue;
            }
            let src_cpl = src.join("dgVoodooCpl.exe");
            let dst_cpl = dst.join("dgVoodooCpl.exe");
            if !is_real_file(&dst_cpl) && is_real_file(&src_cpl)
                && let Ok(cpl_bytes) = fs::read(&src_cpl)
                && sha256_hex(&cpl_bytes).eq_ignore_ascii_case(expected_cpl_sha256)
            {
                let _ = publish_graphics_file(&dst_cpl, &cpl_bytes);
            }
            let src_stock = src.join("dgVoodoo.conf.stock");
            // A changed comment or an unrelated key still belongs to the player.
            // Never teach Reset to restore custom values.
            let stock_ref = is_real_file(&src_stock)
                .then(|| read_text_ini(&src_stock).ok())
                .flatten()
                .filter(|text| is_seed(text.as_bytes(), seeds));
            let (conf_out, default_out) = if is_seed(&conf_bytes, seeds) {
                let tuned = baseline(&String::from_utf8_lossy(&conf_bytes));
                (tuned.as_bytes().to_vec(), tuned)
            } else {
                let default = stock_ref.as_deref().map(baseline)
                    .unwrap_or_else(|| FALLBACK_TUNED_DG_DEFAULT_CONF.to_owned());
                (conf_bytes, default)
            };
            let config = dst.join("dgVoodoo.conf");
            if !is_real_file(&config) && publish_graphics_file(&config, &conf_out).is_err() {
                continue;
            }
            let default = dst.join("dgVoodoo.default.conf");
            if !is_real_file(&default) {
                let _ = publish_graphics_file(&default, default_out.as_bytes());
            }
            let dst_host = dst.join("pol.exe");
            if write_host_exe_resilient(&dst_host, &host_bytes).is_err() {
                continue;
            }
            break;
        }
    }

    let v1_reshade = v1_root.join("Runtime").join("reshade");
    if v1_reshade.is_dir() {
        let src_dxgi = v1_reshade.join("dxgi.dll");
        let src_ini = v1_reshade.join("ReShade.ini");
        let src_shaders = v1_reshade.join("reshade-shaders");
        let has_any = src_dxgi.is_file() || src_ini.is_file() || src_shaders.is_dir();
        if has_any && prepare_dst().is_ok() {
            // Only the copy being imported inherits the v1 setting. Existing
            // DXGI or D3D11 proxies belong to the player's current installation.
            if is_real_file(&src_dxgi)
                && ["dxgi.dll", "dxgi.dll.disabled", "d3d11.dll", "d3d11.dll.disabled"]
                    .iter()
                    .all(|name| {
                        fs::symlink_metadata(join_case_insensitive(&dst, name.as_ref()))
                            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    })
                && let Ok(bytes) = fs::read(&src_dxgi)
            {
                let name = if reshade_enabled { "dxgi.dll" } else { "dxgi.dll.disabled" };
                let _ = publish_graphics_file(&dst.join(name), &bytes);
            }
            let ini = join_case_insensitive(&dst, "ReShade.ini".as_ref());
            if is_real_file(&src_ini)
                && fs::symlink_metadata(&ini).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                && let Ok(bytes) = fs::read(&src_ini)
            {
                let _ = publish_graphics_file(&ini, &bytes);
            }
            let shaders = join_case_insensitive(&dst, "reshade-shaders".as_ref());
            if crate::util::is_real_dir(&src_shaders) && fs::create_dir(&shaders).is_ok() {
                let opts = TreeCopyOpts {
                    max_depth: MAX_COPY_DEPTH,
                    reject_src_symlinks: false,
                    ignore_io_errors: true,
                    ..TreeCopyOpts::default()
                };
                let _ = copy_tree_with(
                    &src_shaders,
                    &shaders,
                    &opts,
                    |_, dst_path, is_dir| {
                        if is_dir || !dst_path.exists() {
                            TreeCopyAction::Copy
                        } else {
                            TreeCopyAction::Skip
                        }
                    },
                );
            }
        }
    }

    !already_installed && dgvoodoo_installed(&dst)
}

