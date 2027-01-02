use super::updates_tools::probe_install_versions;
use super::Engine;
use crate::config::{Installation, LauncherConfig};
use crate::discovery::{
    discover_environment_in, discover_monitors, DiscoveredEnvironment,
    probe_game_compat_for_install, unique_install_id,
};
use crate::import::{
    discover_playonline_member_files, forest_data_dir, import_from_forest, import_from_playonline,
    ImportBundle,
};
use crate::pol_codecs::{discover_pol_portrait_dir, list_pol_portrait_sheets};
use crate::windows_desktop;
use crystal_ipc::{GraphicsWrapper, Region};
use std::path::{Path, PathBuf};


use super::import_merge::{
    apply_bundle_to_state, normalize_proton_runner_override, rebind_placeholder_retail_accounts,
    resolve_custom_game_dirs, same_install_dir, set_install_region,
};

pub(super) fn primary_wine_installation(config: &LauncherConfig) -> Option<&Installation> {
    config.installations.iter()
        .filter(|i| i.wine_prefix.is_some())
        // Keep the first unlocked installation, or the first private one as a fallback.
        .min_by_key(|i| i.patch_locked)
}

pub(super) fn discover_for_profile(data_dir: &Path, config: &LauncherConfig) -> DiscoveredEnvironment {
    let hint = config.settings.install_prefix_dir.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let prefix = primary_wine_installation(config).and_then(|i| i.wine_prefix.as_deref());
    discover_environment_in(data_dir, prefix, hint.as_slice())
}

impl Engine {
    pub(super) fn refresh_install_metadata(&mut self) {
        self.install_versions = probe_install_versions(&self.config.installations);
        self.game_compat = probe_game_compat_for_install(
            &self.config.installations,
            self.selected_install_id(),
        );
        let pol_dirs: Vec<&str> = self
            .config
            .installations
            .iter()
            .map(|i| i.pol_dir.as_str())
            .collect();
        self.pol_portrait_dir = discover_pol_portrait_dir(&pol_dirs);
        self.pol_portrait_sheets = self
            .pol_portrait_dir
            .as_deref()
            .map(list_pol_portrait_sheets)
            .unwrap_or_default();
    }

    pub(super) fn primary_wine_prefix_and_proton(&self) -> (Option<String>, Option<String>) {
        primary_wine_installation(&self.config)
            .map(|i| (i.wine_prefix.clone(), i.proton_path.clone()))
            .unwrap_or((None, None))
    }

    pub(super) fn warn_live_install_change(&self) {
        self.logs.warn(
            "discovery",
            crate::t("Close the game before changing its installation or runtime."),
        );
    }

    // Discovery and imports can reuse a missing folder or rebind an account.
    // Retain the links and paths that are still in use across those merges.
    fn running_installs(&self) -> Vec<(String, Installation)> {
        self.config
            .accounts
            .iter()
            .filter(|a| self.account_using_install(&a.id))
            .filter_map(|a| {
                self.config
                    .installations
                    .iter()
                    .find(|i| i.id == a.install_id)
                    .map(|i| (a.id.clone(), i.clone()))
            })
            .collect()
    }

    fn keep_running_installs(&mut self, running: Vec<(String, Installation)>) {
        let mut changed = false;
        for (id, original) in running {
            if let Some(acc) = self.config.accounts.iter_mut().find(|a| a.id == id)
                && acc.install_id != original.id
            {
                acc.install_id.clone_from(&original.id);
                changed = true;
            }
            if let Some(inst) = self
                .config
                .installations
                .iter_mut()
                .find(|i| i.id == original.id)
                && *inst != original
            {
                *inst = original;
                changed = true;
            }
        }
        if changed {
            self.warn_live_install_change();
        }
    }

    pub(super) fn discover_installs(&mut self) {
        let running = self.running_installs();
        self.discovered = discover_for_profile(&self.data_dir, &self.config);
        self.monitors = discover_monitors();
        self.refresh_hook_profiles();
        self.refresh_installer_status();
        let mut added = 0usize;
        for inst in &self.discovered.installations {
            if !self
                .config
                .installations
                .iter()
                .any(|e| same_install_dir(&e.ffxi_dir, &inst.ffxi_dir))
            {
                let mut inst = inst.clone();
                let base = if inst.id.trim().is_empty() { "retail" } else { inst.id.trim() };
                inst.id = unique_install_id(base, &self.config.installations);
                self.config.installations.insert(0, inst);
                added += 1;
            }
        }
        let corrected =
            super::import_merge::correct_browsed_eu(&mut self.config.installations, &self.logs);
        let rebound = rebind_placeholder_retail_accounts(&mut self.config, &self.logs);
        self.keep_running_installs(running);
        self.refresh_install_metadata();
        self.spawn_retail_update_checks();
        self.refresh_fs_probe_cache();
        self.maybe_auto_install_dgvoodoo();
        self.logs.info(
            "discovery",
            format!(
                "Install scan finished: {} detected ({} new), Windower={}, Ashita={}",
                self.discovered.installations.len(),
                added,
                self.discovered.windower_hook_dll.is_some(),
                self.discovered.ashita_dll.is_some()
            ),
        );
        if added > 0 || rebound > 0 || corrected {
            self.save_config();
        }
    }

    pub(super) fn set_custom_game_dir(&mut self, raw_path: PathBuf) {
        match resolve_custom_game_dirs(&raw_path, &self.config.installations) {
            Ok((ffxi_path, pol_path, region, wine_prefix)) => {
                let ffxi_str = ffxi_path.to_string_lossy().into_owned();
                let pol_str = pol_path.to_string_lossy().into_owned();
                let default_wrapper = if cfg!(target_os = "windows") {
                    GraphicsWrapper::DgVoodoo2
                } else {
                    GraphicsWrapper::DxvkD3d8
                };
                let previous_prefix = primary_wine_installation(&self.config)
                    .and_then(|i| i.wine_prefix.clone());
                // Downloads repairs the first retail installation. Prefer an exact match
                // over a missing placeholder, including when browsing a secondary install.
                let running = self.running_installs();
                let installs = &mut self.config.installations;
                let matches = |i: &Installation| same_install_dir(&i.ffxi_dir, &ffxi_str);
                if installs.iter().any(|i| i.patch_locked && matches(i)) {
                    self.logs.warn("discovery", "This game folder belongs to a patch-locked installation.");
                    return;
                }
                let matching = installs.iter().position(matches);
                if let Some(index) = matching.or_else(|| {
                    installs.iter().position(|i| {
                        !i.patch_locked
                            && !Path::new(&i.ffxi_dir).is_dir()
                            && !running.iter().any(|(_, active)| active.id == i.id)
                    })
                }) {
                    let mut existing = installs.remove(index);
                    let reused = matching.is_none().then(|| existing.id.clone());
                    if matching.is_none() || !Path::new(&existing.ffxi_dir).is_dir() {
                        existing.ffxi_dir = ffxi_str.clone();
                        existing.wine_prefix = wine_prefix;
                    } else if existing.wine_prefix.is_none() {
                        existing.wine_prefix = wine_prefix;
                    }
                    if !same_install_dir(&existing.pol_dir, &pol_str)
                        || !Path::new(&existing.pol_dir).is_dir()
                    {
                        existing.pol_dir = pol_str.clone();
                    }
                    set_install_region(&mut existing, region);
                    installs.insert(0, existing);
                    // A missing placeholder can retain account links, but the replacement
                    // folder must not inherit a different client's repair failure.
                    if let Some(id) = reused {
                        self.clear_install_result(&id);
                    }
                } else {
                    let id = format!(
                        "custom-{}",
                        match region {
                            Region::Us => "us",
                            Region::Eu => "eu",
                            Region::Jp => "jp",
                        }
                    );
                    let unique_id = unique_install_id(&id, &self.config.installations);
                    self.config.installations.insert(
                        0,
                        Installation {
                            id: unique_id,
                            name: format!("FINAL FANTASY XI ({})", region.label()),
                            region,
                            ffxi_dir: ffxi_str.clone(),
                            pol_dir: pol_str.clone(),
                            patch_locked: false,
                            wrapper: default_wrapper,
                            wine_prefix,
                            proton_path: None,
                        },
                    );
                }
                let _ = rebind_placeholder_retail_accounts(&mut self.config, &self.logs);
                self.keep_running_installs(running);
                let prefix = primary_wine_installation(&self.config)
                    .and_then(|i| i.wine_prefix.as_deref());
                self.discovered.refresh_managed_tools(
                    &self.data_dir,
                    prefix,
                    previous_prefix.as_deref(),
                );
                self.refresh_hook_profiles();
                // Browse only changes the default. Keep explicit choices and active jobs.
                if !self.installer_region_selected
                    && !self.install_job.as_ref().is_some_and(|job| job.active)
                    && self.installer_region != region
                {
                    self.installer_region = region;
                    self.refresh_installer_status();
                }
                self.refresh_install_metadata();
                self.refresh_fs_probe_cache();
                self.save_config();
                self.spawn_retail_update_checks();
                self.maybe_auto_install_dgvoodoo();
                self.logs.info(
                    "discovery",
                    format!("Configured FFXI installation folder -> {ffxi_str} (POL: {pol_str})"),
                );
            }
            Err(err) => {
                self.logs.warn("discovery", err);
            }
        }
    }

    pub(super) fn set_install_proton_path(&mut self, install_id: &str, path: Option<String>) {
        let normalized = normalize_proton_runner_override(path);
        if let Some(inst) = self
            .config
            .installations
            .iter_mut()
            .find(|i| i.id == install_id)
        {
            let inst_name = inst.name.clone();
            inst.proton_path = normalized.clone();
            self.save_config();
            self.refresh_fs_probe_cache();
            self.logs.info(
                "runner",
                match normalized {
                    Some(p) => {
                        format!("Set custom Proton / Wine runner for '{inst_name}' -> {p}")
                    }
                    None => format!(
                        "Cleared custom Proton / Wine runner for '{inst_name}' (using auto-detection)"
                    ),
                },
            );
        }
    }

    pub(super) fn resolve_prefix_target_install_idx(&self) -> Option<usize> {
        self.config
            .accounts
            .get(self.selected_account)
            .and_then(|a| {
                self.config
                    .installations
                    .iter()
                    .position(|i| i.id == a.install_id)
            })
            .or_else(|| self.config.installations.iter().position(|i| !i.patch_locked))
            .or_else(|| (!self.config.installations.is_empty()).then_some(0))
    }

    pub(super) fn automatic_wine_prefix(&self, idx: usize) -> Option<String> {
        let inst = self.config.installations.get(idx)?;
        #[cfg(not(windows))]
        for dir in [&inst.ffxi_dir, &inst.pol_dir] {
            if let Some(pfx) = crate::winreg::find_wine_prefix_root(Path::new(dir)) {
                return Some(pfx.to_string_lossy().into_owned());
            }
        }
        // Steam can keep the game in common/ and its Proton prefix in compatdata/.
        self.discovered
            .installations
            .iter()
            .find(|i| i.ffxi_dir == inst.ffxi_dir)
            .and_then(|i| i.wine_prefix.clone())
    }

    pub(super) fn set_install_wine_prefix(&mut self, install_id: &str, path: Option<String>) {
        let Some(idx) = self
            .config
            .installations
            .iter()
            .position(|i| i.id == install_id)
        else {
            return;
        };
        if self
            .config
            .accounts
            .iter()
            .any(|a| a.install_id == install_id && self.account_using_install(&a.id))
        {
            self.warn_live_install_change();
            return;
        }
        let previous = primary_wine_installation(&self.config).and_then(|i| i.wine_prefix.clone());
        self.config.installations[idx].wine_prefix = path
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty())
            .or_else(|| self.automatic_wine_prefix(idx));
        let prefix = primary_wine_installation(&self.config).and_then(|i| i.wine_prefix.as_deref());
        self.discovered
            .refresh_managed_tools(&self.data_dir, prefix, previous.as_deref());
        self.refresh_hook_profiles();
        self.refresh_install_metadata();
        self.refresh_fs_probe_cache();
        self.save_config();
    }

    pub(super) fn set_install_prefix_dir(&mut self, dir: Option<String>) {
        if self.install_job.as_ref().is_some_and(|job| {
            job.active && job.stage == crate::installer::InstallStage::RunningSetup
        }) {
            self.logs.warn("installer", "Wait for setup to finish before changing the install folder.");
            return;
        }
        self.config.settings.install_prefix_dir = dir
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        self.save_config();
        self.discover_installs();
        if let Some(ref pfx) = self.installer_status.linux_prefix {
            self.logs
                .info("installer", format!("Install folder set to {}", pfx.display()));
        }
    }

    pub(super) fn import_from_playonline_action(
        &mut self,
        path: Option<PathBuf>,
        region: Option<Region>,
    ) {
        let candidates: Vec<(Region, PathBuf)> = if let Some(explicit) = path {
            let inferred_region = region.unwrap_or_else(|| {
                let norm = explicit.to_string_lossy().to_ascii_lowercase();
                self.config
                    .installations
                    .iter()
                    .find(|i| {
                        !i.pol_dir.is_empty() && norm.starts_with(&i.pol_dir.to_ascii_lowercase())
                    })
                    .or_else(|| self.config.installations.iter().find(|i| !i.patch_locked))
                    .map(|i| i.region)
                    .unwrap_or(Region::Us)
            });
            vec![(inferred_region, explicit)]
        } else {
            discover_playonline_member_files(&self.config.installations)
        };
        if candidates.is_empty() {
            self.logs.warn(
                "import",
                "No PlayOnline Viewer login_w.bin detected — browse for login_w.bin manually.",
            );
            return;
        }
        let mut first_empty: Option<PathBuf> = None;
        let mut first_err: Option<String> = None;
        for (resolved_region, login_w_path) in candidates {
            let install_id = self
                .config
                .installations
                .iter()
                .find(|i| !i.patch_locked && i.region == resolved_region)
                .or_else(|| self.config.installations.iter().find(|i| !i.patch_locked))
                .map(|i| i.id.clone());
            match import_from_playonline(&login_w_path, resolved_region, install_id.as_deref()) {
                Ok(bundle) if !bundle.accounts.is_empty() => {
                    self.apply_import_bundle(bundle);
                    return;
                }
                Ok(_) => {
                    if first_empty.is_none() {
                        first_empty = Some(login_w_path);
                    }
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err.to_string());
                    }
                }
            }
        }
        if let Some(empty_path) = first_empty {
            self.logs.warn(
                "import",
                format!(
                    "PlayOnline member file {} has no active member accounts",
                    empty_path.display()
                ),
            );
        } else if let Some(err) = first_err {
            self.logs
                .error("import", format!("PlayOnline import failed: {err}"));
        }
    }

    pub(super) fn import_from_forest_action(&mut self) {
        match forest_data_dir() {
            Some(dir) => match import_from_forest(&dir) {
                Ok(bundle) => self.apply_import_bundle(bundle),
                Err(err) => self
                    .logs
                    .error("import", format!("Forest import failed: {err}")),
            },
            None => self.logs.warn("import", "Forest data folder not found"),
        }
    }

    pub(super) fn apply_import_bundle(&mut self, bundle: ImportBundle) {
        let source = bundle.source_name;
        let before = self.vault.clone();
        let previous = self.config.clone();
        let running = self.running_installs();
        let summary = apply_bundle_to_state(&mut self.config, &mut self.vault, bundle);
        self.keep_running_installs(running);
        if !self.save_config() {
            // Never save a password against an ID whose profile did not commit.
            self.config = previous;
            self.vault = before;
            self.logs.warn(
                "import",
                "Import cancelled. Could not save account settings.",
            );
            return;
        }
        self.config.settings.language.activate();
        if summary.hotkeys_updated {
            self.hotkeys
                .apply(self.config.settings.global_hotkeys, &self.config.settings.hotkeys);
        }
        if summary.enable_start_with_windows {
            let _ = windows_desktop::set_start_with_windows(true);
            self.config.settings.start_with_windows = windows_desktop::starts_with_windows();
            self.save_config();
        }

        self.refresh_hook_profiles();
        self.revalidate_social_account_id();
        self.refresh_fs_probe_cache();
        if self.vault.access_error.is_some() {
            self.logs.warn(
                "vault",
                "Credential vault is locked/unavailable — kept imported credentials in session memory until unlocked",
            );
        } else if let Err(err) = self.vault.save_import(&self.data_dir, before) {
            self.logs
                .error("vault", format!("Failed to save imported vault: {err}"));
        }
        if source == "PlayOnline Viewer" && summary.needs_se_password {
            self.logs.info(
                "import",
                format!(
                    "Imported from {source} (read-only): {} added, {} updated — open an account drawer to enter its Square Enix password",
                    summary.added, summary.updated
                ),
            );
        } else {
            self.logs.info(
                "import",
                format!(
                    "Imported from {source} (read-only): {} added, {} updated, {} group(s), {} authenticator key(s) in source",
                    summary.added, summary.updated, summary.groups_added, summary.totp_count
                ),
            );
        }
    }
}

