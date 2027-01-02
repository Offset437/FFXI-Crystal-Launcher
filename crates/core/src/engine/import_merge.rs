use crate::config::{AccountProfile, Installation, LauncherConfig};
use crate::discovery::{
    has_polcore_dll, install_region, probe_pol_dir, unique_install_id, viewer_region,
};
#[cfg(any(target_os = "windows", test))]
use crate::graphics;
#[cfg(any(target_os = "windows", test))]
use crate::import::crystal_v1_root_dir;
use crate::import::{ImportBundle, ImportedAccount, CRYSTAL_V1_SOURCE};
use crate::logging::LogRing;
use crate::vault::CredentialVault;
#[cfg(any(target_os = "windows", test))]
use crystal_ipc::{EcoMode, GraphicsWrapper};
use crystal_ipc::Region;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub(super) fn deduplicate_installation_ids(installations: &mut [Installation]) -> bool {
    let mut reserved: HashSet<String> = installations
        .iter()
        .map(|i| i.id.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut seen: HashSet<String> = HashSet::with_capacity(installations.len());
    let mut changed = false;
    for inst in installations.iter_mut() {
        let base = if inst.id.trim().is_empty() {
            "retail".to_string()
        } else {
            inst.id.trim().to_string()
        };
        if seen.insert(base.clone()) {
            reserved.insert(base.clone());
            if inst.id != base {
                inst.id = base;
                changed = true;
            }
            continue;
        }
        for suffix in 2usize.. {
            let candidate = format!("{base}-{suffix}");
            if !reserved.contains(&candidate) && seen.insert(candidate.clone()) {
                reserved.insert(candidate.clone());
                inst.id = candidate;
                changed = true;
                break;
            }
        }
    }
    changed
}


#[derive(Default)]
pub(super) struct ImportApplySummary {
    pub(super) added: usize,
    pub(super) updated: usize,
    pub(super) groups_added: usize,
    pub(super) totp_count: usize,
    pub(super) needs_se_password: bool,
    pub(super) hotkeys_updated: bool,
    pub(super) enable_start_with_windows: bool,
}

// New imports get a decimal suffix on collision or 16 lowercase hex digits while locked.
fn has_import_suffix(id: &str, base: &str) -> bool {
    let Some(s) = id.strip_prefix(base).and_then(|tail| tail.strip_prefix('-')) else {
        return false;
    };
    s.parse::<usize>().is_ok_and(|n| n >= 2 && n.to_string() == s)
        || (s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

// PlayOnline supplies a POL ID. Forest supplies an SE ID but no POL ID.
// Neither importer can identify a private-server account by its display name.
fn retail_import_match(
    accounts: &[AccountProfile], vault: &CredentialVault, incoming: &ImportedAccount,
) -> Option<usize> {
    if incoming.profile.target.is_private() {
        return None;
    }
    let pol = incoming.profile.pol_id.trim();
    let se = incoming.credentials.se_id.trim();
    let mut best = (0, false, false);
    let mut result = None;
    for (idx, account) in accounts.iter().enumerate() {
        if account.target.is_private() {
            continue;
        }
        let saved = vault.get(&account.id);
        let saved_se = saved.map_or("", |c| c.se_id.trim());
        if (saved.is_none() && vault.access_error.is_some())
            || (!se.is_empty() && !saved_se.is_empty() && se != saved_se)
        {
            continue;
        }
        let saved_pol = account.pol_id.trim();
        let same_name = account.name.eq_ignore_ascii_case(&incoming.profile.name);
        let priority = if !pol.is_empty() && !saved_pol.is_empty() {
            if !pol.eq_ignore_ascii_case(saved_pol) {
                continue;
            }
            2
        } else if !se.is_empty() && se == saved_se && (pol.is_empty() || same_name) {
            1
        } else {
            // A profile without saved credentials can still have a custom setup.
            continue;
        };
        // Several slots may share a login. Only a previous import with the same
        // identity can break a tie. Otherwise keep all slots and add a new profile.
        let rank = (
            priority,
            account.id == incoming.profile.id,
            account.name == incoming.profile.name
                && has_import_suffix(&account.id, &incoming.profile.id),
        );
        if rank > best {
            best = rank;
            result = Some(idx);
        } else if rank == best {
            result = None;
        }
    }
    result
}

pub(super) fn apply_bundle_to_state(
    config: &mut LauncherConfig,
    vault: &mut CredentialVault,
    bundle: ImportBundle,
) -> ImportApplySummary {
    macro_rules! copy_opt {
        ($dst:expr, $src:expr, $($field:ident),+ $(,)?) => {
            $(if let Some(v) = $src.$field { $dst.$field = v; })+
        };
    }

    let mut summary = ImportApplySummary::default();
    let source = bundle.source_name;

    let mut install_id_remap: HashMap<String, String> = HashMap::new();
    for mut inst in bundle.installations {
        let orig_id = inst.id.clone();
        if let Some(existing) = config
            .installations
            .iter_mut()
            .find(|i| i.ffxi_dir.eq_ignore_ascii_case(&inst.ffxi_dir))
        {
            if has_polcore_dll(&inst.pol_dir) || !has_polcore_dll(&existing.pol_dir) {
                existing.pol_dir = inst.pol_dir;
            }
            install_id_remap.insert(orig_id, existing.id.clone());
        } else {
            let base = if orig_id.trim().is_empty() { "retail" } else { orig_id.trim() };
            let unique_id = unique_install_id(base, &config.installations);
            inst.id = unique_id.clone();
            config.installations.insert(0, inst);
            install_id_remap.insert(orig_id, unique_id);
        }
    }

    if let Some(w) = bundle.windower_path {
        config.settings.windower_path = Some(w);
    }
    if let Some(a) = bundle.ashita_path {
        config.settings.ashita_path = Some(a);
    }

    let s = bundle.settings;
    if s.start_with_windows == Some(true) {
        summary.enable_start_with_windows = true;
    }
    copy_opt!(
        config.settings,
        s,
        language,
        light_theme,
        privacy_mode,
        close_to_tray,
        controller_navigation,
        show_lookbar,
        pre_sign_in,
        keep_signed_in,
        close_games_instantly,
        auto_check_updates,
        auto_install_updates,
        reshade_enabled,
        ah_server,
        remember_windows,
        restore_windows_on_launch,
        restore_window_size,
        offer_relaunch,
        auto_relaunch_crashes,
        backup_before_update,
        mute_bg_boxes,
        discord_rpc,
        record_playtime,
    );
    if let Some(pref) = s.preferred_wrapper {
        for inst in &mut config.installations {
            if !inst.patch_locked {
                inst.wrapper = pref;
            }
        }
    }
    if let Some(v) = s.default_windower_profile {
        config.settings.default_windower_profile = Some(v);
    }
    if let Some(v) = s.default_ashita_ini {
        config.settings.default_ashita_ini = Some(v);
    }
    if let Some(v) = s.installer_dir {
        config.settings.installer_dir = Some(v);
    }
    if let Some(list) = s.companion_programs {
        config.settings.launch_companions = list.iter().any(|p| p.enabled);
        config.settings.companion_programs = list;
    }
    if let Some(v) = s.backup_keep_count {
        config.settings.backup_keep_count = v.clamp(1, 50);
    }

    let default_install_id = config
        .installations
        .first()
        .map(|i| i.id.clone())
        .unwrap_or_else(|| "retail-us".into());

    let mut account_id_remap: HashMap<String, String> = HashMap::new();
    for mut item in bundle.accounts {
        let imported_id = item.profile.id.clone();
        if let Some(mapped) = install_id_remap.get(&item.profile.install_id) {
            item.profile.install_id = mapped.clone();
        }
        if !config
            .installations
            .iter()
            .any(|i| i.id == item.profile.install_id)
        {
            item.profile.install_id = default_install_id.clone();
        }
        if item.credentials.totp_secret.is_some() {
            summary.totp_count += 1;
        }
        if !item.profile.target.is_private() && item.credentials.se_password.is_empty() {
            summary.needs_se_password = true;
        }

        // First-boot migration already assigned a unique ID to each 1.2.x profile.
        // Names can span servers, and two character slots can share one POL ID.
        if source != CRYSTAL_V1_SOURCE
            && let Some(idx) = retail_import_match(&config.accounts, vault, &item)
        {
            let existing = &mut config.accounts[idx];
            if source != "PlayOnline Viewer" {
                existing.hook = item.profile.hook;
                existing.auto_login_slot = item.profile.auto_login_slot;
                if item.profile.pre_sign_in.is_some() {
                    existing.pre_sign_in = item.profile.pre_sign_in;
                }
                existing.mute_in_background |= item.profile.mute_in_background;
                existing.playtime_secs = existing.playtime_secs.max(item.profile.playtime_secs);
                existing.sessions_count = existing.sessions_count.max(item.profile.sessions_count);
                if existing.last_played.is_none() {
                    existing.last_played = item.profile.last_played;
                }
                if existing.virtual_config.window_pos.is_none() {
                    existing.virtual_config.window_pos = item.profile.virtual_config.window_pos;
                }
                if existing.virtual_config.window_size.is_none() {
                    existing.virtual_config.window_size = item.profile.virtual_config.window_size;
                }
            }
            existing.install_id = item.profile.install_id;
            if !item.profile.pol_id.is_empty() {
                existing.pol_id = item.profile.pol_id;
            }
            if item.profile.windower_profile.is_some() {
                existing.windower_profile = item.profile.windower_profile;
            }
            if item.profile.ashita_ini.is_some() {
                existing.ashita_ini = item.profile.ashita_ini;
            }
            account_id_remap.insert(imported_id, existing.id.clone());
            if vault.access_error.is_some() {
                vault.merge_temporary(existing.id.clone(), item.credentials);
            } else {
                vault.merge(existing.id.clone(), item.credentials);
            }
            summary.updated += 1;
        } else {
            let mut base_id = item.profile.id.clone();
            if vault.access_error.is_some() {
                // As for Add Account, avoid reusing an ID we cannot check until unlock.
                base_id = format!("{base_id}-{:016x}", rand::random::<u64>());
            }
            let mut id = base_id.clone();
            let mut suffix = 2usize;
            while config.accounts.iter().any(|a| a.id == id) || vault.get(&id).is_some() {
                id = format!("{base_id}-{suffix}");
                suffix += 1;
            }
            item.profile.id = id.clone();
            account_id_remap.insert(imported_id, id.clone());
            config.accounts.push(item.profile);
            if vault.access_error.is_some() {
                vault.set_temporary(id, item.credentials);
            } else {
                vault.set(id, item.credentials);
            }
            summary.added += 1;
        }
    }

    // Apply saved selection groups with remapped account IDs.
    for mut grp in bundle.groups {
        grp.account_ids = grp
            .account_ids
            .into_iter()
            .filter_map(|id| account_id_remap.get(&id).cloned())
            .collect();
        if grp.account_ids.is_empty() {
            continue;
        }
        if !config
            .groups
            .iter()
            .any(|g| g.name.eq_ignore_ascii_case(&grp.name) || g.id == grp.id)
        {
            config.groups.push(grp);
            summary.groups_added += 1;
        }
    }

    // Apply migrated keyboard & controller hotkeys with remapped per-account IDs.
    if let Some(mut hk) = s.hotkeys {
        hk.per_account = hk
            .per_account
            .into_iter()
            .filter_map(|(k, v)| account_id_remap.get(&k).cloned().map(|mapped| (mapped, v)))
            .collect();
        hk.pad_per_account = hk
            .pad_per_account
            .into_iter()
            .filter_map(|(k, v)| account_id_remap.get(&k).cloned().map(|mapped| (mapped, v)))
            .collect();
        config.settings.hotkeys = hk;
        summary.hotkeys_updated = true;
    }

    summary
}

pub(super) fn rebind_placeholder_retail_accounts(config: &mut LauncherConfig, logs: &LogRing) -> usize {
    let real_retail = config
        .installations
        .iter()
        .find(|i| !i.patch_locked && Path::new(&i.ffxi_dir).is_dir())
        .map(|i| (i.id.clone(), i.name.clone()));
    let Some((real_id, real_name)) = real_retail else {
        return 0;
    };
    let mut rebound = 0usize;
    for acc in &mut config.accounts {
        if acc.target.is_private() || acc.install_id == real_id {
            continue;
        }
        let cur_exists = config
            .installations
            .iter()
            .find(|i| i.id == acc.install_id)
            .is_some_and(|i| Path::new(&i.ffxi_dir).is_dir());
        if !cur_exists {
            acc.install_id = real_id.clone();
            logs.info(
                "discovery",
                format!("Linked '{}' to detected installation '{real_name}'", acc.name),
            );
            rebound += 1;
        }
    }
    rebound
}

pub(super) fn normalize_proton_runner_override(raw: Option<String>) -> Option<String> {
    let trimmed = raw?.trim().to_string();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(&trimmed);
    if path.is_file() {
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if fname.eq_ignore_ascii_case("proton")
            && let Some(parent) = path.parent()
        {
            return Some(parent.to_string_lossy().into_owned());
        }
    }
    Some(trimmed)
}

fn dir_has_ffxi_dlls(dir: &Path) -> bool {
    dir.is_dir()
        && (crate::util::join_case_insensitive(dir, std::ffi::OsStr::new("FFXiMain.dll")).is_file()
            || crate::util::join_case_insensitive(dir, std::ffi::OsStr::new("FFXi.dll")).is_file())
}

/// Proton may expose a single installation at both drive_c and pfx/drive_c.
/// Keep the saved path when the player selects another spelling of it.
pub(super) fn same_install_dir(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => a.eq_ignore_ascii_case(b),
    }
}

/// Retain the ID used by accounts and only rename generated labels.
pub(super) fn set_install_region(inst: &mut Installation, region: Region) {
    let old = inst.region.label();
    let new = region.label();
    if inst.name == format!("FINAL FANTASY XI ({old})") {
        inst.name = format!("FINAL FANTASY XI ({new})");
    } else if inst.name == format!("PlayOnline {old} (Retail)") {
        inst.name = format!("PlayOnline {new} (Retail)");
    }
    inst.region = region;
}

/// Beta 6 Browse could label a real EU viewer as US, including a reused retail entry.
/// Require evidence from the viewer itself before changing saved data automatically.
pub(super) fn correct_browsed_eu(installs: &mut [Installation], logs: &LogRing) -> bool {
    let mut changed = false;
    for inst in installs {
        if !inst.patch_locked
            && inst.region == Region::Us
            && viewer_region(Path::new(&inst.pol_dir)) == Some(Region::Eu)
        {
            set_install_region(inst, Region::Eu);
            logs.info("discovery", format!("Corrected {} to EU using the installed viewer", inst.id));
            changed = true;
        }
    }
    changed
}

pub(super) fn resolve_custom_game_dirs(
    selected: &Path,
    known: &[Installation],
) -> Result<(PathBuf, PathBuf, Region, Option<String>), String> {
    let base = if selected.is_file() {
        selected.parent().unwrap_or(selected)
    } else {
        selected
    };
    if !base.exists() {
        return Err(format!(
            "Selected game folder does not exist: {}",
            selected.display()
        ));
    }

    let mut candidates = vec![
        base.to_path_buf(),
        base.join("FINAL FANTASY XI"),
        base.join("SquareEnix").join("FINAL FANTASY XI"),
        base.join("PlayOnline")
            .join("SquareEnix")
            .join("FINAL FANTASY XI"),
        base.join("SquareEnixEU").join("FINAL FANTASY XI"),
        base.join("PlayOnline/SquareEnixEU/FINAL FANTASY XI"),
        base.join("PlayOnlineUS")
            .join("SquareEnix")
            .join("FINAL FANTASY XI"),
        base.join("PlayOnlineEU")
            .join("SquareEnix")
            .join("FINAL FANTASY XI"),
        base.join("PlayOnline")
            .join("SQUARE")
            .join("FINAL FANTASY XI"),
        base.join("SQUARE")
            .join("PlayOnline")
            .join("FINAL FANTASY XI"),
    ];
    if let Some(parent) = base.parent() {
        candidates.push(parent.join("FINAL FANTASY XI"));
    }
    for prefix_sub in ["drive_c", "pfx/drive_c"] {
        let dc = base.join(prefix_sub);
        if dc.is_dir() {
            for prog in ["Program Files (x86)", "Program Files"] {
                let pf = dc.join(prog);
                candidates.push(pf.join("PlayOnline/SquareEnix/FINAL FANTASY XI"));
                candidates.push(pf.join("PlayOnline/SquareEnixEU/FINAL FANTASY XI"));
                candidates.push(pf.join("PlayOnlineUS/SquareEnix/FINAL FANTASY XI"));
                candidates.push(pf.join("PlayOnlineEU/SquareEnix/FINAL FANTASY XI"));
                candidates.push(pf.join("PlayOnline/SQUARE/FINAL FANTASY XI"));
                candidates.push(pf.join("SQUARE/PlayOnline/FINAL FANTASY XI"));
            }
        }
    }

    let Some(ffxi_dir) = candidates.into_iter().find(|d| dir_has_ffxi_dlls(d)) else {
        return Err(format!(
            "Could not find FINAL FANTASY XI (FFXiMain.dll) under {}",
            selected.display()
        ));
    };

    let base_str = base.to_string_lossy();
    let sibling_pol = ffxi_dir
        .parent()
        .map(|p| crate::util::join_case_insensitive(p, std::ffi::OsStr::new("PlayOnlineViewer")))
        .filter(|p| has_polcore_dll(&p.to_string_lossy()));
    let selected_pol = has_polcore_dll(&base_str).then(|| base.to_path_buf());
    let ffxi_str = ffxi_dir.to_string_lossy();

    // A separately installed viewer already paired with this game takes
    // priority over unrelated registry entries or a missing sibling.
    let local_pol = selected_pol.or(sibling_pol);
    let saved = if local_pol.is_none() {
        known.iter().find(|i| {
            !i.patch_locked
                && same_install_dir(&i.ffxi_dir, &ffxi_str)
                && has_polcore_dll(&i.pol_dir)
        })
    } else {
        None
    };
    let mut pol_dir = local_pol
        .or_else(|| saved.map(|i| PathBuf::from(&i.pol_dir)))
        .or_else(|| probe_pol_dir(Region::Us, Some(&ffxi_str)).map(PathBuf::from))
        .unwrap_or_else(|| {
            ffxi_dir
                .parent()
                .unwrap_or(&ffxi_dir)
                .join("PlayOnlineViewer")
        });
    if !pol_dir.exists()
        && let Some(sib) = ffxi_dir.parent().map(|p| p.join("PlayOnlineViewer"))
    {
        pol_dir = sib;
    }

    let region = install_region(&pol_dir, &ffxi_str)
        .or_else(|| saved.map(|i| i.region))
        .unwrap_or(Region::Us);

    #[cfg(target_os = "windows")]
    let wine_prefix = None;
    #[cfg(not(target_os = "windows"))]
    let wine_prefix =
        crate::winreg::find_wine_prefix_root(&ffxi_dir).map(|p| p.to_string_lossy().into_owned());

    Ok((ffxi_dir, pol_dir, region, wine_prefix))
}

#[cfg(any(target_os = "windows", test))]
fn v1_explicitly_disabled_dgvoodoo(v1_dir: Option<&Path>) -> bool {
    let Some(dir) = v1_dir else {
        return false;
    };
    let Ok(raw) = std::fs::read_to_string(dir.join("settings.json")) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
    else {
        return false;
    };
    val.get("dgvoodoo").and_then(serde_json::Value::as_bool) == Some(false)
}

/// One-time automatic healing for Windows configs written by earlier 1.3.0 test builds:
/// - Pulls untouched 1.2.x `Runtime/dgvoodoo/2.87.6` + `Runtime/reshade` if managed dgVoodoo2 isn't staged yet.
/// - Migrates Windows no-op `DxvkD3d8` installations to `DgVoodoo2` (or `Native` if 1.2.x explicitly had `"dgvoodoo": false`).
/// - Restores `cv1-*` accounts that earlier 1.3.0 forced into `ZeroGpu` back to `EcoMode::Full` (never runs again once saved).
///
/// Returns `(config_changed, should_auto_install_dgvoodoo)`.
#[cfg(any(target_os = "windows", test))]
pub(super) fn heal_windows_legacy_dxvk_config(
    config: &mut LauncherConfig,
    data_dir: &Path,
    host_exe: &Path,
    v1_dir: Option<&Path>,
    logs: &LogRing,
) -> (bool, bool) {
    let has_dxvk = config
        .installations
        .iter()
        .any(|i| i.wrapper == GraphicsWrapper::DxvkD3d8);
    let has_dgvoodoo = config
        .installations
        .iter()
        .any(|i| i.wrapper == GraphicsWrapper::DgVoodoo2);
    if !has_dxvk && !has_dgvoodoo {
        return (false, false);
    }

    let mut dg_ready = graphics::dgvoodoo_installed(&graphics::dgvoodoo_dir(data_dir));
    if !dg_ready
        && let Some(v1_root) = v1_dir.and_then(crystal_v1_root_dir)
        && graphics::migrate_v1_dgvoodoo_and_reshade(
            &v1_root,
            data_dir,
            host_exe,
            config.settings.reshade_enabled,
        )
    {
        dg_ready = true;
        logs.info(
            "graphics",
            format!(
                "Migrated Crystal Launcher 1.2.x dgVoodoo2/ReShade files from {}",
                v1_root.display()
            ),
        );
    }

    if !has_dxvk {
        return (false, false);
    }

    let target_wrapper = if v1_explicitly_disabled_dgvoodoo(v1_dir) {
        GraphicsWrapper::Native
    } else {
        GraphicsWrapper::DgVoodoo2
    };
    for inst in &mut config.installations {
        if inst.wrapper == GraphicsWrapper::DxvkD3d8 {
            inst.wrapper = target_wrapper;
            logs.info(
                "graphics",
                format!(
                    "Migrated '{}' graphics wrapper from Linux-only DXVK to {}",
                    inst.name,
                    inst.wrapper.label()
                ),
            );
        }
    }

    let mut restored_eco = 0usize;
    for acc in &mut config.accounts {
        if acc.id.starts_with("cv1-") && acc.eco == EcoMode::default_zero_gpu() {
            acc.eco = EcoMode::Full;
            restored_eco += 1;
        }
    }
    if restored_eco > 0 {
        logs.info(
            "import",
            format!(
                "Restored {restored_eco} imported account(s) from forced Zero-GPU back to Full performance"
            ),
        );
    }

    let should_auto_install = target_wrapper == GraphicsWrapper::DgVoodoo2 && !dg_ready;
    (true, should_auto_install)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AccountGroup;
    use crate::engine::accounts::starter_profile;
    use crate::import::{ImportBundle, ImportedAccount, ImportedSettings};
    use crate::vault::AccountCredentials;
    use crystal_ipc::{EcoMode, HookLayer, Region, ServerTarget};

    fn v1_bundle() -> ImportBundle {
        use crate::import::{import_crystal_v1_from_records, XiacRecord};
        let dir = crate::util::TestDir::new("v1-account-merge");
        let records = [
            ("Hero", "", "AAAA1111"),
            ("Hero", "", "BBBB2222"),
            ("Hero", "first.example", "local"),
            ("Hero", "second.example", "local"),
            ("Hero", "second.example", "other"),
            ("Slot two", "", "AAAA1111"),
        ]
        .into_iter()
        .map(|(name, server, user)| XiacRecord {
            mode: u8::from(server.is_empty()),
            region_code: 0,
            name: name.into(),
            server: server.into(),
            pol_id: user.into(),
            pol_password: format!("fixture-{server}-{user}"),
            se_id: String::new(),
            se_password: String::new(),
            launcher_code: 0,
            ashita_ini: String::new(),
            windower_profile: String::new(),
            totp_secret: String::new(),
        })
        .collect();
        let mut bundle = import_crystal_v1_from_records(dir.path(), records).unwrap();
        bundle.accounts[5].profile.auto_login_slot = Some(2);
        bundle.groups.push(AccountGroup {
            id: "party".into(),
            name: "Party".into(),
            account_ids: bundle.accounts.iter().map(|a| a.profile.id.clone()).collect(),
        });
        bundle
    }

    #[test]
    fn v1_migration_keeps_profiles_with_shared_names_or_pol_ids_separate() {
        let bundle = v1_bundle();
        let mut config = LauncherConfig::default();
        let mut vault = CredentialVault::default();
        let summary = apply_bundle_to_state(&mut config, &mut vault, bundle.clone());
        assert_eq!((summary.added, summary.updated), (6, 0));
        assert_eq!(config.groups, bundle.groups);
        for (account, original) in config.accounts.iter().zip(&bundle.accounts) {
            assert_eq!(account.id, original.profile.id);
            assert_eq!(account.target, original.profile.target);
            assert_eq!(account.pol_id, original.profile.pol_id);
            assert_eq!(account.auto_login_slot, original.profile.auto_login_slot);
            assert_eq!(vault.get(&account.id), Some(&original.credentials));
        }
    }

    #[test]
    fn v1_migration_avoids_existing_login_ids_even_when_locked_until_retry() {
        for locked in [false, true] {
            let dir = crate::util::TestDir::new("v1-retry");
            let bundle = v1_bundle();
            let old_id = &bundle.accounts[0].profile.id;
            let mut prior = CredentialVault::default();
            let mut old = AccountCredentials::default();
            old.pol_password = "newer fixture".into();
            old.legacy_totp_secret = Some("inactive fixture".into());
            prior.set(old_id, old.clone());
            prior.save(&dir).unwrap();

            let mut config = LauncherConfig::default();
            let mut vault = CredentialVault::default();
            if locked {
                vault.access_error = Some("locked".into());
            } else {
                vault = CredentialVault::load_or_default(&dir).unwrap();
            }
            apply_bundle_to_state(&mut config, &mut vault, bundle.clone());
            config.save(&dir).unwrap();
            if locked {
                vault.retry_save(&dir).unwrap();
            } else {
                vault.save(&dir).unwrap();
            }

            let reopened = CredentialVault::load_or_default(&dir).unwrap();
            assert_eq!(reopened.get(old_id), Some(&old));
            let reloaded = LauncherConfig::load_or_default(&dir).unwrap();
            assert_eq!(reloaded.accounts.len(), bundle.accounts.len());
            for (i, account) in reloaded.accounts.iter().enumerate() {
                assert_eq!(reloaded.groups[0].account_ids[i], account.id);
                assert_eq!(reopened.get(&account.id), Some(&bundle.accounts[i].credentials));
            }
        }
    }

    fn manual_bundle(forest: bool) -> ImportBundle {
        let mut item = v1_bundle().accounts.remove(1);
        item.credentials.se_id = "fixture".into();
        if forest {
            item.profile.id = "forest-fixture".into();
            item.profile.name = "fixture".into();
            item.profile.pol_id.clear();
            item.credentials.pol_password.clear();
            item.credentials.se_password = "imported".into();
        } else {
            item.profile.id = "pol-bbbb2222".into();
            item.credentials.pol_password = "imported".into();
        }
        ImportBundle {
            source_name: if forest { "Forest" } else { "PlayOnline Viewer" },
            groups: vec![AccountGroup {
                id: "import".into(),
                name: "Imported".into(),
                account_ids: vec![item.profile.id.clone()],
            }],
            accounts: vec![item],
            ..Default::default()
        }
    }

    #[test]
    fn profile_commit_failed_import_keeps_both_original_settings_and_logins() {
        let dir = crate::util::TestDir::new("blocked-import");
        let mut engine = crate::engine::Engine::new(dir.to_path_buf(), "missing-pol.exe".into());
        let mut bundle = manual_bundle(false);
        let old_login = bundle.accounts[0].credentials.clone();
        let id = bundle.accounts[0].profile.id.clone();
        engine
            .vault
            .save_login(&dir, &id, old_login.clone())
            .unwrap();
        engine
            .config
            .accounts
            .push(bundle.accounts[0].profile.clone());
        engine.save_config();
        let before = engine.config.clone();
        bundle.accounts[0].credentials.pol_password = "changed".into();
        let settings = dir.join("crystal.toml");
        std::fs::rename(&settings, dir.join("prior")).unwrap();
        std::fs::create_dir(&settings).unwrap();
        engine.apply_import_bundle(bundle);
        assert_eq!(
            CredentialVault::load_or_default(&dir).unwrap().get(&id),
            Some(&old_login)
        );
        assert_eq!(engine.vault.get(&id), Some(&old_login));
        assert!(engine.config == before);
        assert!(!engine.snapshot().has_pending_sign_ins());
    }

    #[test]
    fn failed_import_save_keeps_new_and_updated_logins_pending_until_retry() {
        use crate::engine::{Engine, EngineAction};
        let dir = crate::util::TestDir::new("import-retry");
        let mut engine = Engine::new(dir.to_path_buf(), "missing-pol.exe".into());
        let mut bundle = manual_bundle(false);
        let mut new_item = bundle.accounts[0].clone();
        new_item.profile.id = "pol-cccc3333".into();
        new_item.profile.pol_id = "CCCC3333".into();
        bundle.accounts.push(new_item);
        let mut old = bundle.accounts[0].credentials.clone();
        old.pol_password = "prior".into();
        old.lsb_username = "fictional".into();
        old.lsb_password = "unchanged".into();
        let mut expected = old.clone();
        expected.pol_password = bundle.accounts[0].credentials.pol_password.clone();
        let profile = bundle.accounts[0].profile.clone();
        engine.vault.set(&profile.id, old);
        engine.config.accounts.push(profile);
        engine.vault.save(&dir).unwrap();
        let path = dir.join("vault.bin");
        let prior = dir.join("saved");
        std::fs::rename(&path, &prior).unwrap();
        std::fs::create_dir(&path).unwrap();
        engine.apply_import_bundle(bundle.clone());
        let pending = engine.snapshot();
        std::fs::rename(&path, dir.join("blocked")).unwrap();
        std::fs::rename(&prior, &path).unwrap();
        assert_eq!(pending.accounts.len(), 2);
        assert!(pending.vault_error.is_some(), "Retry must be available");
        assert!(
            pending
                .accounts
                .iter()
                .all(|a| a.credentials.pending && !a.has_saved_credentials)
        );
        engine.dispatch(EngineAction::UnlockVault);
        assert!(!engine.snapshot().has_pending_sign_ins());
        let fresh = CredentialVault::load_or_default(&dir).unwrap();
        assert_eq!(fresh.get(&bundle.accounts[0].profile.id), Some(&expected));
        assert_eq!(
            fresh.get(&bundle.accounts[1].profile.id),
            Some(&bundle.accounts[1].credentials)
        );
    }

    #[test]
    fn manual_import_finds_the_exact_retail_id_before_an_earlier_label() {
        let bundle = manual_bundle(false);
        let mut config = LauncherConfig::default();
        let mut vault = CredentialVault::default();
        for mut item in v1_bundle().accounts.into_iter().take(3) {
            if item.profile.pol_id == "BBBB2222" {
                item.profile.name = "Renamed".into();
                item.profile.pol_id.make_ascii_lowercase();
            }
            vault.set(&item.profile.id, item.credentials);
            config.accounts.push(item.profile);
        }
        let first = config.accounts[0].clone();
        let original = vault.get(&first.id).cloned();
        let id = config.accounts[1].id.clone();
        for _ in 0..2 {
            let result = apply_bundle_to_state(&mut config, &mut vault, bundle.clone());
            assert_eq!((result.added, result.updated), (0, 1));
            assert_eq!(config.accounts[0], first);
            assert_eq!(vault.get(&first.id), original.as_ref());
            assert_eq!(config.groups[0].account_ids, std::slice::from_ref(&id));
            assert_eq!(vault.get(&id), Some(&bundle.accounts[0].credentials));
        }
    }

    #[test]
    fn manual_import_preserves_conflicts_and_ambiguous_slots_on_repeat() {
        for forest in [false, true] {
            let bundle = manual_bundle(forest);
            let incoming = &bundle.accounts[0];
            let mut conflict = incoming.clone();
            conflict.credentials.se_id = "different".into();
            let mut private = incoming.clone();
            private.profile.target = v1_bundle().accounts.remove(2).profile.target;
            let mut slot = incoming.clone();
            slot.profile.auto_login_slot = Some(2);
            for rows in [
                vec![conflict.clone()],
                vec![private],
                vec![incoming.clone(), slot.clone()],
                vec![conflict, incoming.clone(), slot],
            ] {
                let mut config = LauncherConfig::default();
                let mut vault = CredentialVault::default();
                for (i, row) in rows.iter().enumerate() {
                    let mut profile = row.profile.clone();
                    // In the last case an unrelated login already occupies the base ID.
                    profile.id = if rows.len() == 3 && i == 0 {
                        incoming.profile.id.clone()
                    } else {
                        format!("{}-slot-{i}", incoming.profile.id)
                    };
                    vault.set(&profile.id, row.credentials.clone());
                    config.accounts.push(profile);
                }
                let before = config.accounts.clone();
                for expected in [(1, 0), (0, 1)] {
                    let result = apply_bundle_to_state(&mut config, &mut vault, bundle.clone());
                    assert_eq!((result.added, result.updated), expected);
                    assert_eq!(&config.accounts[..rows.len()], before);
                    let imported_id = &config.accounts[rows.len()].id;
                    assert_eq!(config.groups[0].account_ids, std::slice::from_ref(imported_id));
                    assert_eq!(vault.get(imported_id), Some(&incoming.credentials));
                    for (profile, row) in before.iter().zip(&rows) {
                        assert_eq!(vault.get(&profile.id), Some(&row.credentials));
                    }
                }
            }
        }
    }

    #[test]
    fn manual_import_only_recognizes_generated_suffixes() {
        assert!(has_import_suffix("pol-hero-2", "pol-hero"));
        assert!(has_import_suffix("pol-hero-0123456789abcdef", "pol-hero"));
        for other in ["-1", "-02", "-custom", "-0123456789ABCDEF", "-2-3", "2-2"] {
            assert!(!has_import_suffix(&format!("pol-hero{other}"), "pol-hero"));
        }
    }

    #[test]
    fn merge_import_bundle_deduplicates_groups_by_id_as_well_as_name() {
        let mut config = LauncherConfig::default();
        let mut vault = CredentialVault::default();
        config.groups.push(AccountGroup {
            id: "cv1-grp-raid".into(),
            name: "Renamed Raid".into(),
            account_ids: vec!["acc-existing".into()],
        });

        let mut acc_profile = starter_profile(
            "v1-main".into(),
            "Main".into(),
            "inst-1".into(),
            ServerTarget::Retail { region: Region::Us },
            HookLayer::Windower4,
            EcoMode::Full,
            1,
        );
        acc_profile.pol_id = "ABCD1234".into();
        let bundle = ImportBundle {
            source_name: "Test",
            accounts: vec![ImportedAccount {
                profile: acc_profile,
                credentials: AccountCredentials::default(),
            }],
            installations: Vec::new(),
            groups: vec![
                // Same ID as existing (different name) -> must be skipped.
                AccountGroup {
                    id: "cv1-grp-raid".into(),
                    name: "Old Raid Name".into(),
                    account_ids: vec!["v1-main".into()],
                },
                // Same name (case-insensitive) as existing -> must be skipped.
                AccountGroup {
                    id: "cv1-grp-other".into(),
                    name: "renamed raid".into(),
                    account_ids: vec!["v1-main".into()],
                },
                // Distinct name and ID -> must be added.
                AccountGroup {
                    id: "cv1-grp-fresh".into(),
                    name: "Fresh Group".into(),
                    account_ids: vec!["v1-main".into()],
                },
            ],
            windower_path: None,
            ashita_path: None,
            settings: ImportedSettings::default(),
        };

        let summary = apply_bundle_to_state(&mut config, &mut vault, bundle);
        assert_eq!(summary.groups_added, 1);
        assert_eq!(config.groups.len(), 2);
        assert_eq!(config.groups[1].id, "cv1-grp-fresh");
    }
}
