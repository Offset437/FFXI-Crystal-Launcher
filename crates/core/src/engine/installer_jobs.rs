use super::types::ToolJobSpec;
use super::{Engine, RetailStatusReply};
use crate::config::Installation;
use crate::installer::{
    probe_local_installer, resolve_ashita_install_dir, resolve_windower_install_dir,
    run_download_official_installer, run_download_windower4, run_extract_official_installer,
    run_install_ashita_v4, run_install_windower_linux_deps, run_setup_with_registration,
    run_windower4_bootstrapper, InstallJobProgress, InstallStage, InstallerError,
    ToolInstallProgress,
};
use crystal_ipc::{HookLayer, Region};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;


use super::updates_tools::tool_progress;

/// A setup or repair can change the regional registration even if the new
/// files are in another directory. A normal update and Verify touch files only.
pub(super) struct InstallTarget {
    roots: [PathBuf; 2],
    registration: Option<(Region, Option<PathBuf>)>,
}

fn product_root(path: PathBuf) -> PathBuf {
    if path.as_os_str().is_empty() {
        return path;
    }
    // A partial installation may only have the prefix or a symlink to it.
    let canonical = crate::util::canonicalize_with_tail(&path);
    #[cfg(windows)]
    let canonical = PathBuf::from(canonical.to_string_lossy().to_ascii_lowercase());
    canonical
}

fn wine_drive(root: PathBuf) -> PathBuf {
    #[cfg(not(windows))]
    let root = product_root(
        crate::winreg::prefix_drive_c(&root).unwrap_or_else(|| root.join("drive_c")),
    );
    root
}

impl InstallTarget {
    fn registration(region: Region, prefix: Option<PathBuf>) -> (Region, Option<PathBuf>) {
        (region, prefix.map(wine_drive))
    }

    // Winetricks needs the whole prefix to itself, regardless of FFXI region.
    pub(super) fn uses_drive(&self, drive: Option<&std::path::Path>) -> bool {
        drive.is_some() && self.registration.as_ref().and_then(|(_, root)| root.as_deref()) == drive
    }

    fn setup(region: Region, prefix: Option<&str>) -> Option<Self> {
        let (viewer, game, prefix) =
            crate::installer::default_direct_install_dirs(region, prefix).ok()?;
        Some(Self {
            roots: [product_root(viewer), product_root(game)],
            registration: Some(Self::registration(region, prefix)),
        })
    }

    pub(super) fn client(inst: &Installation, register: bool) -> Self {
        let roots =
            [inst.pol_dir.as_str(), inst.ffxi_dir.as_str()].map(|path| product_root(path.into()));
        let registration =
            (register && roots.iter().any(|p| !p.as_os_str().is_empty())).then(|| {
                #[cfg(not(windows))]
                let prefix = crate::runner::resolve_install_wine_prefix(inst);
                #[cfg(windows)]
                let prefix = None;
                Self::registration(inst.region, prefix)
            });
        Self {
            roots,
            registration,
        }
    }

    fn shares_files(&self, other: &Self) -> bool {
        self.roots
            .iter()
            .any(|p| !p.as_os_str().is_empty() && other.roots.contains(p))
    }

    pub(super) fn overlaps(&self, other: &Self) -> bool {
        self.shares_files(other)
            || (self.registration.is_some() && self.registration == other.registration)
    }
}

struct InstallerJobSpec {
    thread_name: &'static str,
    log_msg: String,
    parts_total: usize,
    initial_stage: InstallStage,
    initial_step: &'static str,
    cancelled_step: &'static str,
    err_step: &'static str,
}

impl Engine {
    pub(super) fn clear_install_result(&mut self, id: &str) {
        self.install_update_status.remove(id);
        if self.update_job.as_ref().is_some_and(|j| j.failed && j.install_id == id) {
            self.update_job = None;
            self.last_update_result = None;
        }
    }

    pub(super) fn clear_repaired_install(&mut self, region: crystal_ipc::Region, prefix: Option<&str>) {
        let Ok((_, dir, _)) = crate::installer::default_direct_install_dirs(region, prefix) else {
            return;
        };
        let ids: Vec<_> = self.config.installations.iter()
            .filter(|inst| inst.region == region
                && super::import_merge::same_install_dir(&inst.ffxi_dir, &dir.to_string_lossy()))
            .map(|inst| inst.id.clone())
            .collect();
        for id in ids {
            self.clear_install_result(&id);
        }
    }

    pub(super) fn refresh_installer_status(&mut self) {
        self.installer_status = probe_local_installer(
            self.installer_region,
            self.config.settings.installer_dir.as_deref(),
            self.config.settings.install_prefix_dir.as_deref(),
        );
    }

    pub(super) fn active_setup(&self) -> Option<InstallTarget> {
        let job = self.install_job.as_ref()?;
        if !job.active || job.stage != InstallStage::RunningSetup {
            return None;
        }
        InstallTarget::setup(
            job.region,
            self.config.settings.install_prefix_dir.as_deref(),
        )
    }

    pub(super) fn setup_writing_to(&self, inst: &Installation) -> bool {
        self.active_setup()
            .is_some_and(|setup| setup.shares_files(&InstallTarget::client(inst, false)))
    }

    pub(super) fn game_files_busy(&self, id: &str) -> bool {
        let update = self
            .update_job
            .as_ref()
            .filter(|j| j.active && !j.is_verify);
        if update.is_some_and(|j| j.install_id == id) {
            return true;
        }
        let update = update.and(self.update_target.as_ref());
        let setup = self.active_setup();
        if update.is_none() && setup.is_none() && self.windower_deps_drive.is_none() {
            return false;
        }
        self.config
            .installations
            .iter()
            .find(|i| i.id == id)
            .is_some_and(|inst| {
                let client = InstallTarget::client(inst, true);
                client.uses_drive(self.windower_deps_drive.as_deref())
                    || setup.is_some_and(|s| s.overlaps(&client))
                    || update.is_some_and(|u| u.overlaps(&client))
            })
    }

    pub(super) fn protected_files(&self, target: &InstallTarget) -> bool {
        self.config.installations.iter().any(|inst| {
            inst.patch_locked && target.shares_files(&InstallTarget::client(inst, false))
        })
    }

    pub(super) fn account_using_install(&self, account_id: &str) -> bool {
        self.sessions.get(account_id).is_some_and(|s| {
            s.is_live_game()
                || s.pending_start_after_signin
                || s.external_live
                || (s.is_game_error() && self.supervisor.has_host(account_id))
        })
    }

    /// Check all affected clients before releasing any standby host.
    pub(super) fn release_install_clients(&mut self, target: &InstallTarget) -> bool {
        let mut affected = Vec::new();
        for inst in &self.config.installations {
            if !target.overlaps(&InstallTarget::client(inst, true)) {
                continue;
            }
            if self
                .config
                .accounts
                .iter()
                .any(|a| a.install_id == inst.id && self.account_using_install(&a.id))
            {
                return false;
            }
            affected.push(inst.id.clone());
        }
        // All affected accounts share one shutdown deadline.
        self.stop_and_wait_idle_hosts_for_installs(&affected)
    }

    fn setup_conflict(&mut self) -> Option<&'static str> {
        let target = InstallTarget::setup(
            self.installer_region,
            self.config.settings.install_prefix_dir.as_deref(),
        )?;
        if target.uses_drive(self.windower_deps_drive.as_deref()) {
            return Some("Wait for the Windower dependency installer to finish.");
        }
        if self.protected_files(&target) {
            return Some("Setup cannot modify files in a patch-locked installation.");
        }
        if let Some(job) = self.update_job.as_ref().filter(|j| j.active) {
            let overlaps = self.update_target.as_ref().map_or_else(
                || {
                    self.config.installations.iter().any(|inst| {
                        inst.id == job.install_id
                            && target.shares_files(&InstallTarget::client(inst, false))
                    })
                },
                |active| target.overlaps(active),
            );
            if overlaps {
                return Some("Wait for the game update or file check to finish before installing.");
            }
        }
        if !self.release_install_clients(&target) {
            return Some("Close the game using this folder before installing.");
        }
        None
    }

    fn spawn_installer_job<T, F>(&mut self, spec: InstallerJobSpec, job: F)
    where
        F: FnOnce(Arc<AtomicBool>, Sender<InstallJobProgress>) -> Result<T, InstallerError>
            + Send
            + 'static,
    {
        if self.install_job.as_ref().is_some_and(|j| j.active) {
            self.logs
                .warn("installer", "An official installer task is already running");
            return;
        }
        let region = self.installer_region;
        self.install_cancel.store(false, Ordering::Release);
        let mut progress = InstallJobProgress {
            region,
            stage: spec.initial_stage,
            active: true,
            percent: 0,
            step: spec.initial_step.into(),
            detail: String::new(),
            parts_done: 0,
            parts_total: spec.parts_total,
            bytes_done: 0,
            bytes_total: 0,
            part_percents: Vec::new(),
            rescan_installs: false,
        };
        if spec.initial_stage == InstallStage::RunningSetup
            && let Some(reason) = self.setup_conflict()
        {
            self.logs.warn("installer", reason);
            progress.active = false;
            progress.stage = InstallStage::Error;
            progress.step = spec.err_step.into();
            progress.detail = reason.into();
            self.install_job = Some(progress);
            return;
        }
        self.install_job = Some(progress);
        let cancel = Arc::clone(&self.install_cancel);
        let tx = self.install_tx.clone();
        self.logs.info("installer", spec.log_msg);
        let parts_total = spec.parts_total;
        let cancelled_step = spec.cancelled_step;
        let err_step = spec.err_step;
        if let Err(err) = std::thread::Builder::new()
            .name(spec.thread_name.into())
            .spawn(move || {
                if let Err(err) = job(cancel, tx.clone()) {
                    let (stage, step) = if matches!(err, InstallerError::Cancelled)
                        && cancelled_step != err_step
                    {
                        (InstallStage::Cancelled, cancelled_step)
                    } else {
                        (InstallStage::Error, err_step)
                    };
                    let _ = tx.send(InstallJobProgress {
                        region,
                        stage,
                        active: false,
                        percent: 0,
                        step: step.into(),
                        detail: err.to_string(),
                        parts_done: 0,
                        parts_total,
                        bytes_done: 0,
                        bytes_total: 0,
                        part_percents: Vec::new(),
                        rescan_installs: false,
                    });
                }
            })
        {
            self.install_job = None;
            self.logs
                .error("installer", format!("Failed to spawn installer thread: {err}"));
        }
    }

    pub(super) fn spawn_tool_job<T, F>(&mut self, spec: ToolJobSpec<'_>, job: F)
    where
        F: FnOnce(Arc<AtomicBool>, Sender<ToolInstallProgress>) -> Result<T, InstallerError>
            + Send
            + 'static,
    {
        if self.tool_install_job.as_ref().is_some_and(|j| j.active) {
            self.logs
                .warn("tools", "A launch-tool task is already running");
            return;
        }
        self.tool_install_cancel.store(false, Ordering::Release);
        let cancel = Arc::clone(&self.tool_install_cancel);
        let tx = self.tool_install_tx.clone();
        self.tool_install_job = Some(tool_progress(
            spec.tool_name,
            true,
            spec.initial_pct,
            spec.initial_step,
            spec.initial_detail,
        ));
        self.logs.info("tools", spec.log_msg);
        let tool_name = spec.tool_name;
        let cancelled_step = spec.cancelled_step;
        let err_step = spec.err_step;
        if let Err(err) = std::thread::Builder::new()
            .name(spec.thread_name.into())
            .spawn(move || {
                if let Err(err) = job(cancel, tx.clone()) {
                    let step = match err {
                        InstallerError::Cancelled => cancelled_step,
                        _ => err_step,
                    };
                    let _ = tx.send(tool_progress(
                        tool_name,
                        false,
                        0,
                        step,
                        err.to_string(),
                    ));
                }
            })
        {
            self.windower_deps_drive = None;
            self.tool_install_job = Some(tool_progress(
                tool_name, false, 0, err_step, err.to_string(),
            ));
            self.logs.error("tools", format!("Failed to spawn tool thread: {err}"));
        }
    }

    pub(super) fn start_download_official_installer(&mut self) {
        let region = self.installer_region;
        let custom_dir = self.config.settings.installer_dir.clone();
        self.spawn_installer_job(
            InstallerJobSpec {
                thread_name: "crystal-installer-dl",
                log_msg: format!("Starting official FFXI {} installer download", region.label()),
                parts_total: 5,
                initial_stage: InstallStage::Resolving,
                initial_step: "Starting download…",
                cancelled_step: "Download paused",
                err_step: "Download failed",
            },
            move |cancel, tx| {
                run_download_official_installer(region, custom_dir.as_deref(), cancel, tx)
            },
        );
    }

    pub(super) fn start_extract_official_installer(&mut self) {
        let region = self.installer_region;
        let custom_dir = self.config.settings.installer_dir.clone();
        let custom_prefix = self.config.settings.install_prefix_dir.clone();
        self.spawn_installer_job(
            InstallerJobSpec {
                thread_name: "crystal-installer-extract",
                log_msg: format!("Extracting official FFXI {} installer archive", region.label()),
                parts_total: 1,
                initial_stage: InstallStage::Extracting,
                initial_step: "Starting extraction…",
                cancelled_step: "Extraction cancelled",
                err_step: "Extraction failed",
            },
            move |cancel, tx| {
                run_extract_official_installer(
                    region,
                    custom_dir.as_deref(),
                    custom_prefix.as_deref(),
                    cancel,
                    tx,
                )
            },
        );
    }

    pub(super) fn start_run_official_setup(&mut self) {
        let region = self.installer_region;
        let custom_dir = self.config.settings.installer_dir.clone();
        let custom_prefix = self.config.settings.install_prefix_dir.clone();
        let status_tx = self.update_status_tx.clone();
        self.spawn_installer_job(
            InstallerJobSpec {
                thread_name: "crystal-installer-setup",
                log_msg: format!("Starting official FFXI {} install", region.label()),
                parts_total: 1,
                initial_stage: InstallStage::RunningSetup,
                initial_step: "Starting install…",
                cancelled_step: "Install cancelled",
                err_step: "Install failed",
            },
            move |cancel, tx| {
                if run_setup_with_registration(
                    region,
                    custom_dir.as_deref(),
                    custom_prefix.as_deref(),
                    cancel,
                    tx,
                )? {
                    let _ = status_tx.send(RetailStatusReply::Reinstalled(region, custom_prefix));
                }
                Ok(())
            },
        );
    }

    pub(super) fn install_windower4(&mut self) {
        if self.is_hook_updating(HookLayer::Windower4) {
            self.logs
                .warn("tools", "Windower 4 update is already in progress");
            return;
        }
        let (prefix, _) = self.primary_wine_prefix_and_proton();
        let dest_dir = resolve_windower_install_dir(prefix.as_deref(), &self.data_dir);
        let detail = format!("Target: {}", dest_dir.display());
        let log_msg = format!(
            "Downloading official Windower.exe from windower.net into {}",
            dest_dir.display()
        );
        self.spawn_tool_job(
            ToolJobSpec {
                tool_name: "Windower 4",
                thread_name: "crystal-windower-install",
                initial_pct: 2,
                initial_step: "Starting Windower 4 download…",
                initial_detail: detail,
                log_msg,
                cancelled_step: "Download cancelled",
                err_step: "Windower 4 download failed",
            },
            move |cancel, tx| run_download_windower4(&dest_dir, cancel, tx),
        );
    }

    pub(super) fn install_windower_linux_deps(&mut self) {
        if cfg!(windows) {
            return;
        }
        if self.tool_install_job.as_ref().is_some_and(|j| j.active)
            || self.is_hook_updating(HookLayer::Windower4)
        {
            self.logs
                .warn("tools", "A launch-tool task is already running");
            return;
        }
        let (wine_prefix, proton_path) = self.primary_wine_prefix_and_proton();
        let Some(prefix_str) = wine_prefix.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            self.logs.warn(
                "tools",
                "No Linux Wine/Proton prefix found — install or detect FFXI first",
            );
            self.tool_install_job = Some(tool_progress(
                "Windower 4",
                false,
                0,
                "No Linux Wine prefix configured",
                "Install or detect your FFXI prefix first, then install Linux deps.",
            ));
            return;
        };

        let prefix_path = PathBuf::from(prefix_str);
        let drive = wine_drive(prefix_path.clone());
        if self
            .active_setup()
            .iter()
            .chain(self.update_target.iter())
            .any(|target| target.uses_drive(Some(&drive)))
        {
            let detail = "Wait for setup or repair to finish before installing .NET 4.8.";
            self.logs.warn("tools", detail);
            self.tool_install_job = Some(tool_progress(
                "Windower 4", false, 0, "Setup or repair in progress", detail,
            ));
            return;
        }
        if !self.release_windower_deps_hosts() {
            self.logs.warn("tools", "Wait for FFXI and PlayOnline to close before installing .NET 4.8");
            self.tool_install_job = Some(tool_progress(
                "Windower 4",
                false,
                0,
                "Close running FFXI sessions first",
                "Wait for FFXI and PlayOnline to close, then retry installing Linux dependencies.",
            ));
            return;
        }

        let logs = self.logs.clone();
        self.windower_deps_drive = Some(drive);
        let detail = format!("Prefix: {}", prefix_path.display());
        let log_msg = format!(
            "Installing Linux Windower 4 deps (dotnet48, gdiplus, corefonts) in {}",
            prefix_path.display()
        );
        self.spawn_tool_job(
            ToolJobSpec {
                tool_name: "Windower 4",
                thread_name: "crystal-windower-deps",
                initial_pct: 2,
                initial_step: "Preparing Linux Windower deps (.NET 4.8)…",
                initial_detail: detail,
                log_msg,
                cancelled_step: "Linux deps install cancelled",
                err_step: "Linux deps install failed",
            },
            move |cancel, tx| {
                run_install_windower_linux_deps(
                    &prefix_path,
                    proton_path.as_deref(),
                    false,
                    cancel,
                    logs,
                    tx,
                )
            },
        );
    }

    pub(super) fn run_windower_setup(&mut self) {
        if self.tool_install_job.as_ref().is_some_and(|j| j.active)
            || self.is_hook_updating(HookLayer::Windower4)
        {
            self.logs.warn(
                "tools",
                "Wait for Windower 4 update/task to finish before opening Windower.exe",
            );
            return;
        }
        let Some(windower_exe) = self.find_windower_exe() else {
            self.logs.warn(
                "tools",
                "Windower.exe not found yet — download Windower 4 first",
            );
            return;
        };
        let (wine_prefix, proton_path) = self.primary_wine_prefix_and_proton();
        let existing_prefix_active = self.supervisor.active_count() > 0;
        let logs = self.logs.clone();
        let detail = windower_exe.display().to_string();
        let log_msg = format!(
            "Launching Windower 4 updater ({}, runinprefix={existing_prefix_active})",
            windower_exe.display()
        );
        self.spawn_tool_job(
            ToolJobSpec {
                tool_name: "Windower 4",
                thread_name: "crystal-windower-run",
                initial_pct: 50,
                initial_step: "Launching Windower.exe…",
                initial_detail: detail,
                log_msg,
                cancelled_step: "Windower updater cancelled",
                err_step: "Could not launch Windower.exe",
            },
            move |cancel, tx| {
                run_windower4_bootstrapper(
                    &windower_exe,
                    wine_prefix.as_deref(),
                    proton_path.as_deref(),
                    existing_prefix_active,
                    cancel,
                    logs,
                    tx,
                )
            },
        );
    }

    pub(super) fn install_ashita_v4(&mut self) {
        if self.is_hook_updating(HookLayer::Ashita4) {
            self.logs
                .warn("tools", "Ashita v4 update is already in progress");
            return;
        }
        let (prefix, _) = self.primary_wine_prefix_and_proton();
        let dest_dir = resolve_ashita_install_dir(prefix.as_deref(), &self.data_dir);
        let detail = format!("Target: {}", dest_dir.display());
        let log_msg = format!(
            "Installing official Ashita v4 from github.com/AshitaXI/Ashita-v4beta into {}",
            dest_dir.display()
        );
        self.spawn_tool_job(
            ToolJobSpec {
                tool_name: "Ashita v4",
                thread_name: "crystal-ashita-install",
                initial_pct: 2,
                initial_step: "Starting Ashita v4 download…",
                initial_detail: detail,
                log_msg,
                cancelled_step: "Download cancelled",
                err_step: "Ashita v4 install failed",
            },
            move |cancel, tx| run_install_ashita_v4(&dest_dir, cancel, tx),
        );
    }
}
