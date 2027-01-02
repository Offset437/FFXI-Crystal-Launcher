use crate::assets::CrystalAssets;
use crate::widgets::{is_bidi_control, spawn_path_picker};
use crate::{CrystalApp, RailMenu};
use crystal_core::{
    ffxiah_server_id, i18n_fmt as fmt, is_japanese, t, windows_desktop, AppSnapshot, Engine,
    EngineAction, HookUpdateState, LogEntry, MonitorInfo, ReleaseUpdateState, UpdateJobProgress,
    VanaClock,
};
use crystal_ipc::LogLevel;
use gpui_kit::*;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, Default)]
struct CloseWorkInputs<'a> {
    running_count: usize,
    pending_sign_ins: bool,
    update_job: Option<&'a UpdateJobProgress>,
    install_job_active: bool,
    prereq_job_active: bool,
    tool_install_job_active: bool,
    dg_job_active: bool,
    xiris_job_active: bool,
    windower_update: Option<&'a HookUpdateState>,
    ashita_update: Option<&'a HookUpdateState>,
    hook_busy_item: bool,
    hook_github_batch_busy: bool,
    release_update: Option<&'a ReleaseUpdateState>,
}

impl CloseWorkInputs<'_> {
    fn from_snapshot(snap: &AppSnapshot) -> CloseWorkInputs<'_> {
        CloseWorkInputs {
            running_count: snap.shutdown_all.count,
            pending_sign_ins: snap.has_pending_sign_ins(),
            update_job: snap.update_job.as_ref(),
            install_job_active: snap.install_job.as_ref().is_some_and(|j| j.active),
            prereq_job_active: snap.prereq_job.as_ref().is_some_and(|j| j.active),
            tool_install_job_active: snap.tool_install_job.as_ref().is_some_and(|j| j.active),
            dg_job_active: snap.dg_job.as_ref().is_some_and(|j| j.active),
            xiris_job_active: snap.xiris_job.as_ref().is_some_and(|j| j.active),
            windower_update: Some(&snap.windower_update),
            ashita_update: Some(&snap.ashita_update),
            hook_busy_item: snap.hook_manager.busy_item.is_some(),
            hook_github_batch_busy: snap.hook_manager.github_batch_busy,
            release_update: Some(&snap.release_update),
        }
    }

    fn has_active_tool_or_update_task(&self) -> bool {
        self.prereq_job_active
            || self.tool_install_job_active
            || self.dg_job_active
            || self.xiris_job_active
            || matches!(self.windower_update, Some(HookUpdateState::Updating { .. }))
            || matches!(self.ashita_update, Some(HookUpdateState::Updating { .. }))
            || self.hook_busy_item
            || self.hook_github_batch_busy
            || matches!(
                self.release_update,
                Some(ReleaseUpdateState::Downloading { .. } | ReleaseUpdateState::Applying { .. })
            )
    }

    fn task_warning(&self) -> Option<&'static str> {
        if self.install_job_active {
            Some(t("An official FFXI download or setup task is in progress. Wait for it to finish before closing."))
        } else if self.dg_job_active {
            Some(t("Crystal is setting up dgVoodoo2. Wait for setup to finish before closing."))
        } else if self.has_active_tool_or_update_task() {
            Some(t("A setup or update is in progress. Wait for it to finish before closing."))
        } else {
            let job = self.update_job.filter(|job| job.active)?;
            Some(if job.is_verify {
                t("File verification is currently in progress. Wait for it to finish or cancel before closing.")
            } else {
                t("Game files are being updated. Wait for the update to finish or cancel it before closing.")
            })
        }
    }

    fn has_active_background_work(&self) -> bool {
        self.pending_sign_ins || self.running_count > 0 || self.task_warning().is_some()
    }

    fn message(&self) -> String {
        // Work can finish while the prompt is open. Leave the decision with the player.
        match (self.running_count, self.task_warning()) {
            (0, None) if self.pending_sign_ins => {
                t("Keep the launcher open and retry on Home to save your changes.").into()
            }
            (0, None) => t("Crystal is ready to close.").into(),
            (0, Some(warning)) => warning.into(),
            (count, None) => fmt::close_running_only(count),
            (count, Some(_)) => fmt::close_running_and_bg(count),
        }
    }
}

pub(crate) enum ClosePrompt {
    Confirm(crystal_core::engine::GameQuitScope),
    Waiting { deadline: Instant, games: Vec<String> },
    Stopped,
}

impl ClosePrompt {
    // Only a completed wait can request automatic quit. Refusal and timeout disarm it.
    fn finished(&mut self, now: Instant, pending: impl FnOnce(&[String]) -> Option<usize>) -> bool {
        let Self::Waiting { deadline, games } = self else { return false };
        if now < *deadline {
            match pending(games) {
                Some(0) => {
                    *self = Self::Confirm(Default::default());
                    return true;
                }
                Some(_) => return false,
                None => {}
            }
        }
        *self = Self::Stopped;
        false
    }
}

pub(crate) fn close_confirmation_message(snap: &AppSnapshot) -> String {
    CloseWorkInputs::from_snapshot(snap).message()
}

impl CrystalApp {
    fn has_active_background_work(snap: &AppSnapshot) -> bool {
        CloseWorkInputs::from_snapshot(snap).has_active_background_work()
    }

    pub(crate) fn poll_game_quit(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(prompt @ ClosePrompt::Waiting { .. }) = self.close_prompt.as_mut() else {
            return false;
        };
        if prompt.finished(Instant::now(), |ids| self.engine.pending_quit_games(ids))
            && !Self::has_active_background_work(&self.engine.snapshot())
        {
            self.quit_launcher(false, cx);
            return true;
        }
        if !matches!(prompt, ClosePrompt::Waiting { .. }) {
            cx.notify();
        }
        false
    }

    pub(crate) fn quit_launcher(&mut self, shutdown_games: bool, cx: &mut Context<Self>) {
        if shutdown_games {
            let Some(ClosePrompt::Confirm(scope)) = self.close_prompt.as_ref() else {
                return;
            };
            if *scope != self.engine.game_quit_scope() {
                // Never extend an old confirmation to a newly launched or replaced game.
                self.close_prompt = Some(ClosePrompt::Stopped);
                cx.notify();
                return;
            }
            if let Some(games) = self.engine.begin_game_quit() {
                self.close_prompt = Some(ClosePrompt::Waiting {
                    deadline: Instant::now() + Duration::from_secs(45),
                    games,
                });
                cx.notify();
                return;
            }
        }
        self.force_quit = true;
        windows_desktop::clear_tray();
        if shutdown_games {
            self.engine.shutdown_running_hosts_and_wait();
        }
        self.engine.shutdown_idle_hosts();
        cx.quit();
    }

    pub(crate) fn handle_should_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.force_quit {
            self.clear_hotkey_capture_silent();
            windows_desktop::clear_tray();
            self.engine.shutdown_idle_hosts();
            return true;
        }
        self.clear_hotkey_capture_silent();
        let snap = self.engine.snapshot();
        if snap.settings.close_to_tray && windows_desktop::close_to_tray() {
            return false;
        }
        if matches!(self.close_prompt, Some(ClosePrompt::Waiting { .. }))
            || Self::has_active_background_work(&snap)
        {
            windows_desktop::activate_existing_instance();
            window.activate_window();
            self.close_prompt
                .get_or_insert_with(|| ClosePrompt::Confirm(self.engine.game_quit_scope()));
            cx.notify();
            return false;
        }
        windows_desktop::clear_tray();
        self.engine.shutdown_idle_hosts();
        true
    }

    pub(crate) fn probe_primary_dirs_installed(&mut self, snap: &AppSnapshot) -> (bool, bool) {
        let primary = snap
            .installations
            .iter()
            .find(|i| !i.patch_locked)
            .or_else(|| snap.installations.first());
        let Some(inst) = primary else {
            return (false, false);
        };
        let now = Instant::now();
        if let Some((ref f_dir, ref p_dir, checked_at, f_ok, p_ok)) = self.install_dir_probe_cache
            && f_dir == &inst.ffxi_dir
            && p_dir == &inst.pol_dir
            && now.duration_since(checked_at) < Duration::from_secs(2)
        {
            return (f_ok, p_ok);
        }
        let f_ok = !inst.ffxi_dir.is_empty() && std::path::Path::new(&inst.ffxi_dir).is_dir();
        let p_ok = !inst.pol_dir.is_empty() && std::path::Path::new(&inst.pol_dir).is_dir();
        self.install_dir_probe_cache =
            Some((inst.ffxi_dir.clone(), inst.pol_dir.clone(), now, f_ok, p_ok));
        (f_ok, p_ok)
    }

    pub fn submit_lookbar_search(&mut self, cx: &mut Context<Self>) {
        let q = self.look_query.trim();
        let encoded = url_encode(q);
        let snap = self.engine.snapshot();
        let sid = ffxiah_server_id(&snap.settings.ah_server);
        let url = if self.look_scope == 0 {
            if encoded.is_empty() {
                "https://www.bg-wiki.com/ffxi/Main_Page".to_string()
            } else {
                format!("https://www.bg-wiki.com/ffxi/Special:Search?search={encoded}")
            }
        } else if encoded.is_empty() {
            format!("https://www.ffxiah.com/?sid={sid}")
        } else {
            format!("https://www.ffxiah.com/search/item?q={encoded}&sid={sid}")
        };
        if self.look_scope == 1 && !q.is_empty() {
            self.ah_modal_open = true;
            self.engine.dispatch(EngineAction::LookupMarketQuote {
                query: q.to_string(),
                stack: self.ah_stack,
            });
            self.look_focused = false;
            self.ah_server_menu_open = false;
            cx.notify();
            return;
        }
        open_url_in_browser(&url, cx);
        self.look_focused = false;
        self.ah_server_menu_open = false;
        cx.notify();
    }

    pub fn prompt_import_playonline(&mut self, cx: &mut Context<Self>) {
        spawn_path_picker(
            true,
            false,
            t("Select PlayOnline Viewer login_w.bin"),
            cx,
            |app, path, cx| {
                app.dispatch(
                    EngineAction::ImportFromPlayOnline {
                        path: Some(path),
                        region: None,
                    },
                    cx,
                );
            },
        );
    }

    pub fn commit_companion_arg_edit(&mut self, cx: &mut Context<Self>) {
        let Some((path, draft)) = self.companion_arg_edit.take() else {
            return;
        };
        let privacy_mode = self.engine.snapshot().settings.privacy_mode;
        if let Some(arguments) =
            crate::system_pane::resolve_companion_arg_commit(privacy_mode, &draft)
        {
            self.dispatch(EngineAction::SaveCompanionArguments { path, arguments }, cx);
        } else {
            cx.notify();
        }
    }

    pub fn commit_group_draft(&mut self, cx: &mut Context<Self>) {
        let name = self.group_name_draft.trim().to_string();
        self.group_name_draft.clear();
        self.group_input_active = false;
        self.rail_menu = RailMenu::None;
        if !name.is_empty() && name != "••••••••" {
            self.dispatch(EngineAction::SaveAccountGroup(name), cx);
        } else {
            cx.notify();
        }
    }

    pub fn commit_group_rename(&mut self, cx: &mut Context<Self>) {
        let Some((group_id, draft)) = self.group_rename_edit.take() else {
            return;
        };
        let new_name = draft.trim().to_string();
        if !new_name.is_empty() && new_name != "••••••••" {
            self.dispatch(EngineAction::RenameAccountGroup { group_id, new_name }, cx);
        } else {
            cx.notify();
        }
    }

    pub fn push_ui_warn(&mut self, target: &str, message: impl Into<String>) {
        let secs = current_unix_secs();
        let (hh, mm, ss) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
        if self.ui_logs.len() >= 128 {
            self.ui_logs.remove(0);
        }
        self.ui_logs.push(LogEntry {
            timestamp: format!("{hh:02}:{mm:02}:{ss:02}"),
            level: LogLevel::Warn,
            target: target.to_string(),
            message: message.into(),
        });
    }
}

pub(crate) fn url_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub(crate) fn validate_safe_browser_url(raw_url: &str) -> Option<&str> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty()
        || trimmed.len() > 2048
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || is_bidi_control(c))
    {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let rest = if bytes
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https://"))
    {
        &trimmed[8..]
    } else if bytes
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"http://"))
    {
        &trimmed[7..]
    } else {
        return None;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() {
        return None;
    }
    Some(trimmed)
}

pub fn open_url_in_browser(url: &str, cx: &App) {
    let Some(clean) = validate_safe_browser_url(url) else {
        return;
    };
    #[cfg(windows)]
    {
        let _ = cx;
        let url_owned = clean.to_owned();
        // Run ShellExecuteW on a dedicated STA worker thread so Windows never re-enters GPUI's
        // WndProc (e.g. WM_ACTIVATE/WM_KILLFOCUS) while the UI thread holds an AppCell borrow.
        let _ = std::thread::Builder::new()
            .name("crystal-open-url".into())
            .spawn(move || {
                #[link(name = "ole32")]
                unsafe extern "system" {
                    fn CoInitializeEx(pv_reserved: *const core::ffi::c_void, dw_co_init: u32)
                        -> i32;
                    fn CoUninitialize();
                }
                #[link(name = "shell32")]
                unsafe extern "system" {
                    fn ShellExecuteW(
                        hwnd: *mut core::ffi::c_void,
                        lp_operation: *const u16,
                        lp_file: *const u16,
                        lp_parameters: *const u16,
                        lp_directory: *const u16,
                        n_show_cmd: i32,
                    ) -> isize;
                }
                const COINIT_APARTMENTTHREADED: u32 = 0x2;
                const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
                const SW_SHOWNORMAL: i32 = 1;
                let op: [u16; 5] = [b'o' as u16, b'p' as u16, b'e' as u16, b'n' as u16, 0];
                let mut wide: Vec<u16> = url_owned.encode_utf16().collect();
                wide.push(0);
                // SAFETY: `op` and `wide` are NUL-terminated UTF-16 buffers valid for this
                // off-UI-thread COM-initialized ShellExecuteW call; zero `cmd.exe` shell
                // metacharacter interpretation occurs.
                unsafe {
                    let hr = CoInitializeEx(
                        core::ptr::null(),
                        COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
                    );
                    let _ = ShellExecuteW(
                        core::ptr::null_mut(),
                        op.as_ptr(),
                        wide.as_ptr(),
                        core::ptr::null(),
                        core::ptr::null(),
                        SW_SHOWNORMAL,
                    );
                    if hr >= 0 {
                        CoUninitialize();
                    }
                }
            });
    }
    #[cfg(not(windows))]
    {
        cx.open_url(clean);
    }
}

pub fn open_folder_in_system(dir: &std::path::Path, cx: &App) {
    if dir.as_os_str().is_empty()
        || dir
            .to_string_lossy()
            .chars()
            .any(|c| c.is_control() || is_bidi_control(c))
    {
        return;
    }
    #[cfg(windows)]
    {
        let _ = cx;
        let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
    }
    #[cfg(not(windows))]
    {
        cx.open_with_system(dir);
    }
}

pub(crate) fn parse_data_dir() -> PathBuf {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--data-dir" {
            if let Some(val) = args.next() {
                return PathBuf::from(val);
            }
        } else if let Some(val) = arg.strip_prefix("--data-dir=") {
            return PathBuf::from(val);
        }
    }
    Engine::default_data_dir()
}

pub(crate) fn collect_platform_monitors(cx: &App) -> Vec<MonitorInfo> {
    let mut raw: Vec<(i32, i32, i32, i32)> = cx
        .displays()
        .into_iter()
        .map(|d| {
            let b = d.visible_bounds();
            let x = f32::from(b.origin.x).round() as i32;
            let y = f32::from(b.origin.y).round() as i32;
            let width = f32::from(b.size.width).round().max(1.0) as i32;
            let height = f32::from(b.size.height).round().max(1.0) as i32;
            (x, y, width, height)
        })
        .collect();
    raw.sort_by_key(|&(x, y, _, _)| (x, y));
    raw.into_iter()
        .enumerate()
        .map(|(index, (x, y, width, height))| {
            let primary = index == 0;
            MonitorInfo {
                index,
                output_name: None,
                label: if primary {
                    if is_japanese() {
                        format!("ディスプレイ {} (メイン)", index + 1)
                    } else {
                        format!("Display {} (Primary)", index + 1)
                    }
                } else {
                    fmt::display_label(index + 1)
                },
                x,
                y,
                width,
                height,
                scale_percent: 100,
                primary,
            }
        })
        .collect()
}

static EMBEDDED_HOST_EXE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/embedded_pol.exe"));

fn host_entry_allowed(path: &Path, directory: bool) -> bool {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) => return err.kind() == std::io::ErrorKind::NotFound,
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    if directory {
        return meta.is_dir();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return false;
        }
    }
    meta.is_file()
}

fn packaged_host(data_dir: &Path, launcher_dir: Option<&Path>, bytes: &[u8]) -> Option<PathBuf> {
    use crystal_core::util::{sha256_file_hex, sha256_hex, write_private_atomic};

    let hash = sha256_hex(bytes);
    let matches = |path: &Path| sha256_file_hex(path).is_ok_and(|h| h == hash);
    let stage = |dir: &Path| {
        let path = dir.join("pol.exe");
        if !host_entry_allowed(&path, false) {
            return None;
        }
        if !matches(&path) {
            // A second instance may have published the same host during our write.
            let _ = write_private_atomic(&path, bytes);
            if !matches(&path) {
                return None;
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
        }
        Some(path)
    };

    // Windows also uses Runtime for 1.2.x ReShade and dgVoodoo data. Never
    // sweep this directory, even after upgrading or reusing a matching host.
    let runtime = data_dir.join("runtime");
    if host_entry_allowed(&runtime, true) {
        if let Some(path) = stage(&runtime) {
            return Some(path);
        }
        // A running Windows client can hold the standard host open.
        let slot = runtime.join(&hash[..8]);
        if host_entry_allowed(&slot, true)
            && let Some(path) = stage(&slot)
        {
            return Some(path);
        }
    }

    let beside = launcher_dir?.join("pol.exe");
    (host_entry_allowed(&beside, false) && matches(&beside)).then_some(beside)
}

pub(crate) fn discover_host_exe(data_dir: &Path) -> PathBuf {
    let exe = std::env::current_exe().ok();
    if !EMBEDDED_HOST_EXE.is_empty() {
        // An empty path leaves launch unavailable. Never pick an unrelated
        // host from a working directory or parent of a packaged launcher.
        let dir = exe.as_deref().and_then(Path::parent);
        return packaged_host(data_dir, dir, EMBEDDED_HOST_EXE).unwrap_or_default();
    }

    // Development builds without an embedded host can use Cargo outputs.
    let rel_candidates = [
        "pol.exe",
        "dist/CrystalLauncher/pol.exe",
        "target/i686-pc-windows-msvc/release/pol.exe",
        "target/i686-pc-windows-msvc/debug/pol.exe",
        "target/i686-pc-windows-gnu/release/pol.exe",
        "target/i686-pc-windows-gnu/debug/pol.exe",
    ];
    if let Some(exe) = exe {
        let mut dir = exe.parent();
        for _ in 0..4 {
            let Some(cur) = dir else { break };
            for rel in rel_candidates {
                let cand = cur.join(rel);
                if cand.is_file() {
                    return cand;
                }
            }
            dir = cur.parent();
        }
    }
    for rel in rel_candidates {
        let cand = PathBuf::from(rel);
        if cand.is_file() {
            return cand;
        }
    }
    if cfg!(target_os = "windows") {
        PathBuf::from("target/i686-pc-windows-msvc/debug/pol.exe")
    } else {
        PathBuf::from("target/i686-pc-windows-gnu/release/pol.exe")
    }
}

pub(crate) fn load_window_icon(assets: &CrystalAssets) -> Option<std::sync::Arc<image::RgbaImage>> {
    let bytes = AssetSource::load(assets, "crystal.png").ok()??;
    let img = image::load_from_memory_with_format(bytes.as_ref(), image::ImageFormat::Png).ok()?;
    Some(std::sync::Arc::new(img.into_rgba8()))
}

pub(crate) fn compute_initial_window_dims(avail_w: f32, avail_h: f32) -> ((f32, f32), (f32, f32)) {
    let safe_w = (avail_w - 32.0).max(640.0);
    let safe_h = (avail_h - 48.0).max(480.0);
    let min_w = 900.0_f32.min(safe_w);
    let min_h = 650.0_f32.min(safe_h);
    let init_w = 1440.0_f32.min(safe_w).max(min_w);
    let init_h = 900.0_f32.min(safe_h).max(min_h);
    ((init_w, init_h), (min_w, min_h))
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PollCadenceInputs {
    pub(crate) hotkey_capturing: bool,
    pub(crate) controller_bench: bool,
    pub(crate) working_anim: bool,
    pub(crate) active_pad_hotkeys_running: bool,
    pub(crate) window_active: bool,
    pub(crate) hidden_or_min: bool,
}

pub(crate) fn choose_poll_interval_ms(input: PollCadenceInputs) -> u64 {
    if input.hotkey_capturing || input.controller_bench || input.working_anim {
        16
    } else if input.active_pad_hotkeys_running {
        33
    } else if input.hidden_or_min {
        400
    } else if input.window_active {
        50
    } else {
        200
    }
}

fn clock_key_from_unix_secs(unix_secs: i64) -> (u8, u8, u8) {
    let vana = VanaClock::from_unix_secs(unix_secs);
    let earth_min = unix_secs.div_euclid(60).rem_euclid(60) as u8;
    (vana.hour as u8, vana.minute as u8, earth_min)
}

pub(crate) fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn current_clock_key() -> (u8, u8, u8) {
    clock_key_from_unix_secs(current_unix_secs() as i64)
}

pub(crate) fn japanese_font_fallbacks() -> FontFallbacks {
    static FALLBACKS: std::sync::OnceLock<FontFallbacks> = std::sync::OnceLock::new();
    FALLBACKS
        .get_or_init(|| {
            #[cfg(target_os = "windows")]
            let fonts = vec![
                "Yu Gothic UI".into(),
                "Meiryo".into(),
                "MS UI Gothic".into(),
                "Noto Sans CJK JP".into(),
            ];
            #[cfg(not(target_os = "windows"))]
            let fonts = vec![
                "Noto Sans CJK JP".into(),
                "Noto Sans JP".into(),
                "IPAexGothic".into(),
                "IPAGothic".into(),
                "VL Gothic".into(),
                "TakaoPGothic".into(),
                "Source Han Sans JP".into(),
            ];
            FontFallbacks::from_fonts(fonts)
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_fixture(name: &str) -> PathBuf {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("crystal-{name}-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        root
    }

    #[core::prelude::v1::test]
    fn host_install_upgrade_and_reuse_preserve_runtime_files() {
        use std::fs;
        let root = host_fixture("upgrade");
        let runtime = root.join(if cfg!(windows) { "Runtime" } else { "runtime" });
        let files = [
            "reshade/ReShade.ini",
            "reshade/reshade-shaders/Shaders/Saved.fx",
            "dgvoodoo/2.87.6/dgVoodoo.conf",
            "Windower/addons/custom/user.lua",
            "12345678/keep.ini",
        ];
        for file in files {
            let path = runtime.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, file).unwrap();
        }
        for bytes in [b"old", b"new", b"new"] {
            let host = packaged_host(&root, None, bytes).unwrap();
            assert_eq!(host, root.join("runtime/pol.exe"));
            assert_eq!(fs::read(host).unwrap(), bytes);
            for file in files {
                assert_eq!(fs::read_to_string(runtime.join(file)).unwrap(), file);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[core::prelude::v1::test]
    fn blocked_host_uses_a_matching_slot_or_identical_sidecar() {
        use std::fs;
        let root = host_fixture("blocked");
        let runtime = root.join("runtime");
        let standard = runtime.join("pol.exe");
        let slot = runtime.join(&crystal_core::util::sha256_hex(b"new")[..8]);
        let beside = root.join("pol.exe");
        fs::create_dir_all(&standard).unwrap();
        fs::write(standard.join("keep"), "player").unwrap();
        fs::create_dir(&slot).unwrap();
        fs::write(slot.join("keep"), "player").unwrap();
        fs::write(&beside, "old").unwrap();
        let fallback = packaged_host(&root, Some(&root), b"new").unwrap();
        assert_eq!(fallback, slot.join("pol.exe"));
        assert_eq!(fs::read(&fallback).unwrap(), b"new");
        fs::remove_file(&fallback).unwrap();
        fs::create_dir(fallback).unwrap();
        assert!(packaged_host(&root, Some(&root), b"new").is_none());
        assert_eq!(fs::read(&beside).unwrap(), b"old");
        fs::write(&beside, "new").unwrap();
        assert_eq!(packaged_host(&root, Some(&root), b"new"), Some(beside));
        for dir in [slot, standard] {
            assert_eq!(fs::read(dir.join("keep")).unwrap(), b"player");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[core::prelude::v1::test]
    fn host_install_does_not_follow_redirected_paths() {
        use std::fs;
        use std::os::unix::fs::symlink;
        let root = host_fixture("links");
        let runtime = root.join("runtime");
        let user = root.join("custom");
        fs::create_dir(&user).unwrap();
        symlink(&user, &runtime).unwrap();
        assert!(packaged_host(&root, None, b"new").is_none());
        fs::remove_file(&runtime).unwrap();
        fs::create_dir(&runtime).unwrap();
        let external = user.join("pol.exe");
        fs::write(&external, "player").unwrap();
        symlink(&external, runtime.join("pol.exe")).unwrap();
        symlink(&user, runtime.join(&crystal_core::util::sha256_hex(b"new")[..8])).unwrap();
        assert!(packaged_host(&root, None, b"new").is_none());
        assert_eq!(fs::read(external).unwrap(), b"player");
        fs::remove_dir_all(root).unwrap();
    }

    #[core::prelude::v1::test]
    fn poll_interval_adapts_by_foreground_and_activity() {
        let base = PollCadenceInputs {
            hotkey_capturing: false,
            controller_bench: false,
            working_anim: false,
            active_pad_hotkeys_running: false,
            window_active: false,
            hidden_or_min: false,
        };
        assert_eq!(choose_poll_interval_ms(base), 200);
        assert_eq!(
            choose_poll_interval_ms(PollCadenceInputs {
                window_active: true,
                ..base
            }),
            50
        );
        assert_eq!(
            choose_poll_interval_ms(PollCadenceInputs {
                hidden_or_min: true,
                ..base
            }),
            400
        );
        // Hidden/minimized takes priority over stale window_active.
        assert_eq!(
            choose_poll_interval_ms(PollCadenceInputs {
                window_active: true,
                hidden_or_min: true,
                ..base
            }),
            400
        );
        // Global pad hotkeys while games run stay at 33 ms even in background/tray.
        assert_eq!(
            choose_poll_interval_ms(PollCadenceInputs {
                active_pad_hotkeys_running: true,
                hidden_or_min: true,
                ..base
            }),
            33
        );
        // 16 ms only when capturing, on active controller bench, or animating Working bar.
        assert_eq!(
            choose_poll_interval_ms(PollCadenceInputs {
                hotkey_capturing: true,
                ..base
            }),
            16
        );
        assert_eq!(
            choose_poll_interval_ms(PollCadenceInputs {
                controller_bench: true,
                ..base
            }),
            16
        );
        assert_eq!(
            choose_poll_interval_ms(PollCadenceInputs {
                working_anim: true,
                ..base
            }),
            16
        );
    }

    #[core::prelude::v1::test]
    fn clock_key_only_changes_on_displayed_minute_boundaries() {
        // 1_009_810_800 is exact Vana'diel epoch (00:00 Vana'diel, :00 Earth second).
        let t0 = 1_009_810_800;
        let k0 = clock_key_from_unix_secs(t0);
        assert_eq!(k0.0, 0);
        assert_eq!(k0.1, 0);
        // 10 Earth seconds later: still 00:00 Vana'diel (250 Vana secs < 10 Vana mins) and same Earth min.
        assert_eq!(clock_key_from_unix_secs(t0 + 10), k0);
        // 24 Earth seconds later: Vana'diel advances 10 minutes (00:10).
        let k24 = clock_key_from_unix_secs(t0 + 24);
        assert_ne!(k24, k0);
        assert_eq!(k24.1, 10);
        assert_eq!(k24.2, k0.2);
        // 60 Earth seconds later: Earth minute advances by 1.
        let k60 = clock_key_from_unix_secs(t0 + 60);
        assert_eq!(k60.2, (k0.2 + 1) % 60);
    }

    #[core::prelude::v1::test]
    fn browser_url_validator_blocks_command_injection_and_non_http_schemes() {
        assert_eq!(
            validate_safe_browser_url("  https://www.playonline.com/ff11us/index.shtml  "),
            Some("https://www.playonline.com/ff11us/index.shtml")
        );
        assert_eq!(
            validate_safe_browser_url("HTTP://www.ffxiah.com/item/4378/?sid=28"),
            Some("HTTP://www.ffxiah.com/item/4378/?sid=28")
        );
        assert_eq!(validate_safe_browser_url("https://"), None);
        assert_eq!(
            validate_safe_browser_url("file:///C:/Windows/System32/calc.exe"),
            None
        );
        assert_eq!(validate_safe_browser_url("javascript:alert(1)"), None);
        assert_eq!(
            validate_safe_browser_url("https://example.com/a\nb"),
            None
        );
        assert_eq!(
            validate_safe_browser_url("https://example.com/\u{202E}exe.txt"),
            None
        );
        assert_eq!(
            validate_safe_browser_url("https://example.com/path with spaces"),
            None
        );
    }

    #[core::prelude::v1::test]
    fn browser_url_validator_handles_multibyte_utf8_without_panicking() {
        assert_eq!(
            validate_safe_browser_url("http://éxample.com"),
            Some("http://éxample.com")
        );
        assert_eq!(
            validate_safe_browser_url("http://日本語.jp/news?page=1"),
            Some("http://日本語.jp/news?page=1")
        );
        assert_eq!(
            validate_safe_browser_url("https://日本語.jp/path"),
            Some("https://日本語.jp/path")
        );
        assert_eq!(validate_safe_browser_url("日本語テストURL"), None);
        assert_eq!(validate_safe_browser_url("éééééééé"), None);
    }

    #[core::prelude::v1::test]
    fn initial_window_dims_clamp_cleanly_on_small_or_hidpi_displays() {
        let ((w, h), (mw, mh)) = compute_initial_window_dims(2560.0, 1440.0);
        assert_eq!((w, h), (1440.0, 900.0));
        assert_eq!((mw, mh), (900.0, 650.0));

        // 1920x1080 at 150% fractional Wayland scaling = 1280x720 logical
        let ((w2, h2), (mw2, mh2)) = compute_initial_window_dims(1280.0, 720.0);
        assert_eq!((w2, h2), (1248.0, 672.0));
        assert_eq!((mw2, mh2), (900.0, 650.0));
    }

    #[core::prelude::v1::test]
    fn unsaved_sign_ins_require_a_choice_before_quit() {
        let work = CloseWorkInputs {
            pending_sign_ins: true,
            ..Default::default()
        };
        assert!(work.has_active_background_work());
        assert!(work.message().contains(t(
            "Keep the launcher open and retry on Home to save your changes."
        )));
        let saved = CloseWorkInputs {
            pending_sign_ins: false,
            ..work
        };
        assert!(!saved.has_active_background_work());
    }

    #[core::prelude::v1::test]
    fn game_quit_wait_completes_once_and_disarms_on_refusal_or_timeout() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(45);
        let waiting = || ClosePrompt::Waiting { deadline, games: vec!["one".into()] };
        let mut prompt = waiting();
        assert!(!prompt.finished(now + Duration::from_secs(30), |_| Some(1)));
        assert!(prompt.finished(now + Duration::from_secs(31), |_| Some(0)));
        assert!(!prompt.finished(now + Duration::from_secs(32), |_| Some(0)));

        for (at, remaining) in [(now, None), (deadline, Some(1)), (deadline, Some(0))] {
            let mut prompt = waiting();
            assert!(!prompt.finished(at, |_| remaining));
            assert!(matches!(prompt, ClosePrompt::Stopped));
            assert!(!prompt.finished(deadline + Duration::from_secs(1), |_| Some(0)));
        }
    }

    #[core::prelude::v1::test]
    fn open_close_prompt_tracks_setup_update_verification_and_completion() {
        let idle = CloseWorkInputs::default();
        let setup = CloseWorkInputs { dg_job_active: true, ..idle };
        assert!(setup.message().contains("dgVoodoo2"));
        let mut job = UpdateJobProgress { active: true, ..Default::default() };
        let during = CloseWorkInputs { update_job: Some(&job), ..idle };
        assert!(during.has_active_background_work());
        let updating = during.message();
        assert_eq!(updating, t("Game files are being updated. Wait for the update to finish or cancel it before closing."));
        job.is_verify = true;
        let checking = CloseWorkInputs { update_job: Some(&job), ..idle };
        assert_ne!(checking.message(), updating);
        assert_eq!(checking.message(), t("File verification is currently in progress. Wait for it to finish or cancel before closing."));
        job.active = false;
        let done = CloseWorkInputs { update_job: Some(&job), ..idle };
        assert!(!done.has_active_background_work());
        assert_eq!(done.message(), t("Crystal is ready to close."));
        assert_eq!(idle.message(), done.message());
        assert_eq!(CloseWorkInputs { running_count: 2, ..setup }.message(), fmt::close_running_and_bg(2));
        assert_eq!(CloseWorkInputs { running_count: 2, ..done }.message(), fmt::close_running_only(2));
    }

    #[core::prelude::v1::test]
    fn close_confirmation_includes_wrapper_hook_addon_and_release_jobs() {
        let idle = CloseWorkInputs::default();
        assert!(!idle.has_active_background_work());
        assert!(!idle.has_active_tool_or_update_task());

        assert!(CloseWorkInputs { dg_job_active: true, ..idle }.has_active_background_work());
        assert!(CloseWorkInputs { xiris_job_active: true, ..idle }.has_active_background_work());
        assert!(CloseWorkInputs { hook_busy_item: true, ..idle }.has_active_background_work());
        assert!(CloseWorkInputs { hook_github_batch_busy: true, ..idle }.has_active_background_work());
        assert!(CloseWorkInputs { hook_github_batch_busy: true, ..idle }.has_active_tool_or_update_task());

        let updating = HookUpdateState::Updating { percent: 40, step: "Downloading".into() };
        let checking = HookUpdateState::Checking;
        assert!(CloseWorkInputs { windower_update: Some(&updating), ..idle }.has_active_background_work());
        assert!(CloseWorkInputs { ashita_update: Some(&updating), ..idle }.has_active_background_work());
        assert!(!CloseWorkInputs { windower_update: Some(&checking), ..idle }.has_active_background_work());

        let downloading = ReleaseUpdateState::Downloading { version: "1.3.0".into() };
        let applying = ReleaseUpdateState::Applying { version: "1.3.0".into() };
        let rel_checking = ReleaseUpdateState::Checking;
        assert!(CloseWorkInputs { release_update: Some(&downloading), ..idle }.has_active_background_work());
        assert!(CloseWorkInputs { release_update: Some(&applying), ..idle }.has_active_background_work());
        assert!(!CloseWorkInputs { release_update: Some(&rel_checking), ..idle }.has_active_background_work());
    }
}
