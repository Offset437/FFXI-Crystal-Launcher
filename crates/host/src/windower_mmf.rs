//! Windower 4 `WindowerMMFSettingsHandler` shared-memory builder and `settings.xml` parser.
//!
//! Layout (`0xA4C4` = 42,180 bytes, UTF-16LE `ByValTStr` fields) matches Windower 4's
//! public `Launcher.Injector+Settings` binary contract read by `Hook.dll` on attachment.

use crate::win32_util::ensure_trailing_backslash;
use crate::windower_init::{
    ensure_windower_default_files, find_file_case_insensitive, scan_windower_init_loads,
    strip_dll_suffix,
};
use crystal_ipc::windower_xml::{self, AutoloadNode, Profile};
use crystal_ipc::{GraphicsWrapper, LaunchSpec, Region, ServerTarget};
use std::path::Path;

/// Exact binary contract for Windower 4's `"WindowerMMFSettingsHandler"` shared memory block.
#[repr(C, packed(4))]
pub struct WindowerSettingsMmf {
    pub profile_name: [u16; 256],       // +0x0000
    pub branch: [u16; 32],              // +0x0200
    pub launcher_version: [u16; 16],    // +0x0240
    pub hook_version: [u16; 16],        // +0x0260
    pub playonline_path: [u16; 4096],   // +0x0280
    pub ffxi_path: [u16; 4096],         // +0x2280
    pub windower_path: [u16; 4096],     // +0x4280
    pub console_key: [u16; 16],         // +0x6280
    pub region: u32,                    // +0x62A0 (0=JP, 1=US, 2=EU)
    pub width: i32,                     // +0x62A4
    pub height: i32,                    // +0x62A8
    pub ui_width: i32,                  // +0x62AC
    pub ui_height: i32,                 // +0x62B0
    pub x_position: i32,                // +0x62B4
    pub y_position: i32,                // +0x62B8
    pub fullscreen: u8,                 // +0x62BC
    pub borderless: u8,                 // +0x62BD
    pub always_enable_gamepad: u8,      // +0x62BE
    pub allow_win_key: u8,              // +0x62BF
    pub increase_account_limit: u8,     // +0x62C0
    pub enable_fast_login: u8,          // +0x62C1
    pub enable_background_activity: u8, // +0x62C2
    pub _pad: u8,                       // +0x62C3
    pub init_command: [u16; 4096],      // +0x62C4
    pub init_plugins: [u16; 256],       // +0x82C4
    pub init_addons: [u16; 4096],       // +0x84C4
}

#[cfg(test)]
pub const WINDOWER_MMF_SIZE: usize = 0xA4C4;

/// Global Windower 4 settings mapping name queried by `Hook.dll!OpenFileMappingA`.
pub const WINDOWER_MMF_GLOBAL_NAME: &str = "WindowerMMFSettingsHandler";
/// Global Windower 4 injection-complete event name opened by `Hook.dll!CreateEventA`.
pub const WINDOWER_SIGNAL_GLOBAL_NAME: &str = "windower.signal-injection";

/// Per-PID Windower settings MMF name used during lock-free parallel `Hook.dll` attach.
pub fn per_pid_mmf_name(pid: u32) -> String {
    format!("Local\\CrystalWindowerMmf::{pid}")
}

/// Per-PID Windower injection signal event name used during lock-free parallel `Hook.dll` attach.
pub fn per_pid_signal_name(pid: u32) -> String {
    format!("Local\\CrystalWindowerSig::{pid}")
}

/// Narrow `OpenFileMappingA` name redirect: rewrites ONLY exact `"WindowerMMFSettingsHandler"`
/// to this process's isolated `Local\CrystalWindowerMmf::{pid}` mapping.
pub fn open_file_mapping_a_redirect(raw_name: &str, pid: u32) -> Option<String> {
    (raw_name == WINDOWER_MMF_GLOBAL_NAME).then(|| per_pid_mmf_name(pid))
}

/// Narrow `CreateEventA` name redirect: rewrites ONLY exact `"windower.signal-injection"`
/// to this process's isolated `Local\CrystalWindowerSig::{pid}` event.
pub fn create_event_a_redirect(raw_name: &str, pid: u32) -> Option<String> {
    (raw_name == WINDOWER_SIGNAL_GLOBAL_NAME).then(|| per_pid_signal_name(pid))
}

/// Verify Microsoft's standard x86 hot-patch prologue (`5 × 0x90` or `5 × 0xCC` sled immediately
/// preceding `8B FF` = `mov edi, edi`).
pub(crate) fn can_hotpatch_prologue(sled_and_entry: &[u8; 7]) -> bool {
    let sled = &sled_and_entry[..5];
    let sled_ok = sled.iter().all(|&b| b == 0x90) || sled.iter().all(|&b| b == 0xCC);
    sled_ok && sled_and_entry[5] == 0x8B && sled_and_entry[6] == 0xFF
}

/// Explicit window mode parsed from Windower 4's `settings.xml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowerWindowMode {
    Fullscreen,
    Borderless,
    Windowed,
}

/// Parsed subset of Windower 4's `settings.xml`.
#[derive(Debug, Clone, Default)]
pub struct ParsedWindowerSettings {
    pub branch: String,
    pub profile_name: String,
    pub console_key: String,
    pub init_command: String,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub ui_width: Option<i32>,
    pub ui_height: Option<i32>,
    pub ui_scale: Option<f32>,
    pub x_position: Option<i32>,
    pub y_position: Option<i32>,
    pub window_mode: Option<WindowerWindowMode>,
    pub always_enable_gamepad: bool,
    pub allow_win_key: bool,
    pub increase_account_limit: bool,
    pub enable_fast_login: bool,
    pub enable_background_activity: bool,
    pub plugins: Vec<String>,
    pub addons: Vec<String>,
}

fn write_utf16_field(dst: &mut [u16], value: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let max_chars = dst.len() - 1;
    for (slot, code_unit) in dst.iter_mut().take(max_chars).zip(value.encode_utf16()) {
        *slot = code_unit;
    }
}

/// Strip all `<!-- ... -->` XML comment blocks so commented-out profiles, plugins, or settings
/// never activate.
pub fn strip_xml_comments(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 4..];
        if let Some(end) = after_open.find("-->") {
            rest = &after_open[end + 3..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn settings_text(raw: &str) -> Option<String> {
    let text = strip_xml_comments(raw);
    let text = text.trim();
    (!text.is_empty() && !text.contains('<')).then(|| text.to_string())
}

/// Overlay all tags present inside one `<profile>` XML body onto `out`, preserving inherited
/// fields from `<profile name="">` whenever a tag is omitted.
fn apply_profile_block(out: &mut ParsedWindowerSettings, profile: &Profile<'_>) {
    let read = |name: &str| profile.value(name).and_then(settings_text);
    let tag_num = |name: &str| read(name).and_then(|s| s.parse().ok());
    let tag_bool = |name: &str| read(name).map(|v| v.eq_ignore_ascii_case("true"));

    if let Some(v) = read("consolekey").filter(|v| !v.is_empty()) {
        out.console_key = v;
    }
    if let Some(v) = read("initcommand") {
        out.init_command = v;
    }
    if let Some(v) = tag_num("width") { out.width = Some(v); }
    if let Some(v) = tag_num("height") { out.height = Some(v); }
    if let Some(v) = tag_num("uiwidth") { out.ui_width = Some(v); }
    if let Some(v) = tag_num("uiheight") { out.ui_height = Some(v); }
    if let Some(v) = read("uiscale").and_then(|s| s.parse().ok()) {
        out.ui_scale = Some(v);
    }
    if let Some(v) = tag_num("x") { out.x_position = Some(v); }
    if let Some(v) = tag_num("y") { out.y_position = Some(v); }

    if let Some(mode) = read("windowmode") {
        out.window_mode = Some(match mode.to_ascii_lowercase().as_str() {
            "fullscreen" => WindowerWindowMode::Fullscreen,
            "borderless" | "borderlesswindowed" => WindowerWindowMode::Borderless,
            _ => WindowerWindowMode::Windowed,
        });
    }
    if let Some(v) = tag_bool("alwaysenablegamepad") { out.always_enable_gamepad = v; }
    if let Some(v) = tag_bool("allowwinkey") { out.allow_win_key = v; }
    if let Some(v) = tag_bool("increaseaccountlimit") { out.increase_account_limit = v; }
    if let Some(v) = tag_bool("enablefastlogin") { out.enable_fast_login = v; }
    if let Some(v) = tag_bool("preventbackgroundthrottling") { out.enable_background_activity = v; }
}

/// Parse Windower 4's `settings.xml` into structured values with sensible defaults,
/// stripping XML comments first, applying `<profile name="">`, and layering any named profile on top.
pub fn parse_windower_settings_xml(
    raw_xml: &str,
    requested_profile: Option<&str>,
) -> ParsedWindowerSettings {
    let xml = windower_xml::parse(raw_xml).unwrap_or_default();
    let mut out = ParsedWindowerSettings {
        branch: xml
            .branch
            .and_then(settings_text)
            .unwrap_or_else(|| "stable".into()),
        profile_name: requested_profile.unwrap_or("").to_string(),
        console_key: "Insert".into(),
        increase_account_limit: true,
        enable_fast_login: true,
        enable_background_activity: true,
        ..Default::default()
    };

    for node in xml.nodes {
        match node {
            AutoloadNode::Plugin(name, _) => out.plugins.extend(settings_text(name)),
            AutoloadNode::Addon(name, _) => out.addons.extend(settings_text(name)),
            AutoloadNode::Verbatim(_) => {}
        }
    }
    if let Some(profile) = xml.profiles.iter().find(|p| p.name().is_empty()) {
        out.profile_name.clear();
        apply_profile_block(&mut out, profile);
    }
    if let Some(wanted) = requested_profile.map(str::trim).filter(|s| !s.is_empty())
        && let Some(profile) = xml
            .profiles
            .iter()
            .find(|p| p.name().eq_ignore_ascii_case(wanted))
    {
        out.profile_name = profile.name().to_string();
        apply_profile_block(&mut out, profile);
    }

    out
}

/// Read a DWORD value from real HKLM `FinalFantasyXI` read-only (best-effort fallback).
#[cfg(windows)]
fn read_hklm_ffxi_dword(region: Region, value_name: &str) -> Option<u32> {
    use std::ffi::CString;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExA, RegQueryValueExA, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD,
    };

    let subkey_str = match region {
        Region::Jp => "SOFTWARE\\PlayOnline\\SQUARE\\FinalFantasyXI",
        Region::Us => "SOFTWARE\\PlayOnlineUS\\SquareEnix\\FinalFantasyXI",
        Region::Eu => "SOFTWARE\\PlayOnlineEU\\SquareEnix\\FinalFantasyXI",
    };
    let c_sub = CString::new(subkey_str).ok()?;
    let c_val = CString::new(value_name).ok()?;
    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExA(
            HKEY_LOCAL_MACHINE,
            c_sub.as_ptr() as *const u8,
            0,
            KEY_READ,
            &mut hkey,
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let mut ty = 0u32;
        let mut val = 0u32;
        let mut sz = 4u32;
        let rc = RegQueryValueExA(
            hkey,
            c_val.as_ptr() as *const u8,
            std::ptr::null_mut(),
            &mut ty,
            &mut val as *mut u32 as *mut u8,
            &mut sz,
        );
        let _ = RegCloseKey(hkey);
        if rc == ERROR_SUCCESS && ty == REG_DWORD && sz == 4 {
            Some(val)
        } else {
            None
        }
    }
}

#[cfg(not(windows))]
fn read_hklm_ffxi_dword(_region: Region, _value_name: &str) -> Option<u32> {
    None
}

/// Display and gamepad parameters synchronized into `VirtualRegistry` when Windower 4's
/// `Hook.dll` attaches. Retained on `WindowerMmfGuard` so Keep-Signed-In relaunches can re-apply
/// them after `apply_spec_runtime` refreshes the virtual registry buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowerDisplaySync {
    pub width: i32,
    pub height: i32,
    pub ui_width: i32,
    pub ui_height: i32,
    pub fullscreen: u8,
    pub borderless: u8,
    pub always_enable_gamepad: u8,
}

impl WindowerDisplaySync {
    /// Snapshot display parameters alongside the raw unmasked `<alwaysenablegamepad>` flag from
    /// `settings.xml` (NOT `mmf.always_enable_gamepad`, which is masked by Launch 1's
    /// `block_unfocused_pad`), so Keep-Signed-In relaunches can restore `padmode000[4] = '1'`
    /// if `block_unfocused_pad` is later turned off.
    pub const fn from_mmf_with_raw_gamepad(
        mmf: &WindowerSettingsMmf,
        raw_always_enable_gamepad: bool,
    ) -> Self {
        Self {
            width: mmf.width,
            height: mmf.height,
            ui_width: mmf.ui_width,
            ui_height: mmf.ui_height,
            fullscreen: mmf.fullscreen,
            borderless: mmf.borderless,
            always_enable_gamepad: if raw_always_enable_gamepad { 1 } else { 0 },
        }
    }
}

pub(crate) struct Startup {
    pub fastcs_with_config: bool,
    pub check_config_start: bool,
}

// Check the original profile before init-script filtering, deduplication or
// implicit LuaCore loading. Leave custom command and plugin sequences alone.
fn simple_config_start(settings: &ParsedWindowerSettings) -> bool {
    settings.init_command.is_empty()
        && matches!(settings.plugins.as_slice(), [first, second]
            if strip_dll_suffix(first).eq_ignore_ascii_case("Config")
                && strip_dll_suffix(second).eq_ignore_ascii_case("LuaCore"))
        && matches!(settings.addons.as_slice(), [addon] if addon.eq_ignore_ascii_case("Sage"))
}

/// Build a fully populated `WindowerSettingsMmf` and its companion `WindowerDisplaySync`
/// (retaining raw unmasked `<alwaysenablegamepad>`) from a `LaunchSpec` + Windower's `settings.xml`.
/// Startup describes the request. It cannot prove the plugins loaded.
pub fn build_windower_mmf_with_sync(
    spec: &LaunchSpec,
    windower_dir: &Path,
) -> (Box<WindowerSettingsMmf>, WindowerDisplaySync, Startup) {
    ensure_windower_default_files(windower_dir);
    let parsed = find_file_case_insensitive(windower_dir, &["settings.xml"])
        .and_then(|xml_path| {
            std::fs::metadata(&xml_path)
                .ok()
                .filter(|m| m.len() <= 4 * 1024 * 1024)
                .and_then(|_| std::fs::read_to_string(&xml_path).ok())
        })
        .map_or_else(
            || parse_windower_settings_xml("", spec.windower_profile.as_deref()),
            |xml| parse_windower_settings_xml(&xml, spec.windower_profile.as_deref()),
        );

    let region = match &spec.target {
        ServerTarget::Retail { region } => *region,
        _ => Region::Us,
    };

    let cfg_dw = |key: &str, default: u32| {
        spec.virtual_config
            .dwords
            .get(key)
            .copied()
            .or_else(|| read_hklm_ffxi_dword(region, key))
            .unwrap_or(default)
    };
    let cfg_win_mode = cfg_dw("0034", 1);

    let cfg = &spec.virtual_config;
    let (width, height) = cfg.windower_window_size(
        (parsed.width.map(|w| w as u32), parsed.height.map(|h| h as u32)),
        cfg.window_size,
        (cfg_dw("0001", 1280), cfg_dw("0002", 720)),
    );
    let (ui_width, ui_height) = cfg.windower_menu_size(
        (width, height),
        parsed.ui_width.zip(parsed.ui_height).map(|(w, h)| (w as u32, h as u32)),
        parsed.ui_scale.unwrap_or(1.0),
    );

    let check_config_start = simple_config_start(&parsed);
    // Scan `<initcommand>` + `scripts/init.txt` (+ confined `exec` chains) so `scripts/init.txt`
    // is authoritative: preserve exact `<autoload>` order while deduplicating anything loaded in
    // init scripts so packet-hook ordering is never preempted.
    let init_loads = scan_windower_init_loads(
        windower_dir,
        (!parsed.init_command.is_empty()).then_some(parsed.init_command.as_str()),
    );
    let has_luacore_dll =
        find_file_case_insensitive(windower_dir, &["plugins", "LuaCore.dll"]).is_some();

    let mut addons: Vec<String> = Vec::with_capacity(parsed.addons.len() + 1);
    for addon in parsed.addons {
        if !init_loads.loads_addon(&addon)
            && !addons.iter().any(|a| a.eq_ignore_ascii_case(&addon))
        {
            addons.push(addon);
        }
    }
    if spec.wrapper == GraphicsWrapper::XIris {
        let has_xiris_lua =
            find_file_case_insensitive(windower_dir, &["addons", "xiris", "xiris.lua"]).is_some();
        let already_in_addons = addons.iter().any(|a| a.eq_ignore_ascii_case("xiris"));
        let already_in_init = init_loads.loads_addon("xiris");
        if has_xiris_lua && has_luacore_dll && !already_in_addons && !already_in_init {
            addons.push("xiris".into());
        }
    } else {
        addons.retain(|a| !a.eq_ignore_ascii_case("xiris"));
    }

    let mut plugins: Vec<String> = Vec::with_capacity(parsed.plugins.len() + 1);
    for plugin in parsed.plugins {
        let norm = strip_dll_suffix(plugin.trim());
        if !norm.is_empty()
            && !init_loads.loads_plugin(norm)
            && !plugins.iter().any(|p| p.eq_ignore_ascii_case(norm))
        {
            plugins.push(norm.to_string());
        }
    }
    let plugins_has_luacore = plugins.iter().any(|p| p.eq_ignore_ascii_case("LuaCore"));
    let init_needs_luacore = !init_loads.addons.is_empty()
        && !init_loads.loads_plugin("LuaCore")
        && has_luacore_dll;
    if (!addons.is_empty() || init_needs_luacore) && !plugins_has_luacore {
        plugins.insert(0, "LuaCore".into());
    }

    // Zero-allocate on heap (struct is 42 KiB — avoids blowing 32-bit stack frames).
    let mut mmf: Box<WindowerSettingsMmf> = unsafe {
        let layout = std::alloc::Layout::new::<WindowerSettingsMmf>();
        let ptr = std::alloc::alloc_zeroed(layout) as *mut WindowerSettingsMmf;
        if ptr.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Box::from_raw(ptr)
    };

    write_utf16_field(&mut mmf.profile_name, &parsed.profile_name);
    write_utf16_field(&mut mmf.branch, &parsed.branch);
    write_utf16_field(&mut mmf.launcher_version, "4.7.9.3");
    write_utf16_field(&mut mmf.hook_version, "4.7.9.8");
    write_utf16_field(
        &mut mmf.playonline_path,
        &ensure_trailing_backslash(&spec.virtual_config.pol_dir),
    );
    write_utf16_field(
        &mut mmf.ffxi_path,
        &ensure_trailing_backslash(&spec.virtual_config.ffxi_dir),
    );
    write_utf16_field(
        &mut mmf.windower_path,
        &ensure_trailing_backslash(&windower_dir.to_string_lossy()),
    );
    write_utf16_field(&mut mmf.console_key, &parsed.console_key);

    mmf.region = region.area_code();
    mmf.width = width as i32;
    mmf.height = height as i32;
    mmf.ui_width = ui_width as i32;
    mmf.ui_height = ui_height as i32;
    mmf.x_position = spec
        .virtual_config
        .window_pos
        .map(|(x, _)| x)
        .or(parsed.x_position)
        .unwrap_or(0);
    mmf.y_position = spec
        .virtual_config
        .window_pos
        .map(|(_, y)| y)
        .or(parsed.y_position)
        .unwrap_or(0);
    let effective_mode = parsed.window_mode.unwrap_or(match cfg_win_mode {
        0 => WindowerWindowMode::Fullscreen,
        2 | 3 => WindowerWindowMode::Borderless,
        _ => WindowerWindowMode::Windowed,
    });
    mmf.fullscreen = u8::from(effective_mode == WindowerWindowMode::Fullscreen);
    mmf.borderless = u8::from(effective_mode == WindowerWindowMode::Borderless);
    mmf.always_enable_gamepad = u8::from(parsed.always_enable_gamepad && !spec.block_unfocused_pad);
    mmf.allow_win_key = u8::from(parsed.allow_win_key);
    // Force Windower's PlayOnline patches off in-memory (leaving settings.xml intact) so they
    // never fight Crystal's headless polcore.dll auth or isolated `pub/home10..99` home slots.
    mmf.increase_account_limit = 0;
    mmf.enable_fast_login = 0;
    mmf.enable_background_activity = u8::from(parsed.enable_background_activity);

    if !parsed.init_command.is_empty() {
        write_utf16_field(&mut mmf.init_command, &parsed.init_command);
    }
    let init_plugins_str = plugins.join(";");
    let init_addons_str = addons.join(";");
    write_utf16_field(&mut mmf.init_plugins, &init_plugins_str);
    write_utf16_field(&mut mmf.init_addons, &init_addons_str);

    let display_sync =
        WindowerDisplaySync::from_mmf_with_raw_gamepad(&mmf, parsed.always_enable_gamepad);
    let fastcs = init_loads.loads_addon("FastCS") || addons.iter().any(|a| a.eq_ignore_ascii_case("FastCS"));
    let config = init_loads.loads_plugin("Config") || plugins.iter().any(|p| p.eq_ignore_ascii_case("Config"));
    (mmf, display_sync, Startup { fastcs_with_config: fastcs && config, check_config_start })
}

#[cfg(test)]
pub fn build_windower_mmf(spec: &LaunchSpec, windower_dir: &Path) -> Box<WindowerSettingsMmf> {
    build_windower_mmf_with_sync(spec, windower_dir).0
}

#[cfg(all(windows, target_arch = "x86"))]
pub mod win32 {
    use super::*;
    use crate::win32_util::win::to_wide_nul;
    use crate::win32_util::x86::{load_dll_altered_search, MultiByteToWideChar, OwnerOnlySecurity};
    use crystal_ipc::zeroize_byte_slice;
    use std::ffi::{c_void, CStr};
    use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, SetLastError, ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER,
        HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, VirtualProtect,
        VirtualQuery, FILE_MAP_ALL_ACCESS, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS,
        PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexA, GetCurrentProcess, GetCurrentProcessId, ReleaseMutex,
        ResetEvent, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MsgWaitForMultipleObjectsEx, PeekMessageW, MSG, MWMO_INPUTAVAILABLE, PM_NOREMOVE,
        PM_NOYIELD, PM_QS_SENDMESSAGE, QS_SENDMESSAGE,
    };

    const CP_ACP: u32 = 0;
    const LOCK_NAME: &[u8] = b"Local\\CrystalWindowerMmfLock\0";
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const WAIT_ABANDONED: u32 = 0x0000_0080;

    // When a different UMU container owns the prefix, Wine can deny even a
    // snapshot of this process. Windower then tries to use a missing module.
    // Check only the operation it needs. Never inspect another process.
    fn own_module_list_denied() -> bool {
        use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Module32First, MODULEENTRY32, TH32CS_SNAPMODULE,
        };

        // SAFETY: the snapshot is scoped to the current process. The output
        // buffer has its required size and we close every successful handle.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, GetCurrentProcessId());
            if snapshot == INVALID_HANDLE_VALUE {
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut entry: MODULEENTRY32 = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<MODULEENTRY32>() as u32;
            let denied = Module32First(snapshot, &mut entry) == 0 && GetLastError() == ERROR_ACCESS_DENIED;
            CloseHandle(snapshot);
            denied
        }
    }

    pub(crate) fn check_wine_session(spec: &LaunchSpec) -> Result<(), String> {
        if spec.hook == crystal_ipc::HookLayer::Windower4
            && crate::win32_util::win::is_running_under_wine()
            && spec.hook_dll_path.as_deref().is_some_and(|p| Path::new(p).is_file())
            // Require two matching denials. Transient loader errors are not a conflict.
            && (0..2).all(|_| own_module_list_denied())
        {
            return Err(crystal_ipc::WINDOWER_WINE_ERROR.into());
        }
        Ok(())
    }

    // On a cold Windows launch the initialization thread can still be
    // working at ten seconds. Only a private event can wait longer without
    // holding up clients queued on Windower's shared settings lock.
    fn signal_budget_ms(private_event: bool, wine: bool) -> u32 {
        if private_event && !wine { 30_000 } else { 10_000 }
    }

    #[test]
    fn only_native_private_windower_startup_gets_the_longer_deadline() {
        assert_eq!(signal_budget_ms(true, false), 30_000);
        for (private, wine) in [(true, true), (false, false), (false, true)] {
            assert_eq!(signal_budget_ms(private, wine), 10_000);
        }
    }

    // The game thread is a COM STA. While it waits for Windower, another thread
    // may itself be waiting on a synchronous call to a window owned by this STA.
    // Process only sent messages. Do not run the game loop, dequeue posted input
    // or consume WM_QUIT. A system wake need not be an actual sent message.
    unsafe fn startup_wait(handle: HANDLE, timeout_ms: u32, wakes: &mut u32) -> Result<u32, u32> {
        unsafe {
            let native = !crate::win32_util::win::is_running_under_wine();
            let started = Instant::now();
            let mut remaining = timeout_ms;
            loop {
                let service_messages = native && remaining > 0;
                let rc = if service_messages {
                    MsgWaitForMultipleObjectsEx(1, &handle, remaining, QS_SENDMESSAGE, MWMO_INPUTAVAILABLE)
                } else {
                    WaitForSingleObject(handle, remaining)
                };
                if rc == WAIT_FAILED {
                    return Err(GetLastError());
                }
                if !service_messages || rc != WAIT_OBJECT_0 + 1 {
                    return Ok(rc);
                }
                *wakes += 1;
                let mut msg: MSG = std::mem::zeroed();
                PeekMessageW(
                    &mut msg, std::ptr::null_mut(), 0, 0,
                    PM_QS_SENDMESSAGE | PM_NOREMOVE | PM_NOYIELD,
                );
                // A sent call may have completed the handshake at the deadline.
                // Check the handle once with zero wait, without pumping again.
                remaining = u128::from(timeout_ms).saturating_sub(started.elapsed().as_millis()) as u32;
            }
        }
    }

    #[test]
    fn startup_wait_distinguishes_signal_timeout_and_wait_failure() {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::System::Threading::SetEvent;

        unsafe {
            let event = CreateEventW(null(), 0, 0, null());
            assert!(!event.is_null());
            let mut wakes = 0;
            assert_eq!(startup_wait(event, 1, &mut wakes), Ok(WAIT_TIMEOUT));
            assert_ne!(SetEvent(event), 0);
            assert_eq!(startup_wait(event, 100, &mut wakes), Ok(WAIT_OBJECT_0));
            assert!(startup_wait(null_mut(), 100, &mut wakes).is_err());
            CloseHandle(event);
        }
    }

    #[test]
    fn startup_wait_handles_synchronous_calls_without_consuming_posted_messages() {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::System::Threading::SetEvent;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, PostMessageW, SendMessageTimeoutW,
            HWND_MESSAGE, PM_REMOVE, SMTO_BLOCK, WM_APP, WM_NULL,
        };

        if crate::win32_util::win::is_running_under_wine() {
            return;
        }
        unsafe {
            // Message-only window, no game, external DLL or visible UI.
            let hwnd = CreateWindowExW(
                0, to_wide_nul("STATIC").as_ptr(), null(), 0, 0, 0, 0, 0,
                HWND_MESSAGE, null_mut(), null_mut(), null(),
            );
            assert!(!hwnd.is_null());
            let event = CreateEventW(null(), 0, 0, null());
            assert!(!event.is_null());
            assert_ne!(PostMessageW(hwnd, WM_APP, 0, 0), 0);
            let (window, signal) = (hwnd as usize, event as usize);
            let worker = std::thread::spawn(move || {
                // Only acknowledge readiness after the STA has processed the call.
                let sent = SendMessageTimeoutW(
                    window as _, WM_NULL, 0, 0, SMTO_BLOCK, 3000, null_mut(),
                );
                sent != 0 && SetEvent(signal as HANDLE) != 0
            });
            let mut wakes = 0;
            let status = startup_wait(event, 5000, &mut wakes);
            let sent = worker.join().unwrap();
            let mut msg: MSG = std::mem::zeroed();
            let posted = PeekMessageW(&mut msg, hwnd, WM_APP, WM_APP, PM_REMOVE);
            DestroyWindow(hwnd);
            CloseHandle(event);
            assert!(sent && wakes > 0);
            assert_eq!(status, Ok(WAIT_OBJECT_0));
            assert!(posted != 0 && msg.message == WM_APP);
        }
    }

    static WINDOWER_REDIRECT_ACTIVE: AtomicBool = AtomicBool::new(false);

    unsafe fn ansi_to_wide_nul(name: *const u8) -> Option<Vec<u16>> {
        unsafe {
            let needed = MultiByteToWideChar(CP_ACP, 0, name, -1, std::ptr::null_mut(), 0);
            if needed <= 0 {
                return None;
            }
            let mut wide = vec![0u16; needed as usize];
            let written = MultiByteToWideChar(CP_ACP, 0, name, -1, wide.as_mut_ptr(), needed);
            if written <= 0 {
                return None;
            }
            if *wide.last().unwrap_or(&1) != 0 {
                wide.push(0);
            }
            Some(wide)
        }
    }

    unsafe fn resolve_wide_name_with_redirect(
        name: *const u8,
        mapper: fn(&str, u32) -> Option<String>,
    ) -> Option<Vec<u16>> {
        if WINDOWER_REDIRECT_ACTIVE.load(Ordering::Acquire)
            && let Ok(raw) = unsafe { CStr::from_ptr(name as *const i8).to_str() }
            && let Some(redir) = mapper(raw, unsafe { GetCurrentProcessId() })
        {
            return Some(to_wide_nul(&redir));
        }
        unsafe { ansi_to_wide_nul(name) }
    }

    /// CFG-safe `OpenFileMappingA` detour: forwards directly to `OpenFileMappingW` (a valid static
    /// CFG call target) instead of making an indirect call to `target + 2` inside `kernelbase.dll`,
    /// which would trigger `FAST_FAIL_GUARD_ICALL_CHECK_FAILURE` (`0xC0000409`) under `/guard:cf`.
    unsafe extern "system" fn hook_open_file_mapping_a(
        desired_access: u32,
        inherit_handle: i32,
        name: *const u8,
    ) -> HANDLE {
        unsafe {
            if name.is_null() {
                return OpenFileMappingW(desired_access, inherit_handle, std::ptr::null());
            }
            let Some(wide) =
                resolve_wide_name_with_redirect(name, open_file_mapping_a_redirect)
            else {
                SetLastError(ERROR_INVALID_PARAMETER);
                return std::ptr::null_mut();
            };
            let handle = OpenFileMappingW(desired_access, inherit_handle, wide.as_ptr());
            let err = GetLastError();
            drop(wide);
            SetLastError(err);
            handle
        }
    }

    /// CFG-safe `CreateEventA` detour forwarding directly to `CreateEventW`.
    unsafe extern "system" fn hook_create_event_a(
        attrs: *const c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u8,
    ) -> HANDLE {
        unsafe {
            if name.is_null() {
                return CreateEventW(attrs.cast(), manual_reset, initial_state, std::ptr::null());
            }
            let Some(wide) = resolve_wide_name_with_redirect(name, create_event_a_redirect) else {
                SetLastError(ERROR_INVALID_PARAMETER);
                return std::ptr::null_mut();
            };
            let handle = CreateEventW(attrs.cast(), manual_reset, initial_state, wide.as_ptr());
            let err = GetLastError();
            drop(wide);
            SetLastError(err);
            handle
        }
    }

    /// Resolve a `KERNEL32.dll` export, following one `FF 25 <imm32>` indirect-JMP forwarder stub
    /// into `KERNELBASE.dll` when present, and verify the Microsoft 2-byte `mov edi, edi` hot-patch
    /// prologue before installing a narrow atomic detour.
    unsafe fn resolve_hotpatch_target(proc_name: &CStr) -> Option<*mut u8> {
        unsafe {
            let k32 = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
            if k32.is_null() {
                return None;
            }
            let mut ptr = GetProcAddress(k32, proc_name.as_ptr().cast())? as *mut u8;
            // Follow a single `FF 25 <ptr>` IAT forwarder stub if `kernel32` forwards directly.
            if crate::iat::is_readable_range(ptr, 6) && *ptr == 0xFF && *ptr.add(1) == 0x25 {
                let slot_va = (ptr.add(2) as *const u32).read_unaligned() as usize;
                if crate::iat::is_readable_range(slot_va as *const u8, 4) {
                    let target = (slot_va as *const usize).read_unaligned();
                    if target >= 0x0001_0000 {
                        ptr = target as *mut u8;
                    }
                }
            }
            if (ptr as usize) < 0x0001_0005 || ((ptr as usize) & 1) != 0 {
                return None;
            }
            if !crate::iat::is_readable_range(ptr.sub(5), 7) {
                return None;
            }
            let mut probe = [0u8; 7];
            std::ptr::copy_nonoverlapping(ptr.sub(5), probe.as_mut_ptr(), 7);
            can_hotpatch_prologue(&probe).then_some(ptr)
        }
    }

    struct HotPatchSlot {
        target: *mut u8,
    }

    impl HotPatchSlot {
        unsafe fn install(target: *mut u8, detour: *const c_void) -> Option<Self> {
            unsafe {
                let sled = target.sub(5);
                let rel_isize = (detour as isize).wrapping_sub(target as isize);
                let rel = i32::try_from(rel_isize).ok()?;
                let mut old_prot = 0u32;
                if VirtualProtect(sled.cast(), 7, PAGE_EXECUTE_READWRITE, &mut old_prot) == 0 {
                    return None;
                }

                // Write 5-byte `E9 rel32` into the unused sled first, then atomically flip `8B FF`
                // -> `EB F9` (`jmp short -7`) in a single aligned 16-bit atomic store.
                let mut jmp5 = [0u8; 5];
                jmp5[0] = 0xE9;
                jmp5[1..5].copy_from_slice(&rel.to_le_bytes());
                std::ptr::copy_nonoverlapping(jmp5.as_ptr(), sled, 5);
                let entry_atomic = AtomicU16::from_ptr(target.cast::<u16>());
                entry_atomic.store(u16::from_le_bytes([0xEB, 0xF9]), Ordering::SeqCst);

                let _ = FlushInstructionCache(GetCurrentProcess(), sled.cast(), 7);
                let _ = VirtualProtect(sled.cast(), 7, old_prot, &mut old_prot);
                Some(Self { target })
            }
        }
    }

    impl Drop for HotPatchSlot {
        fn drop(&mut self) {
            unsafe {
                let mut old_prot = 0u32;
                if VirtualProtect(self.target.cast(), 2, PAGE_EXECUTE_READWRITE, &mut old_prot) != 0
                {
                    // Atomically restore `8B FF` (`mov edi, edi`). Leave the 5-byte sled intact so
                    // any hypothetical thread already at `target - 5` reaches the static detour,
                    // observes `WINDOWER_REDIRECT_ACTIVE == false`, and forwards via `*W`.
                    let entry_atomic = AtomicU16::from_ptr(self.target.cast::<u16>());
                    entry_atomic.store(u16::from_le_bytes([0x8B, 0xFF]), Ordering::SeqCst);
                    let _ = FlushInstructionCache(GetCurrentProcess(), self.target.cast(), 2);
                    let _ = VirtualProtect(self.target.cast(), 2, old_prot, &mut old_prot);
                }
            }
        }
    }

    struct WindowerRedirectGuard {
        _open_mmf: HotPatchSlot,
        _create_evt: HotPatchSlot,
    }

    impl WindowerRedirectGuard {
        unsafe fn try_install() -> Option<Self> {
            unsafe {
                let open_target = resolve_hotpatch_target(c"OpenFileMappingA")?;
                let event_target = resolve_hotpatch_target(c"CreateEventA")?;
                let open_mmf =
                    HotPatchSlot::install(open_target, hook_open_file_mapping_a as *const c_void)?;
                let create_evt =
                    HotPatchSlot::install(event_target, hook_create_event_a as *const c_void)?;
                Some(Self {
                    _open_mmf: open_mmf,
                    _create_evt: create_evt,
                })
            }
        }
    }

    impl Drop for WindowerRedirectGuard {
        fn drop(&mut self) {
            WINDOWER_REDIRECT_ACTIVE.store(false, Ordering::Release);
        }
    }

    #[cfg(test)]
    pub(super) unsafe fn test_install_redirect_guard() -> Option<impl Drop> {
        unsafe { WindowerRedirectGuard::try_install() }
    }

    #[cfg(test)]
    pub(super) fn test_set_redirect_active(active: bool) {
        WINDOWER_REDIRECT_ACTIVE.store(active, Ordering::Release);
    }

    /// Marker guard retained by `com.rs` after Windower `Hook.dll` attaches.
    /// (`Hook.dll`'s init thread copies all `0xA4C4` bytes asynchronously after `DllMain` returns,
    /// closes its handle, installs its detours, and signals `"windower.signal-injection"`. We wait
    /// for that event before scrubbing and closing `"WindowerMMFSettingsHandler"` inside the mutex
    /// critical section so zero race or session-long shared-memory exposure can occur.)
    pub struct WindowerMmfGuard {
        display_sync: WindowerDisplaySync,
    }

    impl WindowerMmfGuard {
        /// Re-apply the Windower display & gamepad parameters synced on Launch 1 into
        /// `VirtualRegistry` after `apply_spec_runtime` refreshes the virtual buckets on
        /// Keep-Signed-In relaunches.
        pub fn reapply_display_sync(&self, block_unfocused_pad: bool) {
            crate::regvirt::sync_windower_display_to_virtual_registry(
                &self.display_sync,
                block_unfocused_pad,
            );
        }
    }

    struct MmfCleanupGuard {
        lock: HANDLE,
        mapping: HANDLE,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
        zeroize_len: usize,
        signal_evt: HANDLE,
    }

    impl Drop for MmfCleanupGuard {
        fn drop(&mut self) {
            unsafe {
                if !self.signal_evt.is_null() {
                    CloseHandle(self.signal_evt);
                }
                if !self.view.Value.is_null() {
                    if self.zeroize_len > 0 {
                        zeroize_byte_slice(std::slice::from_raw_parts_mut(
                            self.view.Value as *mut u8,
                            self.zeroize_len,
                        ));
                    }
                    UnmapViewOfFile(self.view);
                }
                if !self.mapping.is_null() {
                    CloseHandle(self.mapping);
                }
                if !self.lock.is_null() {
                    ReleaseMutex(self.lock);
                    CloseHandle(self.lock);
                }
            }
        }
    }

    impl WindowerMmfGuard {
        /// Publish `WindowerSettingsMmf` and load `Hook.dll` in parallel across multibox windows.
        ///
        /// First attempts a narrow pre-`LoadLibraryExW` `OpenFileMappingA`/`CreateEventA` redirect
        /// rewriting ONLY `"WindowerMMFSettingsHandler"` and `"windower.signal-injection"` to
        /// per-PID `Local\CrystalWindowerMmf::{pid}` / `Local\CrystalWindowerSig::{pid}` objects
        /// (zero global lock serialization!). If the OS prologue cannot be hot-patched cleanly,
        /// falls back to the serialized `Local\CrystalWindowerMmfLock` path automatically.
        pub unsafe fn publish_and_load_hook(
            hook_dll: &Path,
            mmf: &WindowerSettingsMmf,
            display_sync: WindowerDisplaySync,
        ) -> Result<(Self, *mut c_void, String), String> {
            let mmf_size = std::mem::size_of::<WindowerSettingsMmf>();
            unsafe {
                let owner_sec = OwnerOnlySecurity::current_user();
                let sec_ptr = owner_sec
                    .as_ref()
                    .map_or(std::ptr::null(), |s| s.as_ptr() as *const _);

                let mut cleanup = MmfCleanupGuard {
                    lock: std::ptr::null_mut(),
                    mapping: std::ptr::null_mut(),
                    view: MEMORY_MAPPED_VIEW_ADDRESS { Value: std::ptr::null_mut() },
                    zeroize_len: 0,
                    signal_evt: std::ptr::null_mut(),
                };
                let redirect_guard = WindowerRedirectGuard::try_install();
                let mut lock_wakes = 0;
                let mut lock_ms = 0;
                let (mmf_name_str, signal_name_str) = if redirect_guard.is_some() {
                    let pid = GetCurrentProcessId();
                    (per_pid_mmf_name(pid), per_pid_signal_name(pid))
                } else {
                    let lock = CreateMutexA(sec_ptr, 0, LOCK_NAME.as_ptr());
                    if lock.is_null() {
                        return Err("CreateMutexA(Local\\CrystalWindowerMmfLock) failed".into());
                    }
                    let started = Instant::now();
                    let result = startup_wait(lock, 30_000, &mut lock_wakes);
                    lock_ms = started.elapsed().as_millis();
                    match result {
                        Ok(WAIT_OBJECT_0 | WAIT_ABANDONED) => cleanup.lock = lock,
                        other => {
                            CloseHandle(lock);
                            let why = match other {
                                Ok(WAIT_TIMEOUT) => "timeout".into(),
                                Ok(rc) => format!("unexpected status {rc}"),
                                Err(error) => format!("Win32 error {error}"),
                            };
                            return Err(format!(
                                "Windower settings lock {why} ({lock_ms} ms, message wakes={lock_wakes})"
                            ));
                        }
                    }
                    (
                        WINDOWER_MMF_GLOBAL_NAME.to_string(),
                        WINDOWER_SIGNAL_GLOBAL_NAME.to_string(),
                    )
                };
                let mmf_name_w = to_wide_nul(&mmf_name_str);
                let signal_name_w = to_wide_nul(&signal_name_str);

                let mapping = CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    sec_ptr,
                    PAGE_READWRITE,
                    0,
                    mmf_size as u32,
                    mmf_name_w.as_ptr(),
                );
                let mapping_err = GetLastError();
                if mapping.is_null() {
                    return Err(format!("CreateFileMappingW({mmf_name_str}) failed"));
                }
                cleanup.mapping = mapping;
                if mapping_err == ERROR_ALREADY_EXISTS {
                    return Err(format!(
                        "{mmf_name_str} already exists (refusing untrusted/concurrent shared-memory collision)"
                    ));
                }

                let view = MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, mmf_size);
                if view.Value.is_null() {
                    return Err(format!("MapViewOfFile({mmf_name_str}) failed"));
                }
                cleanup.view = view;

                let mut mbi: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
                if VirtualQuery(view.Value, &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) == 0
                    || mbi.RegionSize < mmf_size
                {
                    return Err("WindowerMMFSettingsHandler region smaller than expected 0xA4C4 bytes".into());
                }

                std::ptr::copy_nonoverlapping(mmf as *const WindowerSettingsMmf as *const u8, view.Value as *mut u8, mmf_size);
                cleanup.zeroize_len = mmf_size;

                // Arm the handshake event BEFORE enabling redirect and loading `Hook.dll`.
                // `Hook.dll`'s `DllMain` spawns an init thread that reads the MMF asynchronously
                // AFTER `LoadLibraryExW` returns, installs its detours, and signals the event.
                cleanup.signal_evt = CreateEventW(sec_ptr, 0, 0, signal_name_w.as_ptr());
                if cleanup.signal_evt.is_null() || ResetEvent(cleanup.signal_evt) == 0 {
                    return Err(format!("Cannot arm Windower startup event (Win32 error {})", GetLastError()));
                }
                if redirect_guard.is_some() {
                    WINDOWER_REDIRECT_ACTIVE.store(true, Ordering::Release);
                }

                let started = Instant::now();
                let h_hook = load_dll_altered_search(hook_dll);
                if h_hook.is_null() {
                    return Err(format!("LoadLibraryExW('{}') failed", hook_dll.display()));
                }
                let load_ms = started.elapsed().as_millis();
                let started = Instant::now();
                let mut signal_wakes = 0;
                let budget = signal_budget_ms(
                    redirect_guard.is_some(),
                    crate::win32_util::win::is_running_under_wine(),
                );
                let signal = startup_wait(cleanup.signal_evt, budget, &mut signal_wakes);
                let signal_ms = started.elapsed().as_millis();
                let mode = if redirect_guard.is_some() { "per-process" } else { "shared" };

                // Disable redirect first, then scrub/unmap MMF and release lock via RAII drop.
                drop(redirect_guard);
                drop(cleanup);

                let timing = format!(
                    "MMF={mode}, lock={lock_ms} ms, load={load_ms} ms, signal={signal_ms} ms, message wakes (lock/signal)={lock_wakes}/{signal_wakes}"
                );
                match signal {
                    Ok(WAIT_OBJECT_0) => Ok((Self { display_sync }, h_hook, timing)),
                    Ok(WAIT_TIMEOUT) => Err(format!("Windower Hook.dll startup timeout ({timing})")),
                    Ok(rc) => Err(format!("Unexpected Windower Hook.dll wait status {rc} ({timing})")),
                    Err(error) => Err(format!("Windower Hook.dll wait failed with Win32 error {error} ({timing})")),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn windower_mmf_layout_matches_hook_dll_contract() {
        assert_eq!(size_of::<WindowerSettingsMmf>(), WINDOWER_MMF_SIZE);
        assert_eq!(offset_of!(WindowerSettingsMmf, profile_name), 0x0000);
        assert_eq!(offset_of!(WindowerSettingsMmf, branch), 0x0200);
        assert_eq!(offset_of!(WindowerSettingsMmf, launcher_version), 0x0240);
        assert_eq!(offset_of!(WindowerSettingsMmf, hook_version), 0x0260);
        assert_eq!(offset_of!(WindowerSettingsMmf, playonline_path), 0x0280);
        assert_eq!(offset_of!(WindowerSettingsMmf, ffxi_path), 0x2280);
        assert_eq!(offset_of!(WindowerSettingsMmf, windower_path), 0x4280);
        assert_eq!(offset_of!(WindowerSettingsMmf, console_key), 0x6280);
        assert_eq!(offset_of!(WindowerSettingsMmf, region), 0x62A0);
        assert_eq!(offset_of!(WindowerSettingsMmf, width), 0x62A4);
        assert_eq!(offset_of!(WindowerSettingsMmf, height), 0x62A8);
        assert_eq!(offset_of!(WindowerSettingsMmf, ui_width), 0x62AC);
        assert_eq!(offset_of!(WindowerSettingsMmf, ui_height), 0x62B0);
        assert_eq!(offset_of!(WindowerSettingsMmf, x_position), 0x62B4);
        assert_eq!(offset_of!(WindowerSettingsMmf, y_position), 0x62B8);
        assert_eq!(offset_of!(WindowerSettingsMmf, fullscreen), 0x62BC);
        assert_eq!(offset_of!(WindowerSettingsMmf, borderless), 0x62BD);
        assert_eq!(offset_of!(WindowerSettingsMmf, always_enable_gamepad), 0x62BE);
        assert_eq!(offset_of!(WindowerSettingsMmf, allow_win_key), 0x62BF);
        assert_eq!(offset_of!(WindowerSettingsMmf, increase_account_limit), 0x62C0);
        assert_eq!(offset_of!(WindowerSettingsMmf, enable_fast_login), 0x62C1);
        assert_eq!(offset_of!(WindowerSettingsMmf, enable_background_activity), 0x62C2);
        assert_eq!(offset_of!(WindowerSettingsMmf, init_command), 0x62C4);
        assert_eq!(offset_of!(WindowerSettingsMmf, init_plugins), 0x82C4);
        assert_eq!(offset_of!(WindowerSettingsMmf, init_addons), 0x84C4);
    }

    #[test]
    fn parses_real_windower_settings_xml_with_comments_profiles_container_and_self_closing_profile() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<settings>
  <launcher><branch>stable</branch></launcher>
  <!-- <autoload><plugin>CommentedOut</plugin></autoload> -->
  <autoload>
    <addon>GearSwap</addon>
    <addon>shortcuts</addon>
    <!-- <addon>DisabledAddon</addon> -->
    <plugin>FFXIDB</plugin>
  </autoload>
  <profiles>
    <profile name="EmptySelfClosing" />
    <!-- <profile name="MainBox"><width>640</width><height>480</height></profile> -->
    <profile name="">
      <consolekey>Insert</consolekey>
      <uiscale>1.2</uiscale>
      <allowwinkey>true</allowwinkey>
    </profile>
    <profile name="MainBox">
      <consolekey>F11</consolekey>
      <width>1920</width>
      <height>1080</height>
      <windowmode>Borderless</windowmode>
    </profile>
  </profiles>
</settings>"#;

        let p = parse_windower_settings_xml(xml, Some("MainBox"));
        assert_eq!(p.branch, "stable");
        assert_eq!(p.profile_name, "MainBox");
        assert_eq!(p.console_key, "F11");
        assert_eq!(p.width, Some(1920));
        assert_eq!(p.height, Some(1080));
        assert_eq!(p.window_mode, Some(WindowerWindowMode::Borderless));
        assert_eq!(p.ui_scale, Some(1.2));
        assert!(p.allow_win_key);
        assert_eq!(p.plugins, vec!["FFXIDB"]);
        assert_eq!(p.addons, vec!["GearSwap", "shortcuts"]);

        // Self-closing `<profile name="EmptySelfClosing" />` must inherit default profile without swallowing it
        let empty_prof = parse_windower_settings_xml(xml, Some("EmptySelfClosing"));
        assert_eq!(empty_prof.profile_name, "EmptySelfClosing");
        assert_eq!(empty_prof.console_key, "Insert");
        assert_eq!(empty_prof.ui_scale, Some(1.2));

        let def = parse_windower_settings_xml(xml, Some("DoesNotExist"));
        assert_eq!(def.profile_name, "");
        assert_eq!(def.console_key, "Insert");
        assert!(def.allow_win_key);
    }

    #[test]
    fn bootstraps_default_windower_init_txt_without_overwriting_user_file() {
        let dir = std::env::temp_dir().join(format!("crystal-windower-init-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        ensure_windower_default_files(&dir);
        let init_path = dir.join("scripts").join("init.txt");
        assert!(init_path.is_file());
        assert!(dir.join("screenshots").is_dir());
        assert!(dir.join("videos").is_dir());
        let seeded = std::fs::read_to_string(&init_path).unwrap();
        assert!(seeded.contains("console_position 15 50"));
        assert!(seeded.contains("keyboard_allowmmf 1"));

        std::fs::write(&init_path, "exec custom.txt\r\n").unwrap();
        ensure_windower_default_files(&dir);
        assert_eq!(std::fs::read_to_string(&init_path).unwrap(), "exec custom.txt\r\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn named_profile_inherits_default_profile_settings_even_when_default_comes_later() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<settings>
  <profile name="AltBox">
    <width>1280</width>
    <height>720</height>
    <x>100</x>
  </profile>
  <profile name="">
    <consolekey>F12</consolekey>
    <initcommand>exec default.txt</initcommand>
    <width>1920</width>
    <height>1080</height>
    <uiscale>1.5</uiscale>
    <x>0</x>
    <y>40</y>
    <windowmode>Borderless</windowmode>
    <alwaysenablegamepad>true</alwaysenablegamepad>
    <allowwinkey>true</allowwinkey>
  </profile>
</settings>"#;

        let p = parse_windower_settings_xml(xml, Some("AltBox"));
        assert_eq!(p.profile_name, "AltBox");
        assert_eq!(p.width, Some(1280));
        assert_eq!(p.height, Some(720));
        assert_eq!(p.x_position, Some(100));
        assert_eq!(p.console_key, "F12");
        assert_eq!(p.init_command, "exec default.txt");
        assert_eq!(p.ui_scale, Some(1.5));
        assert_eq!(p.y_position, Some(40));
        assert_eq!(p.window_mode, Some(WindowerWindowMode::Borderless));
        assert!(p.always_enable_gamepad);
        assert!(p.allow_win_key);
    }

    #[test]
    fn windower_mmf_window_mode_flags_are_mutually_exclusive() {
        let dir = std::env::temp_dir().join(format!("crystal-windower-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let make_spec = |reg_0034: u32, profile: Option<&str>| {
            let mut spec = LaunchSpec {
                account_id: "acct".into(),
                display_name: "Test".into(),
                target: ServerTarget::Retail { region: Region::Us },
                hook: crystal_ipc::HookLayer::Windower4,
                hook_dll_path: None,
                windower_profile: profile.map(str::to_string),
                ashita_ini: None,
                wrapper: crystal_ipc::GraphicsWrapper::Native,
                eco: crystal_ipc::EcoMode::Full,
                eco_policy: crystal_ipc::EcoPolicy::default(),
                asset_pool: crystal_ipc::AssetPoolSize::Stock,
                native_fps: crystal_ipc::NativeFpsMode::Off,
                anisotropic_filtering: crystal_ipc::AnisoMode::Off,
                ultrawide_aspect: false,
                zero_dsp_mute: true,
                crash_minidumps: true,
                crash_dir: None,
                virtual_config: crystal_ipc::VirtualGameConfig::default(),
                retail_auth: None,
                private_session: None,
                auto_login_slot: None,
                block_unfocused_pad: false,
                mute_in_background: false,
                prevent_idle_priority: true,
                start_game_immediately: true,
                keep_signed_in: false,
            };
            spec.virtual_config.dwords.insert("0034".into(), reg_0034);
            spec
        };

        std::fs::write(
            dir.join("settings.xml"),
            r#"<settings><profile name=""><windowmode>Fullscreen</windowmode></profile></settings>"#,
        )
        .unwrap();
        let mmf = build_windower_mmf(&make_spec(3, None), &dir);
        assert_eq!(mmf.fullscreen, 1);
        assert_eq!(mmf.borderless, 0);

        std::fs::write(
            dir.join("settings.xml"),
            r#"<settings><profile name=""><windowmode>Windowed</windowmode><enablefastlogin>true</enablefastlogin><increaseaccountlimit>true</increaseaccountlimit></profile></settings>"#,
        )
        .unwrap();
        let mmf = build_windower_mmf(&make_spec(3, None), &dir);
        assert_eq!(mmf.fullscreen, 0);
        assert_eq!(mmf.borderless, 0);
        assert_eq!(mmf.enable_fast_login, 0, "Crystal must force enable_fast_login off in-memory");
        assert_eq!(mmf.increase_account_limit, 0, "Crystal must force increase_account_limit off in-memory");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn utf16_field_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn make_test_spec(wrapper: GraphicsWrapper, reg_0034: u32) -> LaunchSpec {
        let mut spec = LaunchSpec {
            account_id: "acct".into(),
            display_name: "Test".into(),
            target: ServerTarget::Retail { region: Region::Us },
            hook: crystal_ipc::HookLayer::Windower4,
            hook_dll_path: None,
            windower_profile: None,
            ashita_ini: None,
            wrapper,
            eco: crystal_ipc::EcoMode::Full,
            eco_policy: crystal_ipc::EcoPolicy::default(),
            asset_pool: crystal_ipc::AssetPoolSize::Stock,
            native_fps: crystal_ipc::NativeFpsMode::Off,
            anisotropic_filtering: crystal_ipc::AnisoMode::Off,
            ultrawide_aspect: false,
            zero_dsp_mute: true,
            crash_minidumps: true,
            crash_dir: None,
            virtual_config: crystal_ipc::VirtualGameConfig::default(),
            retail_auth: None,
            private_session: None,
            auto_login_slot: None,
            block_unfocused_pad: false,
            mute_in_background: false,
            prevent_idle_priority: true,
            start_game_immediately: true,
            keep_signed_in: false,
        };
        spec.virtual_config.dwords.insert("0034".into(), reg_0034);
        spec
    }

    #[test]
    fn xiris_wrapper_auto_injects_and_dedupes_xiris_addon_while_non_xiris_strips_it() {
        let dir = std::env::temp_dir().join(format!("crystal-windower-xiris-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Addons").join("XIris")).unwrap();
        std::fs::create_dir_all(dir.join("Plugins")).unwrap();
        std::fs::write(dir.join("Addons").join("XIris").join("XIris.lua"), "-- xiris").unwrap();
        std::fs::write(dir.join("settings.xml"), "<settings><profile name=\"\"></profile></settings>").unwrap();

        // Missing LuaCore.dll -> must NOT auto-inject xiris.
        let mmf_no_lc = build_windower_mmf(&make_test_spec(GraphicsWrapper::XIris, 3), &dir);
        assert_eq!(utf16_field_to_string(&mmf_no_lc.init_addons), "");
        assert_eq!(utf16_field_to_string(&mmf_no_lc.init_plugins), "");

        // With both xiris.lua and LuaCore.dll (mixed case) -> auto-injects xiris + prepends LuaCore.
        std::fs::write(dir.join("Plugins").join("luacore.dll"), b"MZ").unwrap();
        let mmf_xiris = build_windower_mmf(&make_test_spec(GraphicsWrapper::XIris, 3), &dir);
        assert_eq!(utf16_field_to_string(&mmf_xiris.init_addons), "xiris");
        assert_eq!(utf16_field_to_string(&mmf_xiris.init_plugins), "LuaCore");

        // Dedupes case-insensitively against settings.xml <autoload><addon>.
        std::fs::write(
            dir.join("settings.xml"),
            "<settings><autoload><addon>GearSwap</addon><addon>XIris</addon></autoload></settings>",
        )
        .unwrap();
        let mmf_dedup_xml = build_windower_mmf(&make_test_spec(GraphicsWrapper::XIris, 3), &dir);
        assert_eq!(utf16_field_to_string(&mmf_dedup_xml.init_addons), "GearSwap;XIris");
        assert_eq!(utf16_field_to_string(&mmf_dedup_xml.init_plugins), "LuaCore");

        // Non-XIris wrapper strips xiris (case-insensitive) while preserving other addons.
        let mmf_dg = build_windower_mmf(&make_test_spec(GraphicsWrapper::DgVoodoo2, 3), &dir);
        assert_eq!(utf16_field_to_string(&mmf_dg.init_addons), "GearSwap");
        assert_eq!(utf16_field_to_string(&mmf_dg.init_plugins), "LuaCore");

        // Non-XIris wrapper with ONLY xiris in autoload strips it and omits unneeded LuaCore prepend.
        std::fs::write(
            dir.join("settings.xml"),
            "<settings><autoload><addon>xiris</addon></autoload></settings>",
        )
        .unwrap();
        let mmf_native_only = build_windower_mmf(&make_test_spec(GraphicsWrapper::Native, 3), &dir);
        assert_eq!(utf16_field_to_string(&mmf_native_only.init_addons), "");
        assert_eq!(utf16_field_to_string(&mmf_native_only.init_plugins), "");

        // Dedupes against scripts/init.txt (`lua load xiris` / `lua l XIris`), ignoring comments.
        std::fs::write(dir.join("settings.xml"), "<settings></settings>").unwrap();
        std::fs::write(
            dir.join("scripts").join("init.txt"),
            "// lua load xiris\r\nwait 2; lua l XIris\r\n",
        )
        .unwrap();
        let mmf_dedup_init = build_windower_mmf(&make_test_spec(GraphicsWrapper::XIris, 3), &dir);
        assert_eq!(utf16_field_to_string(&mmf_dedup_init.init_addons), "");
        assert_eq!(
            utf16_field_to_string(&mmf_dedup_init.init_plugins),
            "LuaCore",
            "init.txt-only Lua users must still get LuaCore auto-prepended"
        );

        std::fs::write(
            dir.join("scripts").join("init.txt"),
            "// lua load xiris\r\nbind f12 showfps\r\n",
        )
        .unwrap();
        let mmf_commented = build_windower_mmf(&make_test_spec(GraphicsWrapper::XIris, 3), &dir);
        assert_eq!(utf16_field_to_string(&mmf_commented.init_addons), "xiris");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windower_display_choices_preserve_profiles_and_sync_the_client() {
        let dir = std::env::temp_dir().join(format!("crystal-windower-size-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let xml = r#"<settings>
            <profile name=""><width>1920</width><height>1080</height></profile>
            <profile name="small"><width>1280</width><height>720</height></profile>
            <profile name="wide"><width>3440</width><height>1440</height><uiscale>1.25</uiscale></profile>
            <profile name="fixed"><width>3440</width><height>1440</height><uiwidth>1920</uiwidth><uiheight>1080</uiheight></profile>
            <profile name="match"><uiwidth>1280</uiwidth><uiheight>720</uiheight></profile>
            <profile name="auto"><uiwidth>0</uiwidth><uiheight>0</uiheight></profile>
            <profile name="partial"><uiwidth>0</uiwidth><uiheight>720</uiheight></profile>
            <profile name="bad"><width>0</width><uiwidth>800</uiwidth><uiheight>2147483647</uiheight><uiscale>NaN</uiscale></profile>
        </settings>"#;
        let path = dir.join("settings.xml");
        std::fs::write(&path, xml).unwrap();
        let mut spec = make_test_spec(GraphicsWrapper::Native, 3);
        let saved = Some((1532, 854));
        spec.virtual_config.window_pos = Some((-1600, 90));
        for (profile, size, prefer, fit, expected) in [
            ("", saved, false, false, [1532, 854, 1532, 854]),
            ("small", saved, false, false, [1532, 854, 1532, 854]),
            ("small", saved, true, false, [1280, 720, 1280, 720]),
            ("wide", None, false, true, [3440, 1440, 2752, 1152]),
            ("fixed", None, false, false, [3440, 1440, 1920, 1080]),
            ("fixed", saved, false, true, [1532, 854, 1937, 1080]),
            ("fixed", saved, true, true, [3440, 1440, 2580, 1080]),
            ("match", saved, true, true, [1920, 1080, 1280, 720]),
            ("auto", saved, false, false, [1532, 854, 0, 0]),
            ("auto", saved, true, true, [1920, 1080, 0, 0]),
            ("partial", None, false, true, [1920, 1080, 0, 720]),
            ("bad", saved, true, true, [1532, 854, 1532, 854]),
            ("fixed", saved, false, false, [1532, 854, 1920, 1080]),
        ] {
            spec.windower_profile = Some(profile.into());
            spec.virtual_config.window_size = size;
            spec.virtual_config.windower_profile_size = prefer;
            spec.virtual_config.windower_match_menu_aspect = fit;
            let (mmf, sync, _) = build_windower_mmf_with_sync(&spec, &dir);
            assert_eq!([mmf.width, mmf.height, mmf.ui_width, mmf.ui_height], expected, "{profile}");
            assert_eq!((mmf.x_position, mmf.y_position), (-1600, 90));
            let mut reg = crate::regvirt::VirtualRegistry::from_config(Region::Us, &spec.virtual_config);
            reg.sync_windower_display(&sync, false);
            for (key, value) in ["0001", "0002", "0037", "0038"].into_iter().zip(expected) {
                assert_eq!(reg.get_ffxi_dword(key), (value > 0).then_some(value as u32));
            }
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), xml);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn omitted_windowmode_preserves_borderless_windowed_0034_2_and_display_resync() {
        let dir = std::env::temp_dir().join(format!("crystal-windower-0034-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.xml"),
            r#"<settings><profile name=""><width>1600</width><height>900</height><uiscale>1.25</uiscale></profile></settings>"#,
        )
        .unwrap();

        let spec = make_test_spec(GraphicsWrapper::Native, 2);
        let (mmf, sync, _) = build_windower_mmf_with_sync(&spec, &dir);
        assert_eq!(mmf.fullscreen, 0);
        assert_eq!(mmf.borderless, 1, "0034 = 2 (Borderless windowed) must map to Borderless");
        assert_eq!(sync.width, 1600);
        assert_eq!(sync.height, 900);
        assert_eq!(sync.ui_width, 1280);
        assert_eq!(sync.ui_height, 720);

        let mut reg = crate::regvirt::VirtualRegistry::from_config(Region::Us, &spec.virtual_config);
        reg.sync_windower_display(&sync, spec.block_unfocused_pad);
        assert_eq!(reg.get_ffxi_dword("0001"), Some(1600));
        assert_eq!(reg.get_ffxi_dword("0002"), Some(900));
        assert_eq!(reg.get_ffxi_dword("0037"), Some(1280));
        assert_eq!(reg.get_ffxi_dword("0038"), Some(720));
        assert_eq!(reg.get_ffxi_dword("0034"), Some(2), "must preserve Borderless windowed (0034=2)");

        // Simulate Keep-Signed-In Launch 2+: `update_from_config` wipes synced buckets, re-sync restores them.
        reg.update_from_config(Region::Us, &spec.virtual_config);
        assert_eq!(reg.get_ffxi_dword("0001"), None);
        reg.sync_windower_display(&sync, spec.block_unfocused_pad);
        assert_eq!(reg.get_ffxi_dword("0001"), Some(1600));
        assert_eq!(reg.get_ffxi_dword("0037"), Some(1280));
        assert_eq!(reg.get_ffxi_dword("0034"), Some(2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_start_depends_only_on_the_requested_startup_sequence() {
        let dir = std::env::temp_dir().join(format!("crystal-config-plan-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut spec = make_test_spec(GraphicsWrapper::DgVoodoo2, 1);
        let xml = dir.join("settings.xml");
        let pair = "<plugin>Config</plugin><plugin>LuaCore</plugin><addon>Sage</addon>";
        for (startup, init_command, matches) in [
            (pair, "", true),
            ("<plugin>config.DLL</plugin><plugin>luacore.dll</plugin><addon>SAGE</addon>", "", true),
            (pair, "echo hello", false),
            ("<plugin>LuaCore</plugin><plugin>Config</plugin><addon>Sage</addon>", "", false),
            ("<plugin>Config</plugin><addon>Sage</addon>", "", false),
            ("<plugin>LuaCore</plugin><addon>Sage</addon>", "", false),
            ("<plugin>Config</plugin><plugin>LuaCore</plugin>", "", false),
            ("<plugin>Config</plugin><plugin>LuaCore</plugin><addon>FastCS</addon>", "", false),
            (&format!("{pair}<plugin>Config</plugin>"), "", false),
            (&format!("{pair}<addon>XIris</addon>"), "", false),
            (&format!("{pair}<addon>Custom</addon>"), "", false),
        ] {
            let settings = format!(
                r#"<settings><autoload>{startup}</autoload><profile name=""><initcommand>{init_command}</initcommand></profile></settings>"#
            );
            std::fs::write(&xml, &settings).unwrap();
            spec.keep_signed_in = false;
            spec.wrapper = GraphicsWrapper::Native;
            spec.eco = crystal_ipc::EcoMode::Full;
            let (full, _, plan) = build_windower_mmf_with_sync(&spec, &dir);
            assert_eq!(plan.check_config_start, matches, "{settings}");
            spec.keep_signed_in = true;
            spec.wrapper = GraphicsWrapper::DgVoodoo2;
            spec.eco = crystal_ipc::EcoMode::ZeroGpu { target_fps: 15 };
            let (low, _, plan) = build_windower_mmf_with_sync(&spec, &dir);
            assert_eq!(plan.check_config_start, matches, "{settings}");
            assert_eq!(full.init_plugins, low.init_plugins);
            assert_eq!(full.init_addons, low.init_addons);
            assert_eq!(std::fs::read_to_string(&xml).unwrap(), settings);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reports_fastcs_and_config_from_the_launch_plan_without_editing_either() {
        let dir = std::env::temp_dir().join(format!("crystal-fps-plan-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(dir.join("scripts")).unwrap();
        let spec = make_test_spec(GraphicsWrapper::Native, 1);
        let xml = dir.join("settings.xml");
        let init = dir.join("scripts/init.txt");
        for (startup, script, expected) in [
            ("<plugin>CONFIG</plugin><addon>FastCS</addon>", "", true),
            ("<plugin>Config</plugin>", "lua load fastcs", true),
            ("<addon>fastcs</addon>", "load Config.dll", true),
            ("", "load config; lua load fastcs", true),
            ("<addon>FastCS</addon>", "load ConfigTools", false),
            ("<plugin>Config</plugin>", "bind f5 lua load FastCS", false),
            ("", "lua load FastCSPlus; load config", false),
            ("", "", false),
        ] {
            let settings = format!("<settings><autoload>{startup}</autoload></settings>");
            std::fs::write(&xml, &settings).unwrap();
            std::fs::write(&init, script).unwrap();
            let (_, _, scheduled) = build_windower_mmf_with_sync(&spec, &dir);
            assert_eq!(scheduled.fastcs_with_config, expected, "{startup} / {script}");
            assert_eq!(std::fs::read_to_string(&xml).unwrap(), settings);
            assert_eq!(std::fs::read_to_string(&init).unwrap(), script);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn build_windower_mmf_preserves_exact_order_dedupes_init_txt_and_injects_luacore() {
        let dir = std::env::temp_dir().join(format!("crystal-windower-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Scripts").join("sub")).unwrap();
        std::fs::create_dir_all(dir.join("Plugins")).unwrap();
        std::fs::write(dir.join("Plugins").join("LuaCore.dll"), b"MZ").unwrap();

        // Mixed-case Settings.XML with intentionally non-alphabetical <autoload> order.
        std::fs::write(
            dir.join("Settings.XML"),
            r#"<settings>
                <autoload>
                    <plugin>ZebraPlugin</plugin>
                    <plugin>Timers</plugin>
                    <plugin>AlphaPlugin</plugin>
                    <addon>ZebraAddon</addon>
                    <addon>GearSwap</addon>
                    <addon>PacketFlow</addon>
                    <addon>AlphaAddon</addon>
                </autoload>
                <profile name="">
                    <alwaysenablegamepad>true</alwaysenablegamepad>
                </profile>
            </settings>"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("Scripts").join("Init.txt"),
            "load timers.dll; lua load gearswap\r\nexec sub/extra.txt\r\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("Scripts").join("sub").join("extra.txt"),
            "lua r PacketFlow\r\n",
        )
        .unwrap();

        let mut spec = make_test_spec(GraphicsWrapper::Native, 1);
        spec.block_unfocused_pad = false;
        let mmf = build_windower_mmf(&spec, &dir);
        assert_eq!(
            utf16_field_to_string(&mmf.init_addons),
            "ZebraAddon;AlphaAddon",
            "must preserve exact non-alphabetical order and dedupe init.txt + exec addons"
        );
        assert_eq!(
            utf16_field_to_string(&mmf.init_plugins),
            "LuaCore;ZebraPlugin;AlphaPlugin",
            "must prepend LuaCore and preserve non-alphabetical plugin order minus init.txt plugins"
        );
        assert_eq!(mmf.always_enable_gamepad, 1);

        // With `block_unfocused_pad = true`, mmf.always_enable_gamepad is forced off (0).
        spec.block_unfocused_pad = true;
        let mmf_blocked = build_windower_mmf(&spec, &dir);
        assert_eq!(mmf_blocked.always_enable_gamepad, 0);

        // init.txt-only user (empty <autoload>): LuaCore auto-injected iff init.txt doesn't load it.
        std::fs::write(dir.join("Settings.XML"), "<settings></settings>").unwrap();
        std::fs::write(dir.join("Scripts").join("Init.txt"), "lua load GearSwap\r\n").unwrap();
        let mmf_init_only = build_windower_mmf(&spec, &dir);
        assert_eq!(utf16_field_to_string(&mmf_init_only.init_addons), "");
        assert_eq!(utf16_field_to_string(&mmf_init_only.init_plugins), "LuaCore");

        // When init.txt already explicitly runs `load LuaCore` and <autoload> is empty: no duplicate prepend.
        std::fs::write(
            dir.join("Scripts").join("Init.txt"),
            "load LuaCore.dll\r\nlua load GearSwap\r\n",
        )
        .unwrap();
        let mmf_explicit_lc = build_windower_mmf(&spec, &dir);
        assert_eq!(utf16_field_to_string(&mmf_explicit_lc.init_plugins), "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quoted_bind_and_alias_in_init_txt_do_not_suppress_mmf_autoload_items() {
        let dir = std::env::temp_dir().join(format!("crystal-windower-quotes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        std::fs::write(dir.join("plugins").join("LuaCore.dll"), b"MZ").unwrap();
        std::fs::write(
            dir.join("settings.xml"),
            r#"<settings>
                <autoload>
                    <plugin>FFXIDB</plugin>
                    <addon>GearSwap</addon>
                    <addon>shortcuts</addon>
                    <addon>InitLoaded</addon>
                </autoload>
            </settings>"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("scripts").join("init.txt"),
            concat!(
                "bind ^r \"lua unload gearswap; lua load gearswap\"\r\n",
                "alias fixdb \"unload FFXIDB; load FFXIDB\"\r\n",
                "bind ^t \"input //lua load shortcuts\"; lua load InitLoaded\r\n",
            ),
        )
        .unwrap();

        let spec = make_test_spec(GraphicsWrapper::Native, 3);
        let mmf = build_windower_mmf(&spec, &dir);
        assert_eq!(
            utf16_field_to_string(&mmf.init_addons),
            "GearSwap;shortcuts",
            "quoted bind/alias statements must never suppress GearSwap or shortcuts from mmf.init_addons"
        );
        assert_eq!(
            utf16_field_to_string(&mmf.init_plugins),
            "LuaCore;FFXIDB",
            "quoted alias must never suppress FFXIDB from mmf.init_plugins"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keep_signed_in_display_sync_preserves_raw_always_enable_gamepad_across_relaunch() {
        let dir = std::env::temp_dir().join(format!("crystal-windower-pad-relaunch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.xml"),
            r#"<settings><profile name=""><alwaysenablegamepad>true</alwaysenablegamepad></profile></settings>"#,
        )
        .unwrap();

        // Launch 1: block_unfocused_pad = true masks mmf.always_enable_gamepad -> 0 for Hook.dll,
        // while WindowerDisplaySync retains the raw settings.xml flag (1).
        let mut spec = make_test_spec(GraphicsWrapper::Native, 3);
        spec.block_unfocused_pad = true;
        spec.virtual_config.pad_mode = Some("1,1,1,1,1,1".into());
        let (mmf, sync, _) = build_windower_mmf_with_sync(&spec, &dir);
        assert_eq!(mmf.always_enable_gamepad, 0);
        assert_eq!(sync.always_enable_gamepad, 1);

        let mut reg = crate::regvirt::VirtualRegistry::from_config(Region::Us, &spec.virtual_config);
        let h_cfg = reg
            .open(r"SOFTWARE\PlayOnlineUS\SquareEnix\FinalFantasyXI")
            .unwrap();
        reg.sync_windower_display(&sync, true);
        assert_eq!(
            reg.query(h_cfg, "padmode000"),
            Some(&crate::regvirt::RegValue::Sz("1,1,1,1,0,1".into()))
        );
        assert_eq!(reg.pad_background_override(), Some(false));

        // Keep-Signed-In Launch 2: user turns block_unfocused_pad OFF -> reapply restores '1'.
        reg.update_from_config(Region::Us, &spec.virtual_config);
        reg.sync_windower_display(&sync, false);
        assert_eq!(
            reg.query(h_cfg, "padmode000"),
            Some(&crate::regvirt::RegValue::Sz("1,1,1,1,1,1".into()))
        );
        assert_eq!(reg.pad_background_override(), Some(true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_pid_windower_redirect_rewrites_only_exact_hook_names() {
        assert_eq!(per_pid_mmf_name(1234), "Local\\CrystalWindowerMmf::1234");
        assert_eq!(per_pid_signal_name(1234), "Local\\CrystalWindowerSig::1234");

        assert_eq!(
            open_file_mapping_a_redirect("WindowerMMFSettingsHandler", 9001),
            Some("Local\\CrystalWindowerMmf::9001".into())
        );
        assert_eq!(
            open_file_mapping_a_redirect("windowermmfsettingshandler", 9001),
            None
        );
        assert_eq!(
            open_file_mapping_a_redirect("Local\\CrystalWindowerMmf::9001", 9001),
            None
        );
        assert_eq!(open_file_mapping_a_redirect("OtherMapping", 9001), None);

        assert_eq!(
            create_event_a_redirect("windower.signal-injection", 9001),
            Some("Local\\CrystalWindowerSig::9001".into())
        );
        assert_eq!(
            create_event_a_redirect("Windower.Signal-Injection", 9001),
            None
        );
        assert_eq!(
            create_event_a_redirect("Local\\CrystalWindowerSig::9001", 9001),
            None
        );
        assert_eq!(create_event_a_redirect("SomeOtherEvent", 9001), None);
    }

    #[test]
    fn hotpatch_prologue_detector_accepts_nop_and_int3_sleds_only() {
        assert!(can_hotpatch_prologue(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x8B, 0xFF]));
        assert!(can_hotpatch_prologue(&[0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0x8B, 0xFF]));
        // Already hooked or non-hotpatchable function -> falls back safely to mutex lock.
        assert!(!can_hotpatch_prologue(&[0xE9, 0x11, 0x22, 0x33, 0x44, 0xEB, 0xF9]));
        assert!(!can_hotpatch_prologue(&[0x90, 0x90, 0x90, 0x90, 0x90, 0x55, 0x8B]));
        assert!(!can_hotpatch_prologue(&[0x90, 0xCC, 0x90, 0x90, 0x90, 0x8B, 0xFF]));
    }

    #[cfg(all(windows, target_arch = "x86"))]
    #[test]
    fn windower_redirect_hooks_work_under_control_flow_guard() {
        use std::ffi::CString;
        use windows_sys::Win32::Foundation::{
            CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
            ERROR_INVALID_PARAMETER, INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingA, OpenFileMappingA, FILE_MAP_READ, PAGE_READWRITE,
        };
        use windows_sys::Win32::System::Threading::{
            CreateEventA, GetCurrentProcessId, SetEvent, WaitForSingleObject,
        };

        unsafe {
            let pid = GetCurrentProcessId();
            let mmf_name = CString::new(per_pid_mmf_name(pid)).unwrap();
            let sig_name = CString::new(per_pid_signal_name(pid)).unwrap();
            let h_map = CreateFileMappingA(
                INVALID_HANDLE_VALUE,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                4096,
                mmf_name.as_ptr().cast(),
            );
            assert!(!h_map.is_null());
            let h_sig = CreateEventA(std::ptr::null(), 1, 0, sig_name.as_ptr().cast());
            assert!(!h_sig.is_null());

            let guard = win32::test_install_redirect_guard();
            assert!(guard.is_some(), "expected hotpatchable Win32 OpenFileMappingA/CreateEventA");
            win32::test_set_redirect_active(true);

            // 1. Redirected OpenFileMappingA("WindowerMMFSettingsHandler") -> per-PID mapping.
            let opened = OpenFileMappingA(FILE_MAP_READ, 0, c"WindowerMMFSettingsHandler".as_ptr().cast());
            assert!(!opened.is_null(), "redirected OpenFileMappingA must open per-PID mapping");
            CloseHandle(opened);

            // 2. Unrelated OpenFileMappingA passes through to OpenFileMappingW with preserved error.
            let missing = OpenFileMappingA(FILE_MAP_READ, 0, c"CrystalNonExistentMapping_Test".as_ptr().cast());
            let missing_err = GetLastError();
            assert!(missing.is_null());
            assert_eq!(missing_err, ERROR_FILE_NOT_FOUND);

            // 3. NULL name OpenFileMappingA passes through with ERROR_INVALID_PARAMETER.
            let null_map = OpenFileMappingA(FILE_MAP_READ, 0, std::ptr::null());
            let null_err = GetLastError();
            assert!(null_map.is_null());
            assert_eq!(null_err, ERROR_INVALID_PARAMETER);

            // 4. Redirected CreateEventA("windower.signal-injection") -> opens existing per-PID event.
            let sig_opened = CreateEventA(std::ptr::null(), 0, 0, c"windower.signal-injection".as_ptr().cast());
            let sig_err = GetLastError();
            assert!(!sig_opened.is_null());
            assert_eq!(sig_err, ERROR_ALREADY_EXISTS);
            assert_ne!(SetEvent(sig_opened), 0);
            assert_eq!(WaitForSingleObject(h_sig, 0), 0);
            CloseHandle(sig_opened);

            // 5. Unnamed CreateEventA(NULL) passes through cleanly.
            let anon = CreateEventA(std::ptr::null(), 0, 0, std::ptr::null());
            assert!(!anon.is_null());
            CloseHandle(anon);

            // 6. After dropping the redirect guard, global name no longer redirects to per-PID mapping.
            drop(guard);
            let after_drop = OpenFileMappingA(FILE_MAP_READ, 0, c"WindowerMMFSettingsHandler".as_ptr().cast());
            assert!(after_drop.is_null());
            assert_eq!(GetLastError(), ERROR_FILE_NOT_FOUND);

            CloseHandle(h_sig);
            CloseHandle(h_map);
        }
    }
}

#[test]
fn review_windower_settings_skips_nested_example_and_real_branch_is_preserved() {
    let xml = concat!(
        "<settings><example><launcher><branch>template</branch></launcher></example>",
        "<launcher><branch>stable</branch></launcher>",
        "<autoload><group><addon>Nested</addon></group><addon>Real</addon></autoload></settings>",
    );
    let settings = parse_windower_settings_xml(xml, None);
    assert_eq!(
        (settings.branch, settings.addons),
        ("stable".to_string(), vec!["Real".to_string()])
    );
}

#[test]
fn review_windower_settings_init_templates_and_cdata() {
    let xml = concat!(
        "<settings><!-- <addon>Ignored</addon> -->",
        "<![CDATA[<profile name=''><initcommand>lua load Template</initcommand></profile>",
        "<autoload><addon>Template</addon></autoload>]]>",
        "<autoload note='2 > 1'><addon>Real</addon></autoload>",
        "<profile name=''><initcommand>lua load Desired</initcommand></profile></settings>",
    );
    let settings = parse_windower_settings_xml(xml, None);
    assert_eq!(
        (settings.init_command, settings.addons),
        ("lua load Desired".to_string(), vec!["Real".to_string()])
    );
}

#[test]
fn review_windower_settings_comment_control() {
    let xml = concat!(
        "<settings><!-- <launcher><branch>ignored</branch></launcher>",
        "<autoload><addon>Ignored</addon></autoload> -->",
        "<launcher><branch>preview/local</branch></launcher>",
        "<autoload><addon>Real</addon></autoload></settings>",
    );
    let settings = parse_windower_settings_xml(xml, None);
    assert_eq!(
        (settings.branch, settings.addons),
        ("preview/local".to_string(), vec!["Real".to_string()])
    );
}

#[test]
fn duplicate_autoload_keeps_first_block_and_profile_settings_when_launching() {
    let xml = concat!(
        "<settings><launcher><branch>pre<!-- note -->view</branch></launcher>",
        "<autoload><addon>Gear<!-- note -->Swap</addon></autoload><autoload><addon>Other</addon></autoload>",
        "<profiles><profile label=\"text name='FOO' > 2\" name='Alt'><width>1280</width></profile>",
        "<profile name=''><width>1920</width></profile></profiles></settings>",
    );
    let default = parse_windower_settings_xml(xml, None);
    assert_eq!(default.addons, ["GearSwap"]);
    assert_eq!(default.branch, "preview");
    assert_eq!(default.width, Some(1920));
    assert_eq!(
        parse_windower_settings_xml(xml, Some("Alt")).width,
        Some(1280)
    );
}
