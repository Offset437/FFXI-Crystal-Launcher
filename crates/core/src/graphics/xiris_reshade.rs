//! User-selected ReShade for XIris. Only the 32-bit game process presents frames.
//! Never install a proxy beside the 64-bit helper or replace the D3D8 / D3D12 DLLs.

use super::{
    make_stage_dir, publish_graphics_file, replace_graphics_file,
    reshade::{move_reshade_proxy, reshade_proxy, stage_reshade_preset},
    wrapper_file, xiris_dir, xiris_installed,
};
use crate::installer::extract_zip_archive;
use crate::util::{
    check_zip_archive_safe, create_dirs_confined, hex_lower, is_real_file, is_valid_pe,
    pe32_export_names, reject_if_symlink,
    sha256_file_bounded, sha256_hex,
};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[cfg(test)]
#[path = "xiris_reshade_tests.rs"]
mod tests;

const MAX_BINARY_BYTES: u64 = 32 * 1024 * 1024;
const DEFAULT_INI: &str = "[GENERAL]\r\n\
    EffectSearchPaths=.\\reshade-shaders\\Shaders\\**\r\n\
    TextureSearchPaths=.\\reshade-shaders\\Textures\\**\r\n";
const CONFLICT: &str = "Existing DXGI files were left alone. Check the XIris folder.";
const INVALID_SOURCE: &str = "Choose the standard ReShade setup or a 32-bit ReShade DLL.";

pub use super::reshade::ReShadeState as XIrisReShadeState;

fn read_binary(path: &Path) -> io::Result<Vec<u8>> {
    if !is_real_file(path) {
        return Err(io::Error::other(INVALID_SOURCE));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_BINARY_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BINARY_BYTES {
        return Err(io::Error::other(INVALID_SOURCE));
    }
    Ok(bytes)
}

// The setup EXE contains an ordinary ZIP between the PE image and the signing
// certificate. Its central directory uses offsets relative to that ZIP. Do not
// execute the selected file or assume the first PK signature is the payload.
fn setup_zip(bytes: &[u8]) -> Option<&[u8]> {
    if !is_valid_pe(bytes) {
        return None;
    }
    let end = bytes.windows(4).rposition(|w| w == b"PK\x05\x06")?;
    let record = bytes.get(end..end + 22)?;
    let size = u32::from_le_bytes(record[12..16].try_into().ok()?) as usize;
    let offset = u32::from_le_bytes(record[16..20].try_into().ok()?) as usize;
    let start = end.checked_sub(size)?.checked_sub(offset)?;
    let zip = bytes.get(start..end + 22)?;
    (zip.starts_with(b"PK\x03\x04") && record[20..22] == [0, 0]).then_some(zip)
}

fn read_selected_dll(dir: &Path, source: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = read_binary(source)?;
    if source
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        let payload = setup_zip(&bytes).ok_or_else(|| io::Error::other(INVALID_SOURCE))?;
        let stage = make_stage_dir(dir)?;
        let zip = stage.path().join("ReShade.zip");
        let unpacked = stage.path().join("unpacked");
        fs::write(&zip, payload)?;
        check_zip_archive_safe(&zip, 2 * MAX_BINARY_BYTES)?;
        fs::create_dir(&unpacked)?;
        extract_zip_archive(&zip, &unpacked).map_err(io::Error::other)?;
        bytes = read_binary(&unpacked.join("ReShade32.dll"))?;
    }
    // Compatibility check only. The player chooses a trusted local download.
    let exports =
        pe32_export_names(&bytes, 1024).ok_or_else(|| io::Error::other(INVALID_SOURCE))?;
    if ![
        "CreateDXGIFactory2",
        "ReShadeVersion",
        "ReShadeCreateEffectRuntime",
    ]
    .iter()
    .all(|name| exports.contains(name))
    {
        return Err(io::Error::other(INVALID_SOURCE));
    }
    Ok(bytes)
}

fn wrapper(data_dir: &Path) -> io::Result<PathBuf> {
    let dir = xiris_dir(data_dir);
    reject_if_symlink(&data_dir.join("graphics"))?;
    if !xiris_installed(&dir) {
        return Err(io::Error::other("Install XIris first."));
    }
    Ok(dir)
}

fn dxgi_file(dir: &Path) -> io::Result<Option<(PathBuf, bool)>> {
    reshade_proxy(dir, false, CONFLICT)
}

fn installed_digest(path: &Path) -> io::Result<String> {
    let (hash, _) = sha256_file_bounded(path, Some(MAX_BINARY_BYTES))?;
    Ok(hex_lower(&hash))
}

fn managed_dll(dir: &Path, digest: Option<&str>) -> io::Result<Option<(PathBuf, bool)>> {
    let current = dxgi_file(dir)?;
    if let Some((path, _)) = &current {
        let expected = digest.ok_or_else(|| io::Error::other(CONFLICT))?;
        if installed_digest(path)? != expected {
            return Err(io::Error::other(CONFLICT));
        }
    }
    Ok(current)
}

pub(crate) fn xiris_reshade_state(data_dir: &Path, digest: Option<&str>) -> XIrisReShadeState {
    let Ok(dir) = wrapper(data_dir) else {
        return XIrisReShadeState::Missing;
    };
    match managed_dll(&dir, digest) {
        Ok(None) => XIrisReShadeState::Missing,
        Ok(Some((_, enabled))) => XIrisReShadeState::from_enabled(enabled),
        Err(_) => XIrisReShadeState::External,
    }
}

/// Preserve a disabled installation across manual updates. An existing manual
/// proxy can only be adopted when its bytes match the player's explicit choice.
pub(crate) fn install_xiris_reshade(
    data_dir: &Path,
    source: &Path,
    previous_digest: Option<&str>,
) -> io::Result<String> {
    let dir = wrapper(data_dir)?;
    let bytes = read_selected_dll(&dir, source)?;
    let digest = sha256_hex(&bytes);
    let target = match dxgi_file(&dir)? {
        Some((path, _)) => {
            let existing = installed_digest(&path)?;
            if existing != digest && Some(existing.as_str()) != previous_digest {
                return Err(io::Error::other(CONFLICT));
            }
            (existing != digest).then_some((path, true))
        }
        None => Some((dir.join("dxgi.dll"), false)),
    };

    let ini = wrapper_file(&dir, "ReShade.ini")?;
    if ini.try_exists()? {
        if !is_real_file(&ini) {
            return Err(io::Error::other("Check ReShade.ini in the XIris folder."));
        }
    } else {
        let shaders = wrapper_file(&dir, "reshade-shaders")?;
        for name in ["Shaders", "Textures"] {
            create_dirs_confined(&dir, &wrapper_file(&shaders, name)?)?;
        }
        publish_graphics_file(&ini, DEFAULT_INI.as_bytes())?;
    }
    if let Some((target, replacing)) = target {
        if replacing {
            // A player can change the proxy during preparation or a sharing violation.
            replace_graphics_file(&target, &bytes, || {
                Ok(managed_dll(&dir, previous_digest)?.is_some_and(|(path, _)| path == target))
            })?;
        } else {
            publish_graphics_file(&target, &bytes)?;
        }
    }
    Ok(digest)
}

pub(crate) fn toggle_xiris_reshade(data_dir: &Path, digest: Option<&str>) -> io::Result<()> {
    let dir = wrapper(data_dir)?;
    let (file, enabled) = managed_dll(&dir, digest)?.ok_or_else(|| io::Error::other(CONFLICT))?;
    move_reshade_proxy(file, !enabled)
}

pub(crate) fn apply_xiris_reshade_preset(
    data_dir: &Path,
    source: &Path,
    digest: Option<&str>,
) -> io::Result<()> {
    let dir = wrapper(data_dir)?;
    managed_dll(&dir, digest)?.ok_or_else(|| io::Error::other(CONFLICT))?;
    stage_reshade_preset(&dir, source, DEFAULT_INI, false).map(|_| ())
}
