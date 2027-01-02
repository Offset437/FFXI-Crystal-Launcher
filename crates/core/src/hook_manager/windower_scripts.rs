//! Windower 4 `settings.xml` (`<autoload>`, `<profile>` display sync) and recursive
//! `scripts/init.txt` / `<initcommand>` order-preserving parser & editor.

use super::xml::{
    decode_xml_entities, ensure_one_time_orig_backup, escape_xml, read_bounded_utf8,
    save_checked_config,
};
use super::{
    first_script_arg, is_safe_hook_item_name, resolve_confined_script, strip_dll_suffix_ci,
    HookItemKind, WindowerProfileDisplay,
};
use crate::tool_updates::{find_case_insensitive_dir, find_case_insensitive_file};
use crate::util::{
    canonicalize_with_tail_no_symlink, case_conflict, is_real_dir, is_real_file,
};
use crystal_ipc::windower_xml::{self, AutoloadNode};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(super) const MAX_SETTINGS_BYTES: u64 = 4 * 1024 * 1024;
const MAX_INIT_SCRIPT_BYTES: usize = 1024 * 1024;
const MAX_INIT_SCRIPT_DEPTH: usize = 8;
pub(super) static SETTINGS_LOCK: Mutex<()> = Mutex::new(());

pub(super) fn is_safe_profile_name(name: &str) -> bool {
    name.len() <= 64
        && !name.contains(['<', '>', '"', '\'', '&', '/', '\\', '\0'])
        && !name.chars().any(char::is_control)
}

pub(super) struct WindowerSettings {
    path: PathBuf,
    pub(super) xml: String,
    existed: bool,
}

impl WindowerSettings {
    // SETTINGS_LOCK coordinates Crystal's own writers. Windower and an editor may
    // still save or remove the file, including during a Windows sharing violation.
    pub(super) fn save(&self, updated: &str) -> Result<(), String> {
        let before = self.existed.then_some(self.xml.as_bytes());
        save_checked_config(&self.path, before, updated.as_bytes()).map_err(|_| {
            "Could not save Windower settings.xml. Check for changes or a read-only file.".into()
        })
    }
}

pub(super) fn load_or_seed_settings_xml(windower_dir: &Path) -> Result<WindowerSettings, String> {
    if !is_real_dir(windower_dir) {
        return Err("Windower 4 folder was not found.".into());
    }
    let path = find_case_insensitive_file(windower_dir, "settings.xml")
        .unwrap_or_else(|| windower_dir.join("settings.xml"));
    if case_conflict(&path).unwrap_or(true) {
        return Err("Could not identify a unique Windower settings.xml.".into());
    }
    ensure_one_time_orig_backup(&path)?;
    if is_real_file(&path) {
        let xml = read_bounded_utf8(&path, MAX_SETTINGS_BYTES)
            .ok_or_else(|| "Could not read Windower settings.xml.".to_string())?;
        Ok(WindowerSettings {
            path,
            xml,
            existed: true,
        })
    } else {
        Ok(WindowerSettings {
            path,
            existed: false,
            xml: concat!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n<settings>\r\n",
                "  <launcher>\r\n    <branch>stable</branch>\r\n  </launcher>\r\n  <autoload>\r\n  </autoload>\r\n",
                "  <profile name=\"\">\r\n    <consolekey>Insert</consolekey>\r\n    <uiscale>1</uiscale>\r\n  </profile>\r\n</settings>\r\n"
            )
            .to_string(),
        })
    }
}

/// Parse Windower 4 `<profile>` display override fields (`width`, `height`, `windowmode`,
/// `uiscale`, `uiwidth`, `uiheight`) with default-profile inheritance for cached diagnostics.
pub fn parse_windower_profile_displays(windower_dir: &Path) -> Vec<WindowerProfileDisplay> {
    let Some(xml) = find_case_insensitive_file(windower_dir, "settings.xml")
        .and_then(|p| read_bounded_utf8(&p, MAX_SETTINGS_BYTES))
    else {
        return Vec::new();
    };
    let apply_body = |base: &mut WindowerProfileDisplay, body: &windower_xml::Profile<'_>| {
        // An explicit zero clears an inherited fixed dimension. An omitted tag inherits it.
        for (tag, axis) in [
            ("width", &mut base.width),
            ("height", &mut base.height),
            ("uiwidth", &mut base.ui_width),
            ("uiheight", &mut base.ui_height),
        ] {
            if let Some(value) = body.value(tag).and_then(|s| s.parse::<i32>().ok()) {
                *axis = (value > 0).then_some(value as u32);
            }
        }
        if let Some(v) = body
            .value("uiscale")
            .and_then(|s| s.parse::<f32>().ok())
            .filter(|v| v.is_finite())
        {
            base.ui_scale = v.clamp(0.5, 4.0);
        }
        if let Some(mode) = body.value("windowmode").filter(|s| !s.is_empty()) {
            let canonical = match mode.to_ascii_lowercase().as_str() {
                "fullscreen" => "Fullscreen",
                "borderless" | "borderlesswindowed" => "Borderless",
                _ => "Windowed",
            };
            base.window_mode = Some(canonical.into());
        }
    };
    let mut default_prof = WindowerProfileDisplay::default();
    let mut raw_named = Vec::<(String, _)>::new();
    let view = windower_xml::parse(&xml).unwrap_or_default();
    for body in &view.profiles {
        let name = decode_xml_entities(body.name());
        if name.is_empty() {
            apply_body(&mut default_prof, body);
        } else if !raw_named.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)) {
            raw_named.push((name, body));
        }
    }
    let mut out = Vec::with_capacity(1 + raw_named.len());
    out.push(default_prof.clone());
    for (name, body) in raw_named {
        let mut p = WindowerProfileDisplay {
            name,
            ..default_prof.clone()
        };
        apply_body(&mut p, body);
        out.push(p);
    }
    out
}

pub(super) fn extract_default_init_command(raw_xml: &str) -> Option<String> {
    default_init(&windower_xml::parse(raw_xml).ok()?)
}

fn default_init(block: &windower_xml::Settings<'_>) -> Option<String> {
    let profile = block.profiles.iter().find(|p| p.name().is_empty())?;
    let text = super::xml::strip_xml_comments(profile.value("initcommand")?);
    (!text.contains('<'))
        .then(|| decode_xml_entities(&text))
        .filter(|s| !s.is_empty())
}

/// Strip Windower `//` comments outside double-quoted strings, treating `//` as a comment only at
/// line start or immediately after ASCII whitespace (so URLs like `https://...` and quoted
/// commands like `bind ^t "input //gs c toggle"` stay intact, matching host `windower_init.rs`).
fn strip_windower_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quotes = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if !in_quotes
            && bytes[i] == b'/'
            && bytes.get(i + 1) == Some(&b'/')
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
        {
            return &line[..i];
        }
        i += 1;
    }
    line
}

/// Split a Windower script line on `;` separators strictly outside double-quoted strings so
/// `bind ^r "lua unload gearswap; lua load gearswap"` remains a single statement.
fn split_windower_statements(code: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut start = 0usize;
    for (i, &b) in code.as_bytes().iter().enumerate() {
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if b == b';' && !in_quotes {
            out.push(&code[start..i]);
            start = i + 1;
        }
    }
    out.push(&code[start..]);
    out
}

fn parse_windower_script_text(
    text: &str,
    scripts_ctx: Option<(&Path, &Path)>,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    bytes_read: &mut usize,
    plugins: &mut Vec<String>,
    addons: &mut Vec<String>,
) {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    for line in text.lines() {
        let code = strip_windower_line_comment(line).trim();
        for stmt in split_windower_statements(code) {
            let stmt = stmt.trim();
            if stmt.is_empty() {
                continue;
            }
            let mut toks = stmt.split_ascii_whitespace();
            match (toks.next(), toks.next(), toks.next()) {
                (Some(c), Some(n), _) if c.eq_ignore_ascii_case("load") => {
                    let clean = strip_dll_suffix_ci(n.trim_matches(['"', '\'']))
                        .to_ascii_lowercase();
                    if is_safe_hook_item_name(&clean) && !plugins.contains(&clean) {
                        plugins.push(clean);
                    }
                }
                (Some(c), Some(s), Some(n))
                    if c.eq_ignore_ascii_case("lua")
                        && (s.eq_ignore_ascii_case("l")
                            || s.eq_ignore_ascii_case("load")
                            || s.eq_ignore_ascii_case("r")
                            || s.eq_ignore_ascii_case("reload")) =>
                {
                    let clean = n.trim_matches(['"', '\'']).to_ascii_lowercase();
                    if is_safe_hook_item_name(&clean) && !addons.contains(&clean) {
                        addons.push(clean);
                    }
                }
                (Some(c), Some(s), _)
                    if depth < MAX_INIT_SCRIPT_DEPTH
                        && (c.eq_ignore_ascii_case("exec")
                            || (c.eq_ignore_ascii_case("input")
                                && s.eq_ignore_ascii_case("/exec"))) =>
                {
                    let Some((sdir, cdir)) = scripts_ctx else {
                        continue;
                    };
                    let after_cmd = if c.eq_ignore_ascii_case("exec") {
                        &stmt[c.len()..]
                    } else {
                        let tail = stmt[c.len()..].trim_start();
                        &tail[s.len()..]
                    };
                    let Some(target) = first_script_arg(after_cmd, &[]) else {
                        continue;
                    };
                    let Some(canon_file) = resolve_confined_script(sdir, cdir, &target) else {
                        continue;
                    };
                    if !visited.insert(canon_file.clone()) {
                        continue;
                    }
                    let remaining = MAX_INIT_SCRIPT_BYTES.saturating_sub(*bytes_read);
                    if remaining == 0 {
                        continue;
                    }
                    if let Some(sub_text) = read_bounded_utf8(&canon_file, remaining as u64) {
                        *bytes_read = bytes_read.saturating_add(sub_text.len());
                        parse_windower_script_text(
                            &sub_text,
                            scripts_ctx,
                            depth + 1,
                            visited,
                            bytes_read,
                            plugins,
                            addons,
                        );
                    }
                }
                _ => {}
            }
        }
    }
}

/// Parse Windower `<initcommand>` + `scripts/init.txt` + confined recursive `exec <sub.txt>`
/// (max depth 8, cycle-checked, 1 MiB cap), returning ordered deduplicated `(plugins, addons)`.
pub fn parse_windower_init_scripts(
    windower_dir: &Path,
    init_command: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let (mut plugins, mut addons) = (Vec::new(), Vec::new());
    let (mut visited, mut bytes_read) = (HashSet::new(), 0usize);
    let scripts_dir = find_case_insensitive_dir(windower_dir, "scripts");
    let canon_scripts = scripts_dir
        .as_deref()
        .and_then(|d| canonicalize_with_tail_no_symlink(d).ok());
    let ctx = scripts_dir.as_deref().zip(canon_scripts.as_deref());

    if let Some(cmd) = init_command.map(str::trim).filter(|s| !s.is_empty()) {
        parse_windower_script_text(
            cmd,
            ctx,
            0,
            &mut visited,
            &mut bytes_read,
            &mut plugins,
            &mut addons,
        );
    }
    if let Some((sdir, cdir)) = ctx
        && let Some(init_file) = find_case_insensitive_file(sdir, "init.txt")
        && let Ok(canon_init) = canonicalize_with_tail_no_symlink(&init_file)
        && canon_init.starts_with(cdir)
        && visited.insert(canon_init.clone())
    {
        let remaining = MAX_INIT_SCRIPT_BYTES.saturating_sub(bytes_read);
        if remaining > 0
            && let Some(text) = read_bounded_utf8(&canon_init, remaining as u64)
        {
            bytes_read = bytes_read.saturating_add(text.len());
            parse_windower_script_text(
                &text,
                Some((sdir, cdir)),
                0,
                &mut visited,
                &mut bytes_read,
                &mut plugins,
                &mut addons,
            );
        }
    }
    (plugins, addons)
}

/// Returns `true` if Windower's `<initcommand>` or `scripts/init.txt` (including `exec` sub-scripts)
/// already loads `name` of `kind`.
pub fn windower_init_loads_item(windower_dir: &Path, kind: HookItemKind, name: &str) -> bool {
    let raw_settings = find_case_insensitive_file(windower_dir, "settings.xml")
        .and_then(|p| read_bounded_utf8(&p, MAX_SETTINGS_BYTES))
        .unwrap_or_default();
    let init_cmd = extract_default_init_command(&raw_settings);
    let (init_plugins, init_addons) = parse_windower_init_scripts(windower_dir, init_cmd.as_deref());
    let target = name.to_ascii_lowercase();
    match kind {
        HookItemKind::Plugin => init_plugins.iter().any(|p| p == &target),
        HookItemKind::Addon => init_addons.iter().any(|a| a == &target),
        HookItemKind::PolPlugin => false,
    }
}

pub(super) fn parse_autoload_ordered(raw_settings: &str) -> (Vec<String>, Vec<String>) {
    let (mut auto_plugins, mut auto_addons) = (Vec::new(), Vec::new());
    if let Ok(block) = windower_xml::parse(raw_settings) {
        for node in block.nodes {
            let (items, name) = match node {
                AutoloadNode::Plugin(name, _) => (&mut auto_plugins, name),
                AutoloadNode::Addon(name, _) => (&mut auto_addons, name),
                AutoloadNode::Verbatim(_) => continue,
            };
            let low = name.to_ascii_lowercase();
            if !items.contains(&low) {
                items.push(low);
            }
        }
    }
    (auto_plugins, auto_addons)
}

/// Return `(init_txt_count, removable_overlap_count)` across Windower's `settings.xml` + `scripts/init.txt`.
pub fn windower_init_and_overlap_counts(windower_dir: &Path) -> (usize, usize) {
    let raw_settings = find_case_insensitive_file(windower_dir, "settings.xml")
        .and_then(|p| read_bounded_utf8(&p, MAX_SETTINGS_BYTES))
        .unwrap_or_default();
    let (auto_plugins, auto_addons) = parse_autoload_ordered(&raw_settings);
    let init_cmd = extract_default_init_command(&raw_settings);
    let (init_plugins, init_addons) = parse_windower_init_scripts(windower_dir, init_cmd.as_deref());
    let init_count = init_plugins.len() + init_addons.len();
    let remaining_addons = auto_addons.iter().filter(|a| !init_addons.contains(a)).count();
    let overlap_addons = auto_addons.len() - remaining_addons;
    let overlap_plugins = auto_plugins
        .iter()
        .filter(|p| init_plugins.contains(p) && !(remaining_addons > 0 && p.as_str() == "luacore"))
        .count();
    (init_count, overlap_plugins + overlap_addons)
}

fn read_autoload(raw: &str) -> Result<windower_xml::Settings<'_>, &'static str> {
    let block = windower_xml::parse(raw)?;
    if block.duplicate_autoload {
        return Err("Multiple Windower autoload sections. No settings were changed.");
    }
    Ok(block)
}

fn splice_autoload_block(
    raw_xml: &str,
    block: &windower_xml::Settings<'_>,
    nl: &str,
) -> String {
    let mut body = String::new();
    for node in &block.nodes {
        body.push_str(nl);
        body.push_str("    ");
        match node {
            AutoloadNode::Plugin(p, "") => {
                body.push_str(&format!("<plugin>{}</plugin>", escape_xml(p)))
            }
            AutoloadNode::Addon(a, "") => {
                body.push_str(&format!("<addon>{}</addon>", escape_xml(a)))
            }
            AutoloadNode::Verbatim(raw)
            | AutoloadNode::Plugin(_, raw)
            | AutoloadNode::Addon(_, raw) => body.push_str(raw),
        }
    }
    body.push_str(nl);
    body.push_str("  ");
    if let Some(sp) = block.span {
        if !sp.self_closing {
            return format!(
                "{}{body}{}",
                &raw_xml[..sp.header_end],
                &raw_xml[sp.inner_end..]
            );
        }
        let expanded = expand_empty_tag(raw_xml, sp, &body);
        return format!(
            "{}{expanded}{}",
            &raw_xml[..sp.open_start],
            &raw_xml[sp.close_end..]
        );
    }
    let (head, tail) = raw_xml.split_at(block.insert_at);
    format!("{head}{nl}  <autoload>{body}</autoload>{tail}")
}

/// Toggle `<plugin>` or `<addon>` inside `<autoload>` in Windower's `settings.xml`,
/// preserving inline `<!-- ... -->` comments and existing entry order in place.
pub fn toggle_windower_autoload(
    windower_dir: &Path,
    kind: HookItemKind,
    name: &str,
    enable: bool,
) -> Result<(), String> {
    if kind == HookItemKind::PolPlugin {
        return Err("Windower 4 does not use POL plugins.".into());
    }
    if !is_safe_hook_item_name(name) {
        return Err("Invalid Windower item name.".into());
    }
    let _guard = SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let settings = load_or_seed_settings_xml(windower_dir)?;
    let raw_xml = &settings.xml;
    let nl = if raw_xml.contains("\r\n") { "\r\n" } else { "\n" };

    let mut block = read_autoload(raw_xml)?;
    let nodes = &mut block.nodes;
    let has_any_addon = nodes.iter().any(|n| matches!(n, AutoloadNode::Addon(_, _)));
    if kind == HookItemKind::Plugin && name.eq_ignore_ascii_case("LuaCore") && !enable && has_any_addon
    {
        return Err("Cannot disable LuaCore while Windower addons are enabled.".into());
    }
    match (kind, enable) {
        (HookItemKind::Plugin, true) => {
            if !nodes
                .iter()
                .any(|n| matches!(n, AutoloadNode::Plugin(p, _) if p.eq_ignore_ascii_case(name)))
            {
                let ins = nodes
                    .iter()
                    .rposition(|n| matches!(n, AutoloadNode::Plugin(_, _)))
                    .map(|i| i + 1)
                    .or_else(|| {
                        nodes
                            .iter()
                            .position(|n| matches!(n, AutoloadNode::Addon(_, _)))
                    })
                    .unwrap_or(nodes.len());
                nodes.insert(ins, AutoloadNode::Plugin(name, ""));
            }
        }
        (HookItemKind::Plugin, false) => {
            nodes.retain(
                |n| !matches!(n, AutoloadNode::Plugin(p, _) if p.eq_ignore_ascii_case(name)),
            );
        }
        (HookItemKind::Addon, true) => {
            if !nodes
                .iter()
                .any(|n| matches!(n, AutoloadNode::Plugin(p, _) if p.eq_ignore_ascii_case("LuaCore")))
            {
                let ins = nodes
                    .iter()
                    .position(|n| {
                        matches!(n, AutoloadNode::Plugin(_, _) | AutoloadNode::Addon(_, _))
                    })
                    .unwrap_or(0);
                nodes.insert(ins, AutoloadNode::Plugin("LuaCore", ""));
            }
            if !nodes
                .iter()
                .any(|n| matches!(n, AutoloadNode::Addon(a, _) if a.eq_ignore_ascii_case(name)))
            {
                nodes.push(AutoloadNode::Addon(name, ""));
            }
        }
        (HookItemKind::Addon, false) => {
            nodes.retain(
                |n| !matches!(n, AutoloadNode::Addon(a, _) if a.eq_ignore_ascii_case(name)),
            );
        }
        _ => {}
    }

    let updated = splice_autoload_block(raw_xml, &block, nl);
    settings.save(&updated)
}

/// Move a `<plugin>` or `<addon>` up or down one slot within Windower `<autoload>`, preserving
/// inline comments and all other tags in place.
pub fn reorder_windower_autoload(
    windower_dir: &Path,
    kind: HookItemKind,
    name: &str,
    move_up: bool,
) -> Result<(), String> {
    if kind == HookItemKind::PolPlugin {
        return Err("Windower 4 does not use POL plugins.".into());
    }
    if !is_safe_hook_item_name(name) {
        return Err("Invalid Windower item name.".into());
    }
    let _guard = SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let settings = load_or_seed_settings_xml(windower_dir)?;
    let raw_xml = &settings.xml;
    let nl = if raw_xml.contains("\r\n") { "\r\n" } else { "\n" };

    let mut block = read_autoload(raw_xml)?;
    if block.nodes.is_empty() {
        return Ok(());
    }
    let (init_plugins, init_addons) =
        parse_windower_init_scripts(windower_dir, default_init(&block).as_deref());
    let init_set = match kind {
        HookItemKind::Plugin => &init_plugins,
        HookItemKind::Addon => &init_addons,
        HookItemKind::PolPlugin => unreachable!(),
    };
    let nodes = &mut block.nodes;
    let same_kind: Vec<usize> = nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| match (kind, n) {
            (HookItemKind::Plugin, AutoloadNode::Plugin(s, _))
            | (HookItemKind::Addon, AutoloadNode::Addon(s, _)) => {
                is_safe_hook_item_name(s) && !init_set.iter().any(|x| x.eq_ignore_ascii_case(s))
            }
            _ => false,
        })
        .map(|(i, _)| i)
        .collect();
    let Some(pos) = same_kind.iter().position(|&idx| match &nodes[idx] {
        AutoloadNode::Plugin(s, _) | AutoloadNode::Addon(s, _) => s.eq_ignore_ascii_case(name),
        AutoloadNode::Verbatim(_) => false,
    }) else {
        return Ok(());
    };
    let swap_with = if move_up {
        pos.checked_sub(1)
    } else if pos + 1 < same_kind.len() {
        Some(pos + 1)
    } else {
        None
    };
    let Some(other_pos) = swap_with else {
        return Ok(());
    };
    nodes.swap(same_kind[pos], same_kind[other_pos]);
    let updated = splice_autoload_block(raw_xml, &block, nl);
    settings.save(&updated)
}

/// Remove `<plugin>` / `<addon>` entries from `<autoload>` that are already loaded by
/// `<initcommand>` or `scripts/init.txt`, keeping `LuaCore` if any non-`init.txt` addon remains
/// in `<autoload>`. Returns the number of duplicate entries removed.
pub fn clean_windower_init_duplicates(windower_dir: &Path) -> Result<usize, String> {
    let _guard = SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let settings = load_or_seed_settings_xml(windower_dir)?;
    let raw_xml = &settings.xml;
    let nl = if raw_xml.contains("\r\n") { "\r\n" } else { "\n" };
    let mut block = read_autoload(raw_xml)?;
    if block.nodes.is_empty() {
        return Ok(0);
    }
    let (init_plugins, init_addons) =
        parse_windower_init_scripts(windower_dir, default_init(&block).as_deref());
    let nodes = &mut block.nodes;
    let remaining_addons = nodes
        .iter()
        .filter(|n| matches!(n, AutoloadNode::Addon(a, _) if !init_addons.contains(&a.to_ascii_lowercase())))
        .count();
    let keep_luacore = remaining_addons > 0;
    let before = nodes.len();
    nodes.retain(|n| match n {
        AutoloadNode::Addon(a, _) => !init_addons.contains(&a.to_ascii_lowercase()),
        AutoloadNode::Plugin(p, _) => {
            let low = p.to_ascii_lowercase();
            !init_plugins.contains(&low) || (keep_luacore && low == "luacore")
        }
        AutoloadNode::Verbatim(_) => true,
    });
    let removed = before.saturating_sub(nodes.len());
    if removed == 0 {
        return Ok(0);
    }
    let updated = splice_autoload_block(raw_xml, &block, nl);
    settings.save(&updated)?;
    Ok(removed)
}

/// Rename `<profile name="old_name">` in place to `new_name`, preserving all child tags
/// (`<width>`, `<height>`, `<windowmode>`, `<initcommand>`, `<uiwidth>`, `<supersampling>`, etc.)
/// and comments. Rejects renaming onto the default profile or colliding with another existing name.
pub(super) fn rename_profile_in_place(
    raw_xml: &str,
    old_name: &str,
    new_name: &str,
) -> Result<String, String> {
    if old_name.is_empty() {
        return Err("Cannot rename Windower's default profile.".into());
    }
    if new_name.is_empty() {
        return Err("Cannot rename a Windower profile to the default profile.".into());
    }
    let view = windower_xml::parse(raw_xml)?;
    if !old_name.eq_ignore_ascii_case(new_name) && find_profile(&view, new_name)?.is_some() {
        return Err(format!("Windower profile '{new_name}' already exists."));
    }
    let range = find_profile(&view, old_name)?
        .and_then(|p| p.name_range())
        .ok_or_else(|| format!("Windower profile '{old_name}' was not found."))?;
    let mut updated = raw_xml.to_owned();
    updated.replace_range(range, &escape_xml(new_name));
    Ok(updated)
}

pub(super) fn find_profile<'s, 'a>(
    view: &'s windower_xml::Settings<'a>,
    name: &str,
) -> Result<Option<&'s windower_xml::Profile<'a>>, String> {
    let mut found = view
        .profiles
        .iter()
        .filter(|p| decode_xml_entities(p.name()).eq_ignore_ascii_case(name));
    let first = found.next();
    if found.next().is_some() {
        return Err("Multiple matching Windower profiles. No settings were changed.".into());
    }
    Ok(first)
}

fn expand_empty_tag(xml: &str, sp: windower_xml::TagSpan, text: &str) -> String {
    let header = xml[sp.open_start..sp.header_end - 1]
        .trim_end()
        .trim_end_matches('/')
        .trim_end();
    let tag = header[1..].split_ascii_whitespace().next().unwrap_or("");
    format!("{header}>{text}</{tag}>")
}

pub(super) fn upsert_profile_fields(
    raw_xml: &str,
    pname: &str,
    fields: &[(&str, String)],
    nl: &str,
) -> Result<String, String> {
    let view = windower_xml::parse(raw_xml)?;
    let mut updated = raw_xml.to_owned();
    let Some(profile) = find_profile(&view, pname)? else {
        let end = view.profiles_end.unwrap_or(view.settings_end);
        let indent = if view.profiles_end.is_some() {
            "    "
        } else {
            "  "
        };
        let mut block = format!("{indent}<profile name=\"{}\">{nl}", escape_xml(pname));
        for (k, v) in fields {
            block.push_str(&format!("{indent}  <{k}>{v}</{k}>{nl}"));
        }
        block.push_str(&format!("{indent}</profile>{nl}"));
        let at = raw_xml[..end].trim_end_matches([' ', '\t']).len();
        updated.insert_str(at, &block);
        return Ok(updated);
    };

    let mut missing = String::new();
    let mut edits = Vec::new();
    let block = profile.span;
    for (key, value) in fields {
        let mut matches = profile
            .fields
            .iter()
            .filter(|(tag, _)| tag.eq_ignore_ascii_case(key));
        let Some((_, sp)) = matches.next() else {
            missing.push_str(&format!("{nl}    <{key}>{value}</{key}>"));
            continue;
        };
        if matches.next().is_some() || raw_xml[sp.header_end..sp.inner_end].contains('<') {
            return Err(format!(
                "Custom or duplicate Windower <{key}> setting. No changes were made."
            ));
        }
        if sp.self_closing {
            edits.push((
                sp.open_start..sp.close_end,
                expand_empty_tag(raw_xml, *sp, value),
            ));
        } else {
            edits.push((sp.header_end..sp.inner_end, value.clone()));
        }
    }
    if block.self_closing {
        missing.push_str(&format!("{nl}  "));
        updated.replace_range(
            block.open_start..block.close_end,
            &expand_empty_tag(raw_xml, block, &missing),
        );
    } else {
        if !missing.is_empty() {
            let at = raw_xml[..block.inner_end].trim_end().len();
            if at == block.inner_end {
                missing.push_str(&format!("{nl}  "));
            }
            updated.insert_str(at, &missing);
        }
        // Apply from the end so every range still addresses the original bytes.
        edits.sort_unstable_by_key(|(r, _)| std::cmp::Reverse(r.start));
        for (range, text) in edits {
            updated.replace_range(range, &text);
        }
    }
    Ok(updated)
}

/// Sync Crystal's display resolution (`0001`/`0002`) and window mode (`0034`) into a Windower 4
/// `<profile name="...">` inside `settings.xml`, preserving all other profile tags & comments.
pub fn sync_windower_profile_display(
    windower_dir: &Path,
    profile_name: &str,
    width: u32,
    height: u32,
    mode_0034: u32,
) -> Result<(), String> {
    let pname = profile_name.trim();
    if !is_safe_profile_name(pname) {
        return Err("Invalid Windower profile name.".into());
    }
    let _guard = SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let settings = load_or_seed_settings_xml(windower_dir)?;
    let raw_xml = &settings.xml;
    let nl = if raw_xml.contains("\r\n") { "\r\n" } else { "\n" };
    let wmode = match mode_0034 {
        0 => "Fullscreen",
        2 | 3 => "Borderless",
        _ => "Windowed",
    };
    let fields = [
        ("width", width.max(640).to_string()),
        ("height", height.max(480).to_string()),
        ("windowmode", wmode.to_string()),
    ];
    let updated = upsert_profile_fields(raw_xml, pname, &fields, nl)?;
    settings.save(&updated)
}
