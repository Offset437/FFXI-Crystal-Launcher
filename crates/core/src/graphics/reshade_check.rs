//! Read the configured preset. Never run shaders or follow paths outside the wrapper.

use super::{entries, read_text_ini, wrapper_file};
use crate::util::split_safe_rel_path;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReShadeFiles {
    #[default]
    Unchecked,
    NoPreset,
    MissingPreset,
    NoTechniques,
    NoShaders,
    MissingShader,
    /// Source files exist. Only the in-game overlay can confirm compilation and activation.
    SourcesFound,
}

#[derive(Clone, Debug, Default)]
pub struct ReShadePreset {
    pub name: Option<String>,
    pub files: ReShadeFiles,
    pub startup_override: bool,
}

impl ReShadePreset {
    pub(crate) fn inspect(dir: &Path) -> Self {
        if dir.parent().and_then(local_dir) != Some(true) || local_dir(dir) != Some(true) {
            return Self::default();
        }
        let Ok(ini) = wrapper_file(dir, "ReShade.ini") else {
            return Self::default();
        };
        let Some(text) = (match local_file(&ini) {
            Some(true) => read_text_ini(&ini).ok(),
            Some(false) => Some(String::new()),
            None => None,
        }) else {
            return Self::default();
        };
        let keys = entries(text.trim_start_matches('\u{feff}'));
        let general = |key: &str| {
            keys.iter()
                .rev()
                .find(|(s, k, _)| s.eq_ignore_ascii_case("GENERAL") && k.eq_ignore_ascii_case(key))
                .map(|(_, _, v)| *v)
        };
        // ReShade honors a startup override before the last overlay selection.
        // Keep both settings intact, including when the player imports another preset.
        let startup = general("StartupPresetPath")
            .map(|p| p.trim_matches('"'))
            .filter(|p| !p.is_empty());
        let selected = startup
            .or_else(|| general("PresetPath"))
            .unwrap_or_default()
            .trim_matches('"');
        let selected = if selected.is_empty() {
            let Ok(fallback) = wrapper_file(dir, "ReShadePreset.ini") else {
                return Self::default();
            };
            match local_file(&fallback) {
                Some(true) => "ReShadePreset.ini",
                Some(false) => {
                    return Self {
                        files: ReShadeFiles::NoPreset,
                        ..Self::default()
                    };
                }
                None => return Self::default(),
            }
        } else {
            selected
        };
        let name = selected
            .rsplit(['/', '\\'])
            .next()
            .filter(|n| {
                !n.is_empty()
                    && n.len() <= 255
                    && !n.chars().any(char::is_control)
                    && !n.contains(':')
            })
            .map(str::to_owned);
        let files = inspect_local(dir, selected, general("EffectSearchPaths")).unwrap_or_default();
        Self {
            name,
            files,
            startup_override: startup.is_some(),
        }
    }
}

// Distinguish a missing file from one we shouldn't inspect, including Windows junctions.
fn plain(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    !meta.is_symlink()
}

fn present(path: &Path, expected: fn(&fs::Metadata) -> bool) -> Option<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if plain(&meta) && expected(&meta) => Some(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(false),
        _ => None,
    }
}

fn local_dir(path: &Path) -> Option<bool> {
    present(path, fs::Metadata::is_dir)
}

fn local_file(path: &Path) -> Option<bool> {
    present(path, fs::Metadata::is_file)
}

// Unknown/custom layouts stay unverified. Only read files in the two supported preset locations.
fn inspect_local(dir: &Path, value: &str, effects: Option<&str>) -> Option<ReShadeFiles> {
    use ReShadeFiles::*;
    let (parents, name) = split_safe_rel_path(value, false).ok()?;
    if !name.to_ascii_lowercase().ends_with(".ini") || name.len() > 255 {
        return None;
    }
    let folder = match parents.as_slice() {
        [] => dir.to_owned(),
        [s] if s.eq_ignore_ascii_case("reshade-presets") => wrapper_file(dir, s).ok()?,
        _ => return None,
    };
    if !local_dir(&folder)? {
        return Some(MissingPreset);
    }
    let file = wrapper_file(&folder, &name).ok()?;
    if !local_file(&file)? {
        return Some(MissingPreset);
    }
    let text = read_text_ini(&file).ok()?;
    let keys = entries(text.trim_start_matches('\u{feff}'));
    let techniques = keys
        .iter()
        .rev()
        .find(|(s, k, _)| s.is_empty() && k.eq_ignore_ascii_case("Techniques"))
        .map(|(_, _, v)| *v)
        .unwrap_or_default();
    let mut active = techniques
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .peekable();
    if active.peek().is_none() {
        return Some(NoTechniques);
    }
    let search = effects?.replace('\\', "/");
    let recursive = search.eq_ignore_ascii_case("./reshade-shaders/Shaders/**");
    if !recursive && !search.eq_ignore_ascii_case("./reshade-shaders/Shaders") {
        return None;
    }
    let mut shaders = dir.to_owned();
    for segment in ["reshade-shaders", "Shaders"] {
        shaders = wrapper_file(&shaders, segment).ok()?;
        if !local_dir(&shaders)? {
            return Some(NoShaders);
        }
    }
    let mut names = HashMap::new();
    shader_names(&shaders, recursive, 0, &mut 512, &mut names)?;
    if names.is_empty() {
        return Some(NoShaders);
    }
    let mut complete = true;
    for technique in active {
        let Some((_, source)) = technique.rsplit_once('@') else {
            complete = false;
            continue;
        };
        let source = source.trim().to_ascii_lowercase();
        if !source.ends_with(".fx") || source.contains(['/', '\\', ':']) {
            complete = false;
        } else {
            match names.get(&source) {
                None => return Some(MissingShader),
                Some(1) => {}
                Some(_) => complete = false,
            }
        }
    }
    complete.then_some(SourcesFound)
}

// Bound startup work independently of the size of a player's shader collection.
fn shader_names(
    dir: &Path,
    recursive: bool,
    depth: usize,
    budget: &mut usize,
    names: &mut HashMap<String, usize>,
) -> Option<()> {
    if depth > 5 {
        return None;
    }
    for entry in fs::read_dir(dir).ok()? {
        *budget = budget.checked_sub(1)?;
        let entry = entry.ok()?;
        let meta = entry.metadata().ok()?;
        if !plain(&meta) {
            return None;
        } else if recursive && meta.is_dir() {
            shader_names(&entry.path(), recursive, depth + 1, budget, names)?;
        } else if meta.is_file() && meta.len() > 0 {
            let name = entry.file_name().to_str()?.to_ascii_lowercase();
            if name.ends_with(".fx") {
                *names.entry(name).or_default() += 1;
            }
        }
    }
    Some(())
}
