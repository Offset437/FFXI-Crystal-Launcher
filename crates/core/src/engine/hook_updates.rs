#[cfg(not(test))]
use super::types::EngineAction;
use super::types::HookUpdateMsg;
use super::Engine;
use crate::discovery::{configured_tool_dir, discover_ashita_inis, discover_windower_profiles};
use crate::installer::{
    resolve_windower_install_dir,
    ToolInstallProgress,
};
use crate::tool_updates::{self, HookUpdateState};
use crystal_ipc::HookLayer;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self};
use std::sync::Arc;


use super::updates_tools::resolve_custom_tool_path;

pub(super) fn windower_path_eq(a: &str, b: &str) -> bool {
    let a = a.trim().trim_end_matches(['/', '\\']);
    let b = b.trim().trim_end_matches(['/', '\\']);
    if cfg!(windows) {
        a.len() == b.len()
            && a.bytes().zip(b.bytes()).all(|(x, y)| {
                let nx = if x == b'/' { b'\\' } else { x.to_ascii_lowercase() };
                let ny = if y == b'/' { b'\\' } else { y.to_ascii_lowercase() };
                nx == ny
            })
    } else {
        a == b
    }
}

pub(super) fn windower_dir_from_path(raw: &str) -> Option<PathBuf> {
    configured_tool_dir(raw, "Hook.dll")
}

impl Engine {
    pub(super) fn all_configured_extra_windower_paths(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for p in self
            .config
            .settings
            .windower_paths
            .iter()
            .map(String::as_str)
            .chain(
                self.config
                    .accounts
                    .iter()
                    .filter_map(|acc| acc.windower_path.as_deref()),
            )
        {
            let trimmed = p.trim();
            if !trimmed.is_empty() && !out.iter().any(|e| windower_path_eq(e, trimmed)) {
                out.push(trimmed.to_string());
            }
        }
        out
    }

    pub(super) fn default_windower_hook(&self) -> Option<PathBuf> {
        super::launch_ops::resolve_hook_dll_path(
            self.config.settings.windower_path.as_deref(),
            "Hook.dll",
        )
        .or_else(|| {
            self.discovered
                .windower_hook_dll
                .clone()
                .filter(|p| p.is_file())
        })
    }

    /// Resolve the effective `Hook.dll` path for an account, honoring any per-account Windower
    /// folder override before falling back to the global custom path and auto-discovery.
    pub(super) fn effective_windower_hook_for(
        &self,
        acc: &crate::config::AccountProfile,
    ) -> Option<PathBuf> {
        if let Some(raw) = acc
            .windower_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && let Some(found) = super::launch_ops::resolve_hook_dll_path(Some(raw), "Hook.dll")
        {
            return Some(found);
        }
        self.default_windower_hook()
    }

    /// Resolve the effective Windower folder for an account (for profile sync & display checks).
    /// When an account specifies a custom `windower_path` that is missing on disk, returns `None`
    /// rather than falling back to the global default folder (so writes never clobber default).
    pub(super) fn effective_windower_dir_for(
        &self,
        acc: &crate::config::AccountProfile,
    ) -> Option<PathBuf> {
        if let Some(raw) = acc
            .windower_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return windower_dir_from_path(raw);
        }
        self.resolved_windower_update_dir()
            .or_else(|| self.resolved_hook_dir(HookLayer::Windower4))
    }

    /// Cached Windower profile names for an account's effective Windower folder (zero disk I/O).
    pub(super) fn cached_windower_profiles_for(
        &self,
        acc: &crate::config::AccountProfile,
    ) -> &[String] {
        if let Some(raw) = acc
            .windower_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return self
                .cached_extra_windower_profiles
                .iter()
                .find(|(k, _)| windower_path_eq(k, raw))
                .map(|(_, list)| list.as_slice())
                .unwrap_or(&[]);
        }
        self.windower_profiles.as_slice()
    }

    /// Zero-I/O check of whether the account's configured Windower folder currently has `Hook.dll`
    /// available on disk (respects per-account custom folder overrides).
    pub(super) fn cached_windower_hook_available_for(
        &self,
        acc: &crate::config::AccountProfile,
    ) -> bool {
        if let Some(raw) = acc
            .windower_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return self
                .cached_extra_windower_hooks
                .iter()
                .find(|(k, _)| windower_path_eq(k, raw))
                .is_some_and(|(_, present)| *present);
        }
        self.cached_windower_hook_available
    }

    pub(super) fn is_hook_updating(&self, hook: HookLayer) -> bool {
        match hook {
            HookLayer::Windower4 => matches!(self.windower_update, HookUpdateState::Updating { .. }),
            HookLayer::Ashita4 => matches!(self.ashita_update, HookUpdateState::Updating { .. }),
            HookLayer::Vanilla => false,
        }
    }

    pub(super) fn is_hook_write_busy(&self, hook: HookLayer) -> bool {
        if self.is_hook_updating(hook) || self.hook_mgr.github_batch_busy {
            return true;
        }
        let tool = match hook {
            HookLayer::Windower4 => crate::hook_manager::HookManagerTool::Windower4,
            HookLayer::Ashita4 => crate::hook_manager::HookManagerTool::Ashita4,
            HookLayer::Vanilla => return false,
        };
        self.hook_mgr.busy_item.as_ref().is_some_and(|(t, _, _)| *t == tool)
    }

    pub(super) fn has_active_hook_host(&self, hook: HookLayer) -> bool {
        if self.running_count() > 0 || self.any_working() {
            return true;
        }
        self.config.accounts.iter().any(|acc| {
            if !self.supervisor.has_host(&acc.id) {
                return false;
            }
            let Some(sess) = self.sessions.get(&acc.id) else {
                return false;
            };
            if sess.shutdown_requested || sess.parked {
                return false;
            }
            match hook {
                HookLayer::Ashita4 => sess.bootstrapped_with_ashita || acc.hook == HookLayer::Ashita4,
                HookLayer::Windower4 => acc.hook == HookLayer::Windower4,
                HookLayer::Vanilla => false,
            }
        })
    }

    pub(super) fn take_pending_hook_launches(&mut self, hook: HookLayer) -> Vec<usize> {
        let mut matched = Vec::new();
        let accounts = &self.config.accounts;
        self.pending_hook_update_launches.retain(|&idx| {
            if accounts.get(idx).is_some_and(|a| a.hook == hook) {
                matched.push(idx);
                false
            } else {
                true
            }
        });
        matched
    }

    pub(super) fn resolved_hook_dir(&self, hook: HookLayer) -> Option<PathBuf> {
        let (cfg_raw, disc_path, dll) = match hook {
            HookLayer::Windower4 => (
                self.config.settings.windower_path.as_deref(),
                self.discovered.windower_hook_dll.as_deref(),
                "Hook.dll",
            ),
            HookLayer::Ashita4 => (
                self.config.settings.ashita_path.as_deref(),
                self.discovered.ashita_dll.as_deref(),
                "Ashita.dll",
            ),
            HookLayer::Vanilla => return None,
        };
        crate::discovery::resolve_tool_dir(cfg_raw, disc_path, dll).filter(|dir| dir.is_dir())
    }

    pub(super) fn resolved_windower_update_dir(&self) -> Option<PathBuf> {
        self.resolved_hook_dir(HookLayer::Windower4).or_else(|| {
            self.find_windower_exe()
                .and_then(|exe| exe.parent().map(PathBuf::from))
        })
    }

    pub(super) fn find_windower_exe(&self) -> Option<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Some(dir) = self
            .config
            .settings
            .windower_path
            .as_deref()
            .and_then(windower_dir_from_path)
        {
            dirs.push(dir);
        }
        if let Some(ref hook) = self.discovered.windower_hook_dll
            && let Some(parent) = hook.parent()
        {
            dirs.push(parent.to_path_buf());
        }
        let (prefix, _) = self.primary_wine_prefix_and_proton();
        dirs.push(resolve_windower_install_dir(prefix.as_deref(), &self.data_dir));
        dirs.into_iter()
            .map(|d| crate::util::join_case_insensitive(&d, std::ffi::OsStr::new("Windower.exe")))
            .find(|exe| exe.is_file())
    }

    pub(super) fn resolved_hook_dirs(&self) -> Vec<PathBuf> {
        let extra_paths = self.all_configured_extra_windower_paths();
        let mut dirs = Vec::new();
        let settings = &self.config.settings;
        let configured = [
            settings
                .windower_path
                .as_deref()
                .and_then(windower_dir_from_path),
            settings
                .ashita_path
                .as_deref()
                .and_then(|p| configured_tool_dir(p, "Ashita.dll")),
        ];
        for dir in configured
            .into_iter()
            .flatten()
            .chain(extra_paths.iter().filter_map(|p| windower_dir_from_path(p)))
        {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        for p in [
            self.discovered.windower_hook_dll.as_deref(),
            self.discovered.ashita_dll.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(parent) = p.parent() {
                let d = parent.to_path_buf();
                if !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
        }
        dirs
    }

    pub(super) fn refresh_hook_profiles(&mut self) {
        self.windower_profiles = discover_windower_profiles(
            self.config.settings.windower_path.as_deref(),
            self.discovered.windower_hook_dll.as_deref(),
        );
        self.cached_extra_windower_profiles.clear();
        for path in self.all_configured_extra_windower_paths() {
            let profiles = discover_windower_profiles(Some(&path), None);
            self.cached_extra_windower_profiles.insert(path, profiles);
        }
        self.ashita_inis = discover_ashita_inis(
            self.config.settings.ashita_path.as_deref(),
            self.discovered.ashita_dll.as_deref(),
        );
    }

    pub(super) fn add_windower_path(&mut self, raw: String, assign_to_account: Option<usize>) {
        let Some(path) = resolve_custom_tool_path(Some(raw), "Hook.dll", "windower.exe") else {
            self.logs.warn(
                "tools",
                "Ignored Windower path because neither Hook.dll nor Windower.exe was found there",
            );
            return;
        };
        let saved = if let Some(existing) = self
            .config
            .settings
            .windower_paths
            .iter()
            .find(|p| windower_path_eq(p, &path))
        {
            existing.clone()
        } else {
            self.config.settings.windower_paths.push(path.clone());
            self.logs.info("tools", format!("Saved Windower 4 path -> {path}"));
            path
        };
        if let Some(idx) = assign_to_account
            && let Some(acc) = self.config.accounts.get_mut(idx)
        {
            acc.windower_path = Some(saved.clone());
            self.logs.info(
                "tools",
                format!("Set Windower 4 path for '{}' -> {saved}", acc.name),
            );
        }
        self.refresh_hook_profiles();
        self.refresh_fs_probe_cache();
        self.save_config();
    }

    pub(super) fn remove_windower_path(&mut self, index: usize) {
        if index >= self.config.settings.windower_paths.len() {
            return;
        }
        let removed = self.config.settings.windower_paths.remove(index);
        for account in &mut self.config.accounts {
            if account
                .windower_path
                .as_deref()
                .is_some_and(|p| windower_path_eq(p, &removed))
            {
                account.windower_path = None;
            }
        }
        self.refresh_hook_profiles();
        self.refresh_fs_probe_cache();
        self.save_config();
        self.logs
            .info("tools", format!("Removed saved Windower 4 path -> {removed}"));
    }

    pub(super) fn set_account_windower_path(&mut self, idx: usize, path_index: Option<usize>) {
        let path = match path_index {
            Some(path_idx) => {
                let Some(found) = self.config.settings.windower_paths.get(path_idx).cloned() else {
                    return;
                };
                Some(found)
            }
            None => None,
        };
        if let Some(acc) = self.config.accounts.get_mut(idx) {
            acc.windower_path = path;
            self.save_config();
        }
    }

    pub(super) fn set_custom_hook_path(&mut self, hook: HookLayer, raw: Option<String>) {
        let (label, dll_name, exe_name, exe_display) = match hook {
            HookLayer::Windower4 => ("Windower 4", "Hook.dll", "windower.exe", "Windower.exe"),
            HookLayer::Ashita4 => ("Ashita v4", "Ashita.dll", "ashita-cli.exe", "Ashita-cli.exe"),
            HookLayer::Vanilla => return,
        };
        let had_input = raw.as_deref().is_some_and(|s| !s.trim().is_empty());
        let resolved = resolve_custom_tool_path(raw, dll_name, exe_name);
        if had_input && resolved.is_none() {
            self.logs.warn(
                "tools",
                format!(
                    "Ignored custom {label} path because neither {dll_name} nor {exe_display} was found there"
                ),
            );
            return;
        }
        match hook {
            HookLayer::Windower4 => {
                self.config.settings.windower_path = resolved.clone();
                self.pending_windower_plan = None;
            }
            HookLayer::Ashita4 => {
                self.config.settings.ashita_path = resolved.clone();
                self.pending_ashita_plan = None;
            }
            HookLayer::Vanilla => {}
        }
        self.refresh_hook_profiles();
        self.save_config();
        self.refresh_fs_probe_cache();
        self.logs.info(
            "tools",
            match resolved {
                Some(p) => format!("Set custom {label} path -> {p}"),
                None => format!("Cleared custom {label} path (using auto-detection)"),
            },
        );
        #[cfg(not(test))]
        self.dispatch(EngineAction::CheckHookUpdates);
    }

    pub(super) fn check_hook_updates(&mut self) {
        match self.resolved_windower_update_dir() {
            None => {
                self.windower_update = HookUpdateState::NotInstalled;
                self.pending_windower_plan = None;
            }
            Some(dir) if !self.windower_update.is_busy() => {
                self.windower_update = HookUpdateState::Checking;
                let tx = self.hook_update_tx.clone();
                std::thread::Builder::new()
                    .name("crystal-windower-check".into())
                    .spawn(move || {
                        let _ = tx.send(HookUpdateMsg::WindowerChecked(
                            tool_updates::check_windower_updates(&dir),
                        ));
                    })
                    .ok();
            }
            _ => {}
        }
        match self.resolved_hook_dir(HookLayer::Ashita4) {
            None => {
                self.ashita_update = HookUpdateState::NotInstalled;
                self.pending_ashita_plan = None;
            }
            Some(dir) if !self.ashita_update.is_busy() => {
                self.ashita_update = HookUpdateState::Checking;
                let tx = self.hook_update_tx.clone();
                std::thread::Builder::new()
                    .name("crystal-ashita-check".into())
                    .spawn(move || {
                        let _ = tx.send(HookUpdateMsg::AshitaChecked(
                            tool_updates::check_ashita_updates(&dir),
                        ));
                    })
                    .ok();
            }
            _ => {}
        }
    }

    pub(super) fn start_hook_update(&mut self, hook: HookLayer) {
        let (busy, label, dll_label) = match hook {
            HookLayer::Windower4 => (self.windower_update.is_busy(), "Windower 4", "Hook.dll"),
            HookLayer::Ashita4 => (self.ashita_update.is_busy(), "Ashita v4", "Ashita.dll"),
            HookLayer::Vanilla => return,
        };
        if busy
            || self.tool_install_job.as_ref().is_some_and(|j| j.active)
            || self.hook_mgr.github_batch_busy
            || self.hook_mgr.busy_item.is_some()
        {
            return;
        }
        if self.has_active_hook_host(hook) {
            self.logs.warn(
                "tools",
                format!(
                    "Close active or signed-in {} sessions before updating {label} so {dll_label} and plugins aren't locked",
                    if hook == HookLayer::Windower4 { "Windower" } else { "Ashita" }
                ),
            );
            return;
        }
        let dir = match hook {
            HookLayer::Windower4 => self.resolved_windower_update_dir(),
            HookLayer::Ashita4 => self.resolved_hook_dir(HookLayer::Ashita4),
            HookLayer::Vanilla => None,
        };
        let Some(dir) = dir else {
            match hook {
                HookLayer::Windower4 => self.windower_update = HookUpdateState::NotInstalled,
                HookLayer::Ashita4 => self.ashita_update = HookUpdateState::NotInstalled,
                HookLayer::Vanilla => {}
            }
            return;
        };

        let tx = self.hook_update_tx.clone();
        self.logs
            .info("tools", format!("Updating {label} in {}…", dir.display()));
        match hook {
            HookLayer::Windower4 => {
                self.windower_update_cancel.store(false, Ordering::Release);
                let cancel = Arc::clone(&self.windower_update_cancel);
                let cached_plan = self.pending_windower_plan.clone();
                self.windower_update = HookUpdateState::Updating {
                    percent: 5,
                    step: "Preparing Windower 4 update…".into(),
                };
                std::thread::Builder::new()
                    .name("crystal-windower-update".into())
                    .spawn(move || {
                        let plan = match cached_plan {
                            Some(p) if p.windower_dir == dir => p,
                            _ => {
                                let _ = tx.send(HookUpdateMsg::Progress {
                                    hook: HookLayer::Windower4,
                                    percent: 5,
                                    step: "Checking Windower 4 manifest…".into(),
                                });
                                match tool_updates::check_windower_updates(&dir) {
                                    Ok(p) => p,
                                    Err(err) => {
                                        let _ = tx.send(HookUpdateMsg::WindowerDone {
                                            result: Err(err),
                                            version_label: String::new(),
                                            windower_dir: dir,
                                        });
                                        return;
                                    }
                                }
                            }
                        };
                        let version_label = plan.version_label();
                        let res = if !plan.has_updates() {
                            Ok(tool_updates::WindowerUpdateReport {
                                review_addons: plan.library_note.is_some(),
                                summary: plan.library_note.unwrap_or_else(|| format!("Windower 4 is already up to date ({version_label})")),
                            })
                        } else {
                            let tx_prog = tx.clone();
                            tool_updates::apply_windower_updates_report(&plan, cancel, |percent, step| {
                                let _ = tx_prog.send(HookUpdateMsg::Progress {
                                    hook: HookLayer::Windower4,
                                    percent,
                                    step,
                                });
                            })
                        };
                        let _ = tx.send(HookUpdateMsg::WindowerDone {
                            result: res,
                            version_label,
                            windower_dir: dir,
                        });
                    })
                    .ok();
            }
            HookLayer::Ashita4 => {
                self.ashita_update_cancel.store(false, Ordering::Release);
                let cancel = Arc::clone(&self.ashita_update_cancel);
                let cached_plan = self.pending_ashita_plan.clone();
                self.ashita_update = HookUpdateState::Updating {
                    percent: 5,
                    step: "Preparing Ashita v4 update…".into(),
                };
                std::thread::Builder::new()
                    .name("crystal-ashita-update".into())
                    .spawn(move || {
                        let plan = match cached_plan {
                            Some(p) if p.ashita_dir == dir => p,
                            _ => {
                                let _ = tx.send(HookUpdateMsg::Progress {
                                    hook: HookLayer::Ashita4,
                                    percent: 5,
                                    step: "Checking Ashita v4 repository…".into(),
                                });
                                match tool_updates::check_ashita_updates(&dir) {
                                    Ok(p) => p,
                                    Err(err) => {
                                        let _ = tx.send(HookUpdateMsg::AshitaDone {
                                            result: Err(err),
                                            version_label: String::new(),
                                        });
                                        return;
                                    }
                                }
                            }
                        };
                        let version_label = plan.version_label();
                        if !plan.needs_update {
                            let _ = tx.send(HookUpdateMsg::AshitaDone {
                                result: Ok((dir.join("Ashita.dll"), format!("Ready at {}", dir.display()))),
                                version_label,
                            });
                            return;
                        }
                        let (prog_tx, prog_rx) = mpsc::channel::<ToolInstallProgress>();
                        let tx_fwd = tx.clone();
                        let fwd = std::thread::Builder::new()
                            .name("crystal-ashita-prog".into())
                            .spawn(move || {
                                while let Ok(p) = prog_rx.recv() {
                                    if p.active {
                                        let _ = tx_fwd.send(HookUpdateMsg::Progress {
                                            hook: HookLayer::Ashita4,
                                            percent: p.percent,
                                            step: p.step,
                                        });
                                    } else if p.succeeded {
                                        // Keep the installer's summary of any preserved local addons.
                                        return Some(p.detail);
                                    }
                                }
                                None
                            })
                            .ok();
                        let res = tool_updates::apply_ashita_updates(&plan, cancel, prog_tx)
                            .map_err(|e| e.to_string());
                        let detail = fwd.and_then(|h| h.join().ok()).flatten()
                            .unwrap_or_else(|| format!("Ready at {}", dir.display()));
                        let _ = tx.send(HookUpdateMsg::AshitaDone {
                            result: res.map(|dll| (dll, detail)),
                            version_label,
                        });
                    })
                    .ok();
            }
            HookLayer::Vanilla => {}
        }
    }

    pub(super) fn cancel_hook_update(&self, hook: HookLayer) {
        match hook {
            HookLayer::Windower4 => {
                self.windower_update_cancel.store(true, Ordering::Release);
                self.logs.info("tools", "Cancelling Windower 4 update...");
            }
            HookLayer::Ashita4 => {
                self.ashita_update_cancel.store(true, Ordering::Release);
                self.logs.info("tools", "Cancelling Ashita v4 update...");
            }
            HookLayer::Vanilla => {}
        }
    }

    pub(super) fn drain_hook_update_msgs(&mut self) -> (bool, Vec<usize>) {
        let mut changed = false;
        let mut auto_apply_windower = false;
        let mut auto_apply_ashita = false;
        let mut launches = Vec::new();
        while let Ok(msg) = self.hook_update_rx.try_recv() {
            match msg {
                HookUpdateMsg::WindowerChecked(Ok(plan)) => {
                    if plan.has_updates() {
                        let (summary, badge) = plan.summary_and_badge();
                        self.logs
                            .info("tools", format!("Windower 4 update available: {summary}"));
                        self.pending_windower_plan = Some(plan);
                        self.windower_update = HookUpdateState::Available { summary, badge };
                        if self.config.settings.auto_update_hooks
                            && !self.tool_install_job.as_ref().is_some_and(|j| j.active)
                            && !self.has_active_hook_host(HookLayer::Windower4)
                        {
                            auto_apply_windower = true;
                        }
                    } else if let Some(note) = plan.library_note {
                        self.logs.warn("tools", note);
                        self.pending_windower_plan = None;
                        self.windower_update = HookUpdateState::ReviewAddons;
                    } else {
                        let version_label = plan.version_label();
                        self.logs
                            .info("tools", format!("Windower 4 is up to date ({version_label})"));
                        self.pending_windower_plan = None;
                        self.windower_update = HookUpdateState::UpToDate { version_label };
                    }
                }
                HookUpdateMsg::WindowerChecked(Err(err)) => {
                    self.logs
                        .warn("tools", format!("Windower 4 update check failed: {err}"));
                    self.windower_update = HookUpdateState::Error(err);
                }
                HookUpdateMsg::AshitaChecked(Ok(plan)) => {
                    if plan.needs_update {
                        let (summary, badge) = plan.summary_and_badge();
                        self.logs
                            .info("tools", format!("Ashita v4 update available: {summary}"));
                        self.pending_ashita_plan = Some(plan);
                        self.ashita_update = HookUpdateState::Available { summary, badge };
                        if self.config.settings.auto_update_hooks
                            && !self.tool_install_job.as_ref().is_some_and(|j| j.active)
                            && !self.has_active_hook_host(HookLayer::Ashita4)
                        {
                            auto_apply_ashita = true;
                        }
                    } else {
                        let version_label = plan.version_label();
                        self.logs
                            .info("tools", format!("Ashita v4 is up to date ({version_label})"));
                        self.pending_ashita_plan = None;
                        self.ashita_update = HookUpdateState::UpToDate { version_label };
                    }
                }
                HookUpdateMsg::AshitaChecked(Err(err)) => {
                    self.logs
                        .warn("tools", format!("Ashita v4 update check failed: {err}"));
                    self.ashita_update = HookUpdateState::Error(err);
                }
                HookUpdateMsg::Progress {
                    hook,
                    percent,
                    step,
                } => {
                    let state = HookUpdateState::Updating { percent, step };
                    match hook {
                        HookLayer::Windower4 => self.windower_update = state,
                        HookLayer::Ashita4 => self.ashita_update = state,
                        HookLayer::Vanilla => {}
                    }
                }
                HookUpdateMsg::WindowerDone {
                    result,
                    version_label,
                    windower_dir,
                } => {
                    let queued = self.take_pending_hook_launches(HookLayer::Windower4);
                    match result {
                        Ok(report) => {
                            self.pending_windower_plan = None;
                            self.windower_update = if report.review_addons {
                                self.logs.warn("tools", report.summary);
                                HookUpdateState::ReviewAddons
                            } else {
                                self.logs.info("tools", report.summary);
                                HookUpdateState::UpToDate { version_label }
                            };
                            let hook_dll = crate::util::join_case_insensitive(
                                &windower_dir,
                                std::ffi::OsStr::new("Hook.dll"),
                            );
                            if self.discovered.windower_hook_dll.is_none() && hook_dll.is_file() {
                                self.discovered.windower_hook_dll = Some(hook_dll);
                            }
                            self.refresh_hook_profiles();
                            self.refresh_fs_probe_cache();
                            self.reset_session_status_prefix(&queued, "Updating");
                            launches.extend(queued);
                        }
                        Err(err) => {
                            self.reset_session_status_prefix(&queued, "Updating");
                            self.finish_hook_update_err(HookLayer::Windower4, err);
                        }
                    }
                }
                HookUpdateMsg::AshitaDone {
                    result,
                    version_label,
                } => {
                    let queued = self.take_pending_hook_launches(HookLayer::Ashita4);
                    match result {
                        Ok((dll, detail)) => {
                            self.logs.info(
                                "tools",
                                format!("Updated Ashita v4 ({version_label}) · {detail}"),
                            );
                            self.pending_ashita_plan = None;
                            self.ashita_update = HookUpdateState::UpToDate { version_label };
                            if self.discovered.ashita_dll.is_none() && dll.is_file() {
                                self.discovered.ashita_dll = Some(dll);
                            }
                            self.refresh_hook_profiles();
                            self.refresh_fs_probe_cache();
                            self.reset_session_status_prefix(&queued, "Updating");
                            launches.extend(queued);
                        }
                        Err(err) => {
                            self.reset_session_status_prefix(&queued, "Updating");
                            self.finish_hook_update_err(HookLayer::Ashita4, err);
                        }
                    }
                }
            }
            changed = true;
        }
        if auto_apply_windower {
            self.start_hook_update(HookLayer::Windower4);
        }
        if auto_apply_ashita {
            self.start_hook_update(HookLayer::Ashita4);
        }
        (changed, launches)
    }

    fn finish_hook_update_err(&mut self, hook: HookLayer, err: String) {
        let label = match hook {
            HookLayer::Windower4 => "Windower 4",
            HookLayer::Ashita4 => "Ashita v4",
            HookLayer::Vanilla => return,
        };
        if err == "Cancelled" {
            self.logs.info("tools", format!("{label} update cancelled"));
            match hook {
                HookLayer::Windower4 => {
                    self.windower_update = self
                        .pending_windower_plan
                        .as_ref()
                        .map(|p| {
                            let (summary, badge) = p.summary_and_badge();
                            HookUpdateState::Available { summary, badge }
                        })
                        .unwrap_or(HookUpdateState::NotInstalled);
                }
                HookLayer::Ashita4 => {
                    self.ashita_update = self
                        .pending_ashita_plan
                        .as_ref()
                        .map(|p| {
                            let (summary, badge) = p.summary_and_badge();
                            HookUpdateState::Available { summary, badge }
                        })
                        .unwrap_or(HookUpdateState::NotInstalled);
                }
                HookLayer::Vanilla => {}
            }
        } else {
            self.logs
                .warn("tools", format!("{label} update failed: {err}"));
            match hook {
                HookLayer::Windower4 => {
                    self.pending_windower_plan = None;
                    self.windower_update = HookUpdateState::Error(err);
                }
                HookLayer::Ashita4 => {
                    self.pending_ashita_plan = None;
                    self.ashita_update = HookUpdateState::Error(err);
                }
                HookLayer::Vanilla => {}
            }
        }
    }

    // ─── Official installer & launch-tool spawners ───────────────────────────

}
