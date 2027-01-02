use super::super::import_merge::{correct_browsed_eu, resolve_custom_game_dirs};
use super::*;
use crate::discovery::install_region;

#[test]
fn managed_launch_tools_survive_a_restart_and_rescan_in_a_custom_profile() {
    let profile = TestDir::new("launch-tool-profile");
    check_managed_tools_after_restart(profile.path(), None);
}

#[cfg(not(windows))]
#[test]
fn managed_launch_tools_survive_a_restart_in_a_browsed_prefix() {
    for nested in [false, true] {
        let profile = TestDir::new("launch-tool-profile");
        let prefix = TestDir::new("custom-wine");
        let root = if nested { prefix.join("pfx") } else { prefix.path().to_owned() };
        eu_install(&root);
        check_managed_tools_after_restart(profile.path(), Some(prefix.path()));
    }
}

fn check_managed_tools_after_restart(profile: &Path, prefix: Option<&Path>) {
    use crate::installer::{resolve_ashita_install_dir, resolve_windower_install_dir};

    let prefix = prefix.and_then(Path::to_str);
    let windower = resolve_windower_install_dir(prefix, profile);
    let ashita = resolve_ashita_install_dir(prefix, profile);
    let custom = profile.join("Custom Windower");
    for dir in [&windower, &ashita, &custom] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let stock = windower.join("Hook.dll");
    let other = custom.join("Hook.dll");
    let plugin = ashita.join("Ashita.dll");
    for path in [&stock, &other, &plugin] {
        std::fs::write(path, b"fixture").unwrap();
    }
    let edited = windower.join("addons/Player/Player.lua");
    std::fs::create_dir_all(edited.parent().unwrap()).unwrap();
    std::fs::write(&edited, b"player edit").unwrap();
    {
        let mut engine = new_seeded_for_test(profile);
        engine.config.installations[0].wine_prefix = prefix.map(str::to_owned);
        engine.config.settings.install_prefix_dir = None;
        engine.config.settings.windower_path = None;
        engine.config.settings.ashita_path = None;
        engine.config.accounts[1].windower_path = Some(custom.to_string_lossy().into_owned());
        engine.save_config();
    }
    let mut reopened = Engine::new(profile.to_owned(), "absent.exe".into());
    for rescan in [false, true] {
        if rescan {
            reopened.discovered = DiscoveredEnvironment::default();
            reopened.discover_installs();
        }
        for (idx, dll) in [(0, &stock), (1, &other), (2, &plugin)] {
            let (_, _, spec) = reopened.build_launch_spec(idx, true, true).unwrap();
            assert_eq!(spec.hook_dll_path.as_deref().map(Path::new), Some(dll.as_path()));
        }
        assert_eq!(reopened.resolved_windower_update_dir().as_ref(), Some(&windower));
        assert!(reopened.config.settings.windower_path.is_none());
        if let Some(prefix) = prefix {
            // Looking for the tool must not enroll other games sharing the prefix.
            assert!(!reopened.config.installations.iter().any(|i| Path::new(&i.ffxi_dir).starts_with(prefix)));
        }
        assert_eq!(std::fs::read(&edited).unwrap(), b"player edit");
    }
}

fn eu_install(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let base = root.join("drive_c/Program Files (x86)/PlayOnline/SquareEnixEU");
    let game = base.join("FINAL FANTASY XI");
    let viewer = base.join("PlayOnlineViewer");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::create_dir_all(viewer.join("viewer/com")).unwrap();
    std::fs::write(game.join("FFXiMain.dll"), b"MZ").unwrap();
    std::fs::write(viewer.join("viewer/com/polcoreEU.dll"), b"MZ").unwrap();
    (base, game, viewer)
}

fn running_setup(region: Region) -> InstallJobProgress {
    InstallJobProgress {
        active: true,
        region,
        stage: crate::installer::InstallStage::RunningSetup,
        percent: 25,
        step: String::new(),
        detail: String::new(),
        parts_done: 0,
        parts_total: 1,
        bytes_done: 0,
        bytes_total: 0,
        rescan_installs: false,
        part_percents: vec![],
    }
}

#[test]
fn browse_syncs_the_installer_until_the_player_selects_a_region() {
    let root = TestDir::new("browse-region");
    let (eu, _, viewer) = eu_install(&root);
    write_viewer_area(&viewer.join("data/utf"), "01");
    let mut engine = Engine::new(root.path().to_owned(), "absent.exe".into());
    engine.config.installations.clear();
    engine.installer_region = Region::Us;
    let media = root.join("media");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(media.join("FFXI_EU.p01"), b"eu").unwrap();
    engine.dispatch(EngineAction::SetInstallerDir(Some(
        media.to_string_lossy().into_owned(),
    )));
    engine.install_job = Some(running_setup(Region::Us));
    engine.dispatch(EngineAction::SetCustomGameDir(eu.clone()));
    assert_eq!(engine.installer_region, Region::Us);
    assert_eq!(engine.installer_status.parts_downloaded, 0);
    engine.install_job = None;
    engine.dispatch(EngineAction::SetCustomGameDir(eu.clone()));
    let snap = engine.snapshot();
    assert_eq!(snap.installer_region, Region::Eu);
    assert_eq!(snap.installer_status.installer_dir, media);
    assert_eq!(snap.installer_status.parts_downloaded, 1);

    for (folder, region) in [("SQUARE", Region::Jp), ("SquareEnix", Region::Us)] {
        let game = eu.parent().unwrap().join(folder).join("FINAL FANTASY XI");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("FFXiMain.dll"), b"MZ").unwrap();
        engine.dispatch(EngineAction::SetCustomGameDir(game));
        assert_eq!(engine.snapshot().installer_region, region);
        assert_eq!(engine.installer_status.parts_downloaded, 0);
    }
    // Explicitly selecting the current default counts as a choice too.
    for choice in [Region::Us, Region::Jp] {
        engine.dispatch(EngineAction::SetInstallerRegion(choice));
        engine.dispatch(EngineAction::SetCustomGameDir(eu.clone()));
        assert_eq!(engine.snapshot().installer_region, choice);
        assert_eq!(engine.installer_status.parts_downloaded, 0);
        assert_eq!(engine.config.installations[0].region, Region::Eu);
        assert_eq!(engine.config.installations.len(), 3);
    }
}

#[cfg(not(windows))]
#[test]
fn browse_refreshes_managed_launch_tools_without_importing_other_games() {
    let profile = TestDir::new("browse-tools");
    let first = TestDir::new("first-prefix");
    let second = TestDir::new("other-prefix");
    let (eu, game, _) = eu_install(&first.join("pfx"));
    let (other, _, _) = eu_install(&second);
    let windower = first.join("pfx/drive_c/Windower4");
    let ashita = first.join("pfx/drive_c/Ashita4");
    let us = eu.parent().unwrap().join("SquareEnix/FINAL FANTASY XI");
    std::fs::create_dir_all(&us).unwrap();
    std::fs::write(us.join("FFXiMain.dll"), b"MZ").unwrap();
    std::fs::create_dir_all(&windower).unwrap();
    std::fs::create_dir_all(ashita.join("config/boot")).unwrap();
    std::fs::write(windower.join("HOOK.DLL"), b"fixture").unwrap();
    std::fs::write(
        windower.join("settings.xml"),
        r#"<profile name="Player"/>"#,
    )
    .unwrap();
    std::fs::write(ashita.join("Ashita.dll"), b"fixture").unwrap();
    std::fs::write(ashita.join("config/boot/local.ini"), b"").unwrap();
    let mut engine = Engine::new(profile.path().to_owned(), "absent.exe".into());
    engine.config.installations.clear();
    engine.discovered = DiscoveredEnvironment::default();
    engine.dispatch(EngineAction::SetCustomGameDir(eu.clone()));
    let snap = engine.snapshot();
    assert!(snap.windower_detected && snap.ashita_detected);
    assert_eq!(engine.windower_profiles, ["Player"]);
    assert_eq!(engine.ashita_inis, ["local.ini"]);
    assert_eq!(engine.resolved_windower_update_dir(), Some(windower.clone()));
    assert!(engine.config.settings.windower_path.is_none());
    assert!(engine.config.settings.ashita_path.is_none());
    assert_eq!(engine.config.installations.len(), 1);
    assert_eq!(Path::new(&engine.config.installations[0].ffxi_dir), game);

    let saved = engine.config.installations[0].clone();
    engine.dispatch(EngineAction::SetCustomGameDir(other));
    assert_eq!(engine.config.installations.len(), 2);
    assert_eq!(engine.config.installations[1].wine_prefix, saved.wine_prefix);
    assert!(!engine.snapshot().windower_detected);
    assert!(!engine.snapshot().ashita_detected);
    let custom = profile.join("Player Windower");
    std::fs::create_dir_all(&custom).unwrap();
    std::fs::write(custom.join("Hook.dll"), b"player").unwrap();
    engine.config.settings.windower_path = Some(custom.to_string_lossy().into_owned());
    engine.dispatch(EngineAction::SetCustomGameDir(eu));
    assert_eq!(engine.config.installations.len(), 2);
    assert_eq!(engine.config.installations[0].id, saved.id);
    assert_eq!(engine.resolved_windower_update_dir(), Some(custom));
    assert_eq!(
        engine.discovered.windower_hook_dll,
        Some(windower.join("HOOK.DLL"))
    );
    assert!(engine.snapshot().ashita_detected);
}

#[test]
fn browse_and_scan_agree_on_eu_before_registration() {
    let root = TestDir::new("eu-browse");
    let (base, game, viewer) = eu_install(&root);
    for selection in [
        root.path(),
        &base,
        &game,
        &viewer,
        &game.join("FFXiMain.dll"),
    ] {
        let (ffxi, pol, region, prefix) = resolve_custom_game_dirs(selection, &[]).unwrap();
        assert_eq!(
            (ffxi, pol, region),
            (game.clone(), viewer.clone(), Region::Eu)
        );
        #[cfg(not(windows))]
        assert_eq!(prefix.as_deref().map(Path::new), Some(root.path()));
        #[cfg(windows)]
        assert!(prefix.is_none());
    }
    #[cfg(not(windows))]
    {
        let env = crate::discovery::discover_environment_with_hints(&[root.path().to_owned()]);
        let found = env
            .installations
            .iter()
            .find(|i| Path::new(&i.ffxi_dir) == game.canonicalize().unwrap())
            .expect("default EU directory discovered");
        assert_eq!(found.region, Region::Eu);
        assert_eq!(Path::new(&found.pol_dir), viewer.canonicalize().unwrap());
    }
}

#[test]
fn region_recognizes_the_viewer_and_exact_path_components() {
    let root = TestDir::new("viewer-region");
    let viewer = root.join("viewer-root");
    assert_eq!(
        install_region(&viewer, r"C:\PlayOnline\SquareEnixEU\FINAL FANTASY XI"),
        Some(Region::Eu)
    );
    assert_eq!(
        install_region(&viewer, "PlayOnline/SQUARE"),
        Some(Region::Jp)
    );
    assert_eq!(
        install_region(&viewer, "PlayOnline/SquareEnixEU-backup"),
        None
    );
    assert_eq!(install_region(&viewer, "PlayOnline/SquareEnix"), None);
    std::fs::create_dir_all(viewer.join("VIEWER/Com")).unwrap();
    std::fs::write(viewer.join("VIEWER/Com/POLCOREEU.DLL"), b"MZ").unwrap();
    assert_eq!(install_region(&viewer, "My Games"), Some(Region::Eu));
}

#[test]
fn browse_targets_selected_install_for_repair_and_keeps_account_links() {
    let root = TestDir::new("eu-accounts");
    let (base, game, viewer) = eu_install(&root);
    let mut engine = new_seeded_for_test(&root);
    let mut old = engine.config.installations[0].clone();
    old.id = "custom-us".into();
    old.name = "FINAL FANTASY XI (US)".into();
    old.ffxi_dir = game.to_string_lossy().into_owned();
    old.pol_dir = viewer.to_string_lossy().into_owned();
    engine.config.accounts[0].install_id = old.id.clone();
    engine.config.installations.push(old.clone());
    engine.dispatch(EngineAction::SetCustomGameDir(base.clone()));
    let saved = LauncherConfig::load_or_default(&root).unwrap();
    assert_eq!(saved.installations.len(), 3);
    assert_eq!(saved.installations[0].id, old.id);
    assert_eq!(saved.installations[0].region, Region::Eu);
    assert_eq!(saved.installations[0].name, "FINAL FANTASY XI (EU)");
    assert_eq!(saved.accounts[0].install_id, old.id);

    old.name = "My EU client".into();
    let mut locked = old.clone();
    locked.patch_locked = true;
    let mut rows = [old.clone(), locked.clone()];
    assert!(correct_browsed_eu(&mut rows, &engine.logs));
    assert_eq!(rows[0].region, Region::Eu);
    assert_eq!(rows[0].name, old.name);
    assert_eq!(rows[1], locked);
    assert!(!correct_browsed_eu(&mut rows, &engine.logs));
    engine.config.installations = vec![locked.clone()];
    engine.dispatch(EngineAction::SetCustomGameDir(base));
    assert_eq!(engine.config.installations, vec![locked]);
}

#[cfg(unix)]
#[test]
fn proton_alias_cannot_duplicate_or_unlock_an_install() {
    let root = TestDir::new("eu-proton-alias");
    let (_, game, viewer) = eu_install(&root);
    std::os::unix::fs::symlink(".", root.join("pfx")).unwrap();
    let alias = root.join("pfx");
    let mut engine = new_seeded_for_test(&root);
    let mut installed = engine.config.installations[0].clone();
    installed.ffxi_dir = game.to_string_lossy().into_owned();
    installed.pol_dir = viewer.to_string_lossy().into_owned();
    installed.wine_prefix = Some(root.to_string_lossy().into_owned());
    installed.patch_locked = true;
    engine.config.installations = vec![installed.clone()];
    engine.dispatch(EngineAction::SetCustomGameDir(alias.clone()));
    assert_eq!(engine.config.installations, vec![installed.clone()]);

    engine.config.installations[0].patch_locked = false;
    engine.dispatch(EngineAction::SetCustomGameDir(alias));
    assert_eq!(engine.config.installations.len(), 1);
    let updated = &engine.config.installations[0];
    assert_eq!(updated.region, Region::Eu);
    assert_eq!(updated.id, installed.id);
    assert_eq!(updated.ffxi_dir, installed.ffxi_dir);
    assert_eq!(updated.pol_dir, installed.pol_dir);
    assert_eq!(updated.wine_prefix, installed.wine_prefix);
}

#[test]
fn stale_browse_entry_heals_on_scan_and_on_restart() {
    let root = TestDir::new("eu-migration");
    let (_, game, viewer) = eu_install(&root);
    let mut engine = new_seeded_for_test(&root);
    let id = "custom-us-2";
    let old = Installation {
        id: id.into(),
        name: "My client".into(),
        region: Region::Us,
        ffxi_dir: game.to_string_lossy().into_owned(),
        pol_dir: viewer.to_string_lossy().into_owned(),
        patch_locked: false,
        wrapper: GraphicsWrapper::XIris,
        wine_prefix: None,
        proton_path: None,
    };
    engine.config.installations = vec![old.clone()];
    engine.config.accounts[0].install_id = id.into();
    engine.config.settings.install_prefix_dir = Some(root.to_string_lossy().into_owned());
    engine.save_config();
    engine.dispatch(EngineAction::DiscoverInstalls);
    let check = || {
        let saved = LauncherConfig::load_or_default(&root).unwrap();
        let matches: Vec<_> = saved
            .installations
            .iter()
            .filter(|i| i.ffxi_dir == old.ffxi_dir)
            .collect();
        assert_eq!(matches.len(), 1);
        let entry = matches[0];
        assert_eq!(entry.region, Region::Eu);
        assert_eq!(entry.wrapper, GraphicsWrapper::XIris);
        assert_eq!(entry.name, old.name);
        assert_eq!(entry.id, id);
        assert_eq!(saved.accounts[0].install_id, id);
    };
    check();
    write_viewer_area(&viewer.join("data/utf"), "01");
    engine.config.installations = vec![old.clone()];
    engine.save_config();
    drop(engine);
    let _restarted = Engine::new(root.path().to_owned(), PathBuf::from("nonexistent-pol.exe"));
    check();
}

#[test]
fn checking_versions_cannot_clear_a_registration_failure() {
    let root = TestDir::new("repair-result");
    let mut engine = new_seeded_for_test(&root);
    let id = engine.config.installations[0].id.clone();
    let current = InstallUpdateStatus::UpToDate {
        pol_ver: "01".into(),
        ffxi_ver: "02".into(),
    };
    engine
        .install_update_status
        .insert(id.clone(), InstallUpdateStatus::RegistrationFailed);
    engine
        .update_status_tx
        .send(RetailStatusReply::Status(id.clone(), current.clone()))
        .unwrap();
    engine.poll_events();
    assert_eq!(
        engine.install_update_status[&id],
        InstallUpdateStatus::RegistrationFailed
    );

    // A completed reinstall may clear the failure for its own destination only.
    engine.config.settings.install_prefix_dir =
        Some(root.join("client").to_string_lossy().into_owned());
    let prefix = engine.config.settings.install_prefix_dir.clone();
    let (_, game, _) =
        crate::installer::default_direct_install_dirs(Region::Eu, prefix.as_deref()).unwrap();
    engine.clear_repaired_install(Region::Eu, prefix.as_deref());
    assert_eq!(
        engine.install_update_status[&id],
        InstallUpdateStatus::RegistrationFailed
    );
    engine.config.installations[0].region = Region::Eu;
    engine.config.installations[0].ffxi_dir = game.to_string_lossy().into_owned();
    engine.clear_repaired_install(Region::Eu, prefix.as_deref());
    assert!(!engine.install_update_status.contains_key(&id));
    engine
        .update_status_tx
        .send(RetailStatusReply::Status(id.clone(), current.clone()))
        .unwrap();
    engine.poll_events();
    assert_eq!(engine.install_update_status[&id], current);
}

#[test]
fn only_successful_repair_supersedes_a_registration_failure() {
    use crate::updater::UpdaterError;

    let root = TestDir::new("repair-retry");
    let mut engine = new_seeded_for_test(&root);
    let inst = &mut engine.config.installations[0];
    inst.ffxi_dir = root.join("unavailable").to_string_lossy().into_owned();
    let id = inst.id.clone();
    let current = InstallUpdateStatus::UpToDate {
        pol_ver: "01".into(),
        ffxi_ver: "02".into(),
    };
    let send = engine.update_status_tx.clone();
    send.send(RetailStatusReply::from_job(
        id.clone(),
        true,
        Err(UpdaterError::Registration("missing runner".into())),
    ))
    .unwrap();
    engine.poll_events();
    // Starting a retry is not proof of success. An unavailable folder fails
    // before any server connection or registry work.
    engine.dispatch(EngineAction::RepairInstall(id.clone()));
    let deadline = Instant::now() + Duration::from_secs(10);
    while engine.update_job.as_ref().is_some_and(|j| j.active) {
        assert!(Instant::now() < deadline);
        engine.poll_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(engine.update_job.as_ref().is_some_and(|j| j.failed));
    for reply in [
        RetailStatusReply::from_job(id.clone(), true, Err(UpdaterError::Cancelled)),
        RetailStatusReply::from_job(id.clone(), false, Ok(current.clone())),
        RetailStatusReply::Status(id.clone(), current.clone()),
        RetailStatusReply::Status("other".into(), current.clone()),
    ] {
        send.send(reply).unwrap();
        engine.poll_events();
        assert_eq!(
            engine.install_update_status[&id],
            InstallUpdateStatus::RegistrationFailed
        );
    }
    assert_eq!(engine.install_update_status["other"], current);
    send.send(RetailStatusReply::from_job(
        id.clone(),
        true,
        Ok(current.clone()),
    ))
    .unwrap();
    engine.poll_events();
    assert_eq!(engine.install_update_status[&id], current);
}

#[cfg(not(windows))]
#[test]
fn changing_prefix_cannot_redirect_a_running_setup_or_clear_a_different_failure() {
    let root = TestDir::new("install-prefix");
    let mut engine = new_seeded_for_test(&root);
    let a = root.join("A").to_string_lossy().into_owned();
    let b = root.join("B").to_string_lossy().into_owned();
    let mut inst = engine.config.installations[0].clone();
    engine.config.installations.clear();
    for (id, prefix) in [("A", &a), ("B", &b)] {
        let (pol, game, _) =
            crate::installer::default_direct_install_dirs(Region::Eu, Some(prefix)).unwrap();
        inst.id = id.into();
        inst.region = Region::Eu;
        inst.ffxi_dir = game.to_string_lossy().into_owned();
        inst.pol_dir = pol.to_string_lossy().into_owned();
        inst.wine_prefix = Some(prefix.clone());
        engine.config.installations.push(inst.clone());
        engine
            .install_update_status
            .insert(id.into(), InstallUpdateStatus::RegistrationFailed);
    }
    engine.config.settings.install_prefix_dir = Some(a.clone());
    engine.install_job = Some(running_setup(Region::Eu));
    engine.dispatch(EngineAction::SetInstallPrefixDir(Some(b.clone())));
    assert_eq!(engine.config.settings.install_prefix_dir.as_ref(), Some(&a));
    assert_eq!(
        engine.config.installations[0].wine_prefix.as_ref(),
        Some(&a)
    );

    // Returning from an external setup only triggers a scan. Direct setup
    // reports a confirmed destination independently of the current UI selection.
    let mut done = engine.install_job.clone().unwrap();
    done.active = false;
    done.stage = crate::installer::InstallStage::Completed;
    done.rescan_installs = true;
    engine.install_tx.send(done).unwrap();
    engine.poll_events();
    assert_eq!(
        engine.install_update_status["A"],
        InstallUpdateStatus::RegistrationFailed
    );
    engine.dispatch(EngineAction::SetInstallPrefixDir(Some(b.clone())));
    assert_eq!(engine.config.settings.install_prefix_dir, Some(b));
    engine
        .update_status_tx
        .send(RetailStatusReply::Reinstalled(Region::Eu, Some(a)))
        .unwrap();
    engine.poll_events();
    assert!(!engine.install_update_status.contains_key("A"));
    assert_eq!(
        engine.install_update_status["B"],
        InstallUpdateStatus::RegistrationFailed
    );
}

fn write_viewer_area(dir: &Path, area: &str) {
    const ENV_KEY: [u8; 8] = [0xfd, 0x31, 0x42, 0x53, 0x64, 0x75, 0x86, 0x97];
    let text = format!("POL_UCS_AREA_KBN,{area}\r\n\0");
    let env =
        crate::pol_codecs::PolFileCipher::new(ENV_KEY).encrypt(text.as_bytes(), text.len() as u32);
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("env.dat"), env).unwrap();
}

#[test]
fn repaired_eu_viewer_keeps_its_region_with_shared_western_data() {
    let root = TestDir::new("eu-repair");
    let (base, game, viewer) = eu_install(&root);
    let shared = viewer.join("DATA/Utf");
    write_viewer_area(&shared, "01");
    for path in [&base, &game, &viewer] {
        let (_, pol, region, _) = resolve_custom_game_dirs(path, &[]).unwrap();
        assert_eq!(pol, viewer);
        assert_eq!(region, Region::Eu);
    }
    assert_eq!(install_region(&viewer, "Custom location"), Some(Region::Eu));
    assert_eq!(
        crate::pol_codecs::read_pol_env_region(&viewer),
        Some(Region::Us)
    );

    // Explicit regional data, mixed viewers and the Japanese stream still win.
    write_viewer_area(&shared, "00");
    assert_eq!(install_region(&viewer, "SquareEnixEU"), Some(Region::Jp));
    write_viewer_area(&shared, "01");
    for name in ["POLCORE.DLL", "viewer/com/POLCORE.DLL"] {
        let common = viewer.join(name);
        std::fs::write(&common, b"MZ").unwrap();
        assert_eq!(install_region(&viewer, "SquareEnixEU"), Some(Region::Us));
        std::fs::remove_file(common).unwrap();
    }
    write_viewer_area(&viewer.join("eu"), "01");
    assert_eq!(install_region(&viewer, "SquareEnixEU"), Some(Region::Us));
    write_viewer_area(&viewer.join("eu"), "02");
    assert_eq!(install_region(&viewer, "SquareEnix"), Some(Region::Eu));
}

#[test]
fn a_fallback_viewer_cannot_switch_a_us_or_jp_game_to_another_region() {
    let root = TestDir::new("viewer-fallback-area");
    let parent = root.join("PlayOnline");
    let viewer = parent.join("PlayOnlineViewer");
    std::fs::create_dir_all(viewer.join("viewer/com")).unwrap();
    std::fs::write(viewer.join("viewer/com/polcore.dll"), b"MZ").unwrap();
    for (dir, expected, area, foreign) in [
        ("SQUARE", Region::Jp, "01", Region::Us),
        ("SquareEnix", Region::Us, "00", Region::Jp),
    ] {
        let game = parent.join(dir).join("FINAL FANTASY XI");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("FFXiMain.dll"), b"MZ").unwrap();
        write_viewer_area(&viewer.join("data/utf"), area);
        assert_eq!(crate::discovery::viewer_region(&viewer), Some(foreign));
        let (_, selected, region, _) = resolve_custom_game_dirs(&game, &[]).unwrap();
        assert_eq!(region, expected);
        assert_ne!(selected, viewer);
    }
}

#[test]
fn unrelated_eu_viewer_cannot_claim_a_partial_us_or_jp_client() {
    let root = TestDir::new("viewer-fallback");
    let playonline = root.join("PlayOnline");
    let foreign = playonline.join("PlayOnlineViewer");
    std::fs::create_dir_all(foreign.join("viewer/com")).unwrap();
    std::fs::write(foreign.join("viewer/com/polcoreEU.dll"), b"MZ").unwrap();
    for subdir in ["SquareEnix", "SQUARE"] {
        let base = playonline.join(subdir);
        let game = base.join("FINAL FANTASY XI");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("FFXiMain.dll"), b"MZ").unwrap();
        let (_, pol, region, _) = resolve_custom_game_dirs(&game, &[]).unwrap();
        assert_ne!(pol, foreign);
        assert_ne!(region, Region::Eu);
    }

    // Real EU viewers also exist in folders named simply SquareEnix.
    let generic = playonline.join("SquareEnix");
    let viewer = generic.join("PlayOnlineViewer");
    std::fs::create_dir_all(viewer.join("Viewer/COM")).unwrap();
    std::fs::write(viewer.join("Viewer/COM/PolCoreEU.DLL"), b"MZ").unwrap();
    let (_, pol, region, _) = resolve_custom_game_dirs(&generic, &[]).unwrap();
    assert_eq!(pol, viewer);
    assert_eq!(region, Region::Eu);
}

#[test]
fn only_replacing_the_missing_folder_resets_its_repair_result() {
    let root = TestDir::new("repair-replaced");
    let (base, _, _) = eu_install(&root);
    let mut engine = new_seeded_for_test(&root);
    let inst = &mut engine.config.installations[0];
    inst.ffxi_dir = root.join("missing").to_string_lossy().into_owned();
    let id = inst.id.clone();
    engine
        .install_update_status
        .insert(id.clone(), InstallUpdateStatus::RegistrationFailed);
    engine.update_job = Some(UpdateJobProgress::terminal(
        id.clone(),
        "Old client".into(),
        "Repair failed",
        false,
        0,
        None,
    ));
    engine.dispatch(EngineAction::SetCustomGameDir(base.clone()));
    assert_eq!(engine.config.installations[0].id, id);
    assert_ne!(
        engine.install_update_status.get(&id),
        Some(&InstallUpdateStatus::RegistrationFailed)
    );
    assert!(engine.update_job.is_none());
    engine
        .install_update_status
        .insert(id.clone(), InstallUpdateStatus::RegistrationFailed);
    engine.dispatch(EngineAction::SetCustomGameDir(base));
    assert_eq!(
        engine.install_update_status[&id],
        InstallUpdateStatus::RegistrationFailed
    );
}

#[test]
fn default_windower_hook_availability_follows_files_after_refresh() {
    let dir = TestDir::new("default-windower");
    let folder = dir.join("Windower");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("Windower.exe"), b"inert").unwrap();
    let mut engine = new_seeded_for_test(&dir);
    engine.discovered.windower_hook_dll = None;
    engine.dispatch(EngineAction::SetWindowerPath(Some(
        folder.to_string_lossy().into_owned(),
    )));
    let exe_only = engine.snapshot();
    assert!(exe_only.windower_exe_available);
    assert!(!exe_only.accounts[0].windower_hook_available);
    assert!(!exe_only.windower_detected);
    let hook = folder.join("Hook.dll");
    std::fs::write(&hook, b"inert").unwrap();
    engine.refresh_fs_probe_cache();
    let ready = engine.snapshot();
    assert!(ready.windower_detected && ready.accounts[0].windower_hook_available);
    engine.discovered.windower_hook_dll = Some(hook.clone());
    std::fs::rename(&hook, folder.join("Hook.disabled")).unwrap();
    std::fs::rename(folder.join("Windower.exe"), folder.join("renamed.tmp")).unwrap();
    std::fs::rename(folder.join("renamed.tmp"), folder.join("WINDOWER.EXE")).unwrap();
    engine.refresh_fs_probe_cache();
    let offline = engine.snapshot();
    assert!(!offline.windower_detected && !offline.accounts[0].windower_hook_available);
    assert!(offline.windower_exe_available);
    let (_, _, spec) = engine.build_launch_spec(0, true, true).unwrap();
    assert!(spec.hook_dll_path.is_none());
}

#[cfg(not(windows))]
#[test]
fn downloads_destination_does_not_move_the_selected_private_prefix() {
    let root = TestDir::new("eu-other-prefix");
    let mut engine = new_seeded_for_test(&root);
    let prior = root.join("Private client");
    let games = root.join("ゲーム");
    std::fs::create_dir_all(prior.join("drive_c")).unwrap();
    std::fs::create_dir_all(games.join("other-game")).unwrap();
    engine.selected_account = 2;
    let old_prefix = prior.to_string_lossy().into_owned();
    let private = &mut engine.config.installations[1];
    private.wine_prefix = Some(old_prefix.clone());
    assert!(private.patch_locked);
    assert_eq!(private.id, engine.config.accounts[2].install_id);
    engine.dispatch(EngineAction::SetInstallerRegion(Region::Eu));
    let destination = games.to_string_lossy().into_owned();
    engine.dispatch(EngineAction::SetInstallPrefixDir(Some(destination.clone())));
    let saved = LauncherConfig::load_or_default(&root).unwrap();
    assert_eq!(saved.installations[1].wine_prefix, Some(old_prefix.clone()));
    assert_eq!(
        saved.settings.install_prefix_dir.as_ref(),
        Some(&destination)
    );
    assert_eq!(
        engine.installer_status.linux_prefix,
        Some(games.join("ffxi-retail-eu"))
    );
    engine.dispatch(EngineAction::SetInstallPrefixDir(None));
    assert_eq!(engine.config.installations[1].wine_prefix, Some(old_prefix));
}

#[test]
fn browsing_the_same_game_keeps_its_known_separate_viewer() {
    let root = TestDir::new("eu-custom-viewer");
    let mut engine = new_seeded_for_test(&root);
    let game = root.join("ゲーム/FINAL FANTASY XI");
    let pol = root.join("PlayOnline Europe/PlayOnlineViewer");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join("FFXiMain.dll"), b"MZ").unwrap();
    std::fs::create_dir_all(pol.join("viewer/com")).unwrap();
    std::fs::write(pol.join("viewer/com/polcoreEU.dll"), b"MZ").unwrap();
    let inst = &mut engine.config.installations[0];
    inst.region = Region::Eu;
    inst.pol_dir = pol.to_string_lossy().into_owned();
    inst.ffxi_dir = game.to_string_lossy().into_owned();
    engine.dispatch(EngineAction::SetCustomGameDir(game.clone()));
    let inst = &engine.config.installations[0];
    assert_eq!(Path::new(&inst.pol_dir), pol);
    assert_eq!(inst.region, Region::Eu);
    assert_eq!(engine.config.installations.len(), 2);

    // A real viewer beside the game remains stronger evidence.
    let sibling = game.parent().unwrap().join("PlayOnlineViewer");
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(sibling.join("polcore.dll"), b"MZ").unwrap();
    engine.dispatch(EngineAction::SetCustomGameDir(game));
    let inst = &engine.config.installations[0];
    assert_eq!(Path::new(&inst.pol_dir), sibling);
    assert_eq!(inst.region, Region::Us);
}

#[cfg(not(windows))]
#[test]
fn system_prefix_picker_keeps_the_original_client_and_downloads_destination() {
    let root = TestDir::new("system-prefix");
    let mut engine = new_seeded_for_test(&root);
    let download = root.join("ダウンロード").to_string_lossy().into_owned();
    let runtime = root.join("My Wine").to_string_lossy().into_owned();
    let custom = root.join("My Scripts");
    std::fs::create_dir_all(&custom).unwrap();
    std::fs::write(custom.join("Hook.dll"), b"fixture").unwrap();
    engine.config.settings.windower_path = Some(custom.to_string_lossy().into_owned());
    engine.config.settings.install_prefix_dir = Some(download.clone());
    engine.selected_account = 2;
    let snap = engine.snapshot();
    assert!(!snap.system_prefix_custom);
    let target = snap.system_install_idx.unwrap();
    let id = engine.config.installations[target].id.clone();
    assert!(engine.config.installations[target].patch_locked);

    // Selection can change while the folder picker is open.
    engine.selected_account = 0;
    engine.dispatch(EngineAction::SetInstallWinePrefix {
        install_id: id.clone(),
        path: Some(runtime.clone()),
    });
    let saved = LauncherConfig::load_or_default(&root).unwrap();
    assert_eq!(saved.installations[target].id, id);
    assert_eq!(saved.installations[target].wine_prefix, Some(runtime));
    assert!(saved.installations[0].wine_prefix.is_none());
    assert_eq!(saved.settings.install_prefix_dir, Some(download));
    assert_eq!(engine.resolved_windower_update_dir(), Some(custom));
    engine.selected_account = 2;
    assert!(engine.snapshot().system_prefix_custom);
    engine.dispatch(EngineAction::SetInstallWinePrefix {
        install_id: "removed".into(),
        path: None,
    });
    assert_eq!(engine.config.installations, saved.installations);
}

#[cfg(not(windows))]
#[test]
fn system_prefix_auto_uses_the_client_not_the_installer() {
    let root = TestDir::new("auto-prefix");
    let mut engine = new_seeded_for_test(&root);
    let (_, game, _) = eu_install(&root.join("本体/pfx"));
    let install = &mut engine.config.installations[0];
    install.ffxi_dir = game.to_string_lossy().into_owned();
    install.wine_prefix = Some(root.join("Custom").to_string_lossy().into_owned());
    let download = root.join("Download").to_string_lossy().into_owned();
    engine.config.settings.install_prefix_dir = Some(download.clone());
    engine.selected_account = 0;
    assert!(engine.snapshot().system_prefix_custom);
    engine.dispatch(EngineAction::SetInstallWinePrefix {
        install_id: engine.config.installations[0].id.clone(),
        path: None,
    });
    assert_eq!(engine.config.settings.install_prefix_dir, Some(download));
    let expected = root.join("本体/pfx");
    assert_eq!(
        engine.config.installations[0]
            .wine_prefix
            .as_deref()
            .map(Path::new),
        Some(expected.as_path())
    );
    assert!(!engine.snapshot().system_prefix_custom);
}

#[cfg(not(windows))]
#[test]
fn a_game_only_prefix_never_becomes_its_own_viewer() {
    let root = TestDir::new("partial-viewer");
    let prefix = root.join("ゲーム");
    let prefix_str = prefix.to_string_lossy().into_owned();
    let (pol, game, _) =
        crate::installer::default_direct_install_dirs(Region::Eu, Some(&prefix_str)).unwrap();
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join("FFXiMain.dll"), b"MZ").unwrap();
    let env = crate::discovery::discover_environment_with_hints(&[prefix]);
    let found = env
        .installations
        .iter()
        .find(|i| Path::new(&i.ffxi_dir) == game.canonicalize().unwrap())
        .unwrap();
    assert_eq!(Path::new(&found.pol_dir), pol);
    assert!(!Engine::install_exists_on_disk(found));
}

#[cfg(not(windows))]
#[test]
fn saved_game_only_fallback_is_repaired_without_touching_locked_clients() {
    let root = TestDir::new("saved-partial-viewer");
    let parent = root.join("ゲーム/SquareEnixEU");
    let game = parent.join("FINAL FANTASY XI");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join("FFXiMain.dll"), b"MZ").unwrap();
    let mut cfg = LauncherConfig::default();
    seed_starter_workspace(&mut cfg);
    for inst in &mut cfg.installations {
        inst.ffxi_dir = game.to_string_lossy().into_owned();
        inst.pol_dir = inst.ffxi_dir.clone();
        inst.region = Region::Eu;
    }
    cfg.save(root.path()).unwrap();
    let reopened = Engine::new(root.path().to_owned(), "absent.exe".into());
    let installs = &reopened.config.installations;
    let retail = installs.iter().find(|i| !i.patch_locked).unwrap();
    let private = installs.iter().find(|i| i.patch_locked).unwrap();
    assert_eq!(Path::new(&retail.pol_dir), parent.join("PlayOnlineViewer"));
    assert_eq!(Path::new(&private.pol_dir), game);
}

#[cfg(not(windows))]
#[test]
fn setup_cannot_start_over_a_protected_or_busy_destination() {
    let root = TestDir::new("busy-destination");
    let mut engine = new_seeded_for_test(&root);
    let prefix = root.join("ゲーム").to_string_lossy().into_owned();
    let (pol, game, _) =
        crate::installer::default_direct_install_dirs(Region::Eu, Some(&prefix)).unwrap();
    // An invalid source ensures even an unexpected setup worker stops at
    // path validation, before networking, media handling or writes.
    engine.config.settings.installer_dir =
        Some(root.join("bad\nsource").to_string_lossy().into_owned());
    engine.config.settings.install_prefix_dir = Some(prefix);
    engine.installer_region = Region::Eu;
    let inst = &mut engine.config.installations[0];
    inst.region = Region::Eu;
    inst.ffxi_dir = game.to_string_lossy().into_owned();
    inst.pol_dir = pol.to_string_lossy().into_owned();
    inst.patch_locked = true;
    let id = inst.id.clone();
    engine.dispatch(EngineAction::StartRunOfficialSetup);
    let job = engine.install_job.as_ref().unwrap();
    assert_eq!(job.stage, crate::installer::InstallStage::Error);
    assert!(job.detail.contains("patch-locked"));

    engine.config.installations[0].patch_locked = false;
    engine.update_job = Some(UpdateJobProgress {
        install_id: id.clone(),
        active: true,
        ..Default::default()
    });
    engine.dispatch(EngineAction::StartRunOfficialSetup);
    let job = engine.install_job.as_ref().unwrap();
    assert!(job.detail.contains("update"));
    engine.update_job = None;
    let account = engine.config.accounts[0].id.clone();
    engine.sessions.entry(account).or_default().lamp = AccountLamp::Game;
    engine.dispatch(EngineAction::StartRunOfficialSetup);
    let job = engine.install_job.as_ref().unwrap();
    assert!(job.detail.contains("Close"));
    assert!(!game.exists());
}

#[cfg(not(windows))]
#[test]
fn repair_cannot_race_an_in_progress_setup_for_the_same_game() {
    let root = TestDir::new("setup-before-repair");
    let mut engine = new_seeded_for_test(&root);
    let prefix = root.join("ゲーム").to_string_lossy().into_owned();
    let (pol, game, _) =
        crate::installer::default_direct_install_dirs(Region::Eu, Some(&prefix)).unwrap();
    engine.config.settings.install_prefix_dir = Some(prefix);
    let inst = &mut engine.config.installations[0];
    inst.region = Region::Eu;
    inst.ffxi_dir = game.to_string_lossy().into_owned();
    inst.pol_dir = pol.to_string_lossy().into_owned();
    let id = inst.id.clone();
    engine.install_job = Some(running_setup(Region::Eu));
    assert!(!engine.setup_writing_to(&engine.config.installations[1]));
    engine.dispatch(EngineAction::SetInstallerRegion(Region::Us));
    engine.dispatch(EngineAction::RepairInstall(id.clone()));
    assert!(engine.update_job.is_none());
    engine.dispatch(EngineAction::VerifyInstall(id));
    assert!(engine.update_job.is_none());
}

#[cfg(not(windows))]
fn setup_fixture(root: &TestDir) -> Engine {
    let mut engine = new_seeded_for_test(root);
    let prefix = root.join("ヨーロッパ");
    std::fs::create_dir_all(prefix.join("pfx/drive_c")).unwrap();
    let prefix = prefix.to_string_lossy().into_owned();
    let (pol, game, _) =
        crate::installer::default_direct_install_dirs(Region::Eu, Some(&prefix)).unwrap();
    engine.config.settings.installer_dir =
        Some(root.join("bad\nsource").to_string_lossy().into_owned());
    engine.config.settings.install_prefix_dir = Some(prefix);
    engine.installer_region = Region::Eu;
    let inst = &mut engine.config.installations[0];
    inst.region = Region::Eu;
    inst.ffxi_dir = game.to_string_lossy().into_owned();
    inst.pol_dir = pol.to_string_lossy().into_owned();
    engine
}

#[cfg(not(windows))]
#[test]
fn setup_uses_the_safe_regional_child_not_an_existing_sibling() {
    let root = TestDir::new("container-siblings");
    let mut engine = setup_fixture(&root);
    engine.install_job = Some(running_setup(Region::Eu));
    let sibling = engine.config.installations[0].clone();
    engine.config.settings.install_prefix_dir = Some(root.to_string_lossy().into_owned());
    assert!(!engine.setup_writing_to(&sibling));
    assert!(!engine.game_files_busy(&sibling.id));
    let mut target = sibling;
    target.pol_dir.clear();
    target.ffxi_dir = root
        .join("ffxi-retail-eu/drive_c/Program Files (x86)/PlayOnline/SquareEnixEU/FINAL FANTASY XI")
        .to_string_lossy()
        .into_owned();
    assert!(engine.setup_writing_to(&target));
    target.pol_dir = target
        .ffxi_dir
        .replace("FINAL FANTASY XI", "PlayOnlineViewer");
    target.ffxi_dir.clear();
    assert!(engine.setup_writing_to(&target));
    target.pol_dir.clear();
    assert!(!engine.setup_writing_to(&target));
    engine.config.installations.clear();
    assert!(!engine.game_files_busy(&target.id));
}

#[cfg(unix)]
#[test]
fn setup_covers_an_alias_even_before_the_product_folder_exists() {
    let root = TestDir::new("partial-target");
    let mut engine = setup_fixture(&root);
    let prefix = root.join("ヨーロッパ");
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&prefix, &alias).unwrap();
    let mut client = engine.config.installations[0].clone();
    client.ffxi_dir = alias
        .join(Path::new(&client.ffxi_dir).strip_prefix(&prefix).unwrap())
        .to_string_lossy()
        .into_owned();
    client.wine_prefix = Some(root.join("elsewhere").to_string_lossy().into_owned());
    client.pol_dir.clear();
    engine.install_job = Some(running_setup(Region::Eu));
    assert!(engine.setup_writing_to(&client));
}

#[cfg(not(windows))]
#[test]
fn setup_releases_only_affected_parked_hosts_before_writing() {
    let root = TestDir::new("parked-during-setup");
    let mut engine = setup_fixture(&root);
    for id in ["main", "lsb-1"] {
        engine.sessions.entry(id.into()).or_default().parked = true;
    }
    // The deliberately invalid media path can never reach the installation code.
    engine.dispatch(EngineAction::StartRunOfficialSetup);
    assert!(engine.install_job.as_ref().unwrap().active);
    assert!(!engine.sessions["main"].parked);
    assert!(engine.sessions["lsb-1"].parked);
}

#[cfg(not(windows))]
#[test]
fn setup_respects_another_running_client_sharing_regional_registration() {
    let root = TestDir::new("shared-registration");
    let mut engine = setup_fixture(&root);
    let inst = &mut engine.config.installations[0];
    inst.pol_dir = root.join("Separate Viewer").to_string_lossy().into_owned();
    inst.ffxi_dir = root.join("Separate Game").to_string_lossy().into_owned();
    inst.wine_prefix = Some(root.join("ヨーロッパ/pfx").to_string_lossy().into_owned());
    engine.sessions.entry("main".into()).or_default().lamp = AccountLamp::Game;
    engine.dispatch(EngineAction::StartRunOfficialSetup);
    assert!(
        engine
            .install_job
            .as_ref()
            .unwrap()
            .detail
            .contains("Close")
    );
}

#[cfg(not(windows))]
#[test]
fn play_and_warm_standby_cannot_queue_against_a_running_setup() {
    let root = TestDir::new("play-during-setup");
    let mut engine = setup_fixture(&root);
    let inst = engine.config.installations[0].clone();
    for dir in [&inst.ffxi_dir, &inst.pol_dir] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(Path::new(dir).join("patch.ver"), b"test").unwrap();
    }
    engine
        .install_update_status
        .insert(inst.id.clone(), InstallUpdateStatus::Checking);
    assert!(!engine.warm_standby_candidates(&inst.id).is_empty());
    engine.install_job = Some(running_setup(Region::Eu));
    engine.request_launch_indices(vec![0]);
    assert!(engine.pending_launch_after_check.is_empty());
    assert!(engine.warm_standby_candidates(&inst.id).is_empty());
    assert!(engine.pending_launch_after_update.is_empty());
    engine.install_job = None;
    engine.request_launch_indices(vec![0]);
    assert_eq!(engine.pending_launch_after_check[&inst.id].0, vec![0]);
}

#[cfg(not(windows))]
#[test]
fn setup_blocks_queued_updates_even_with_an_unrelated_update_active() {
    let root = TestDir::new("setup-and-queue");
    let mut engine = setup_fixture(&root);
    let id = engine.config.installations[0].id.clone();
    engine.install_job = Some(running_setup(Region::Eu));
    engine.update_job = Some(UpdateJobProgress {
        install_id: "unrelated".into(),
        active: true,
        ..Default::default()
    });
    engine.start_retail_job(id, vec![0], false);
    assert!(engine.pending_launch_after_update.is_empty());
}

#[cfg(not(windows))]
#[test]
fn queued_private_launch_rechecks_active_writes_before_target_dispatch() {
    let root = TestDir::new("deferred-play");
    let mut engine = setup_fixture(&root);
    // This inert legacy target exits before host creation, even with a broken gate.
    engine.config.accounts[0].target = ServerTarget::ExternalBootloader {
        name: "Fixture".into(),
        exe_path: String::new(),
        args: Vec::new(),
    };
    let inst = engine.config.installations[0].clone();
    engine.install_job = Some(running_setup(Region::Eu));
    engine.pending_launch_after_check.insert(
        inst.id.clone(),
        (vec![0], Instant::now() - Duration::from_secs(10)),
    );
    engine.poll_events();
    assert!(engine.pending_launch_after_check.is_empty());
    assert_eq!(
        engine.sessions["main"].status_text,
        "Wait for game files to finish updating."
    );
    crate::locale::with_test_japanese(true, || {
        assert_eq!(
            crate::locale::status::translate_status_text(&engine.sessions["main"].status_text),
            "ゲームファイルの更新完了をお待ちください。"
        );
    });
    engine.install_job = None;
    engine.update_job = Some(UpdateJobProgress {
        install_id: inst.id.clone(),
        active: true,
        ..Default::default()
    });
    engine.request_launch_indices(vec![0]);
    assert!(engine.pending_launch_after_update.is_empty());
    assert_eq!(
        engine.sessions["main"].status_text,
        "Wait for game files to finish updating."
    );
    engine.update_job = None;
    engine.launch_index(0);
    assert_eq!(
        engine.sessions["main"].status_text,
        "Switch to LandSandBoat"
    );
}

#[test]
fn active_update_precedes_missing_directory_skips() {
    let root = TestDir::new("updating-missing-files");
    let mut engine = new_seeded_for_test(&root);
    let inst = &mut engine.config.installations[0];
    inst.pol_dir = root.join("absent").to_string_lossy().into_owned();
    let id = inst.id.clone();
    engine.update_job = Some(UpdateJobProgress {
        install_id: id.clone(),
        active: true,
        ..Default::default()
    });
    assert_eq!(
        engine.prelaunch_update_gate(&engine.config.installations[0]),
        super::super::types::PrelaunchUpdateGate::NeedsUpdate
    );
    engine.request_launch_indices(vec![0]);
    assert_eq!(engine.pending_launch_after_update[&id], vec![0]);
}

#[test]
fn queued_update_releases_a_parked_host_even_after_setting_the_working_lamp() {
    let root = TestDir::new("queued-with-parked");
    let mut engine = new_seeded_for_test(&root);
    engine.config.settings.backup_before_update = false;
    // The update worker exits at MissingDir before it can open a network connection.
    let inst = &mut engine.config.installations[0];
    inst.ffxi_dir = root.join("absent-game").to_string_lossy().into_owned();
    inst.pol_dir = root.join("absent-viewer").to_string_lossy().into_owned();
    let id = inst.id.clone();
    engine.sessions.entry("main".into()).or_default().parked = true;
    engine.update_job = Some(UpdateJobProgress {
        install_id: "other".into(),
        active: true,
        ..Default::default()
    });
    engine.start_retail_job(id, vec![0], false);
    assert!(engine.sessions["main"].parked);
    assert_eq!(engine.sessions["main"].lamp, AccountLamp::Working);
    engine.update_job = None;
    assert!(engine.start_next_queued_retail_update());
    assert!(engine.update_job.as_ref().unwrap().active);
    assert!(!engine.sessions["main"].parked);
}

#[test]
fn update_blocks_file_aliases_and_keeps_the_original_worker_target() {
    use super::super::installer_jobs::InstallTarget;
    let root = TestDir::new("active-files");
    let mut engine = new_seeded_for_test(&root);
    let source = &mut engine.config.installations[0];
    source.ffxi_dir = root.join("ffxi").to_string_lossy().into_owned();
    source.pol_dir = root.join("pol").to_string_lossy().into_owned();
    let target = InstallTarget::client(source, false);
    engine.update_job = Some(UpdateJobProgress {
        install_id: source.id.clone(),
        active: true,
        ..Default::default()
    });
    let viewer = source.pol_dir.clone();
    source.pol_dir = root.join("different").to_string_lossy().into_owned();
    let other = &mut engine.config.installations[1];
    other.ffxi_dir = root.join("other-game").to_string_lossy().into_owned();
    other.pol_dir = viewer;
    let other_id = other.id.clone();

    // A live or pending game on the second install must not be stopped, even
    // if only the viewer overlaps. A failed preflight leaves standby intact.
    engine.sessions.entry("main".into()).or_default().parked = true;
    engine
        .sessions
        .entry("lsb-1".into())
        .or_default()
        .external_live = true;
    assert!(!engine.release_install_clients(&target));
    assert!(engine.sessions["main"].parked);
    let other = engine.sessions.get_mut("lsb-1").unwrap();
    other.external_live = false;
    other.pending_start_after_signin = true;
    assert!(!engine.release_install_clients(&target));
    assert!(engine.sessions["main"].parked);
    let other = engine.sessions.get_mut("lsb-1").unwrap();
    other.pending_start_after_signin = false;
    other.parked = true;
    assert!(engine.release_install_clients(&target));
    assert!(!engine.sessions["main"].parked && !engine.sessions["lsb-1"].parked);
    engine.update_target = Some(target);
    assert!(engine.game_files_busy(&other_id));
    engine.update_job.as_mut().unwrap().is_verify = true;
    assert!(!engine.game_files_busy(&other_id));
}

#[test]
fn only_repair_blocks_same_region_and_runtime_with_distinct_game_files() {
    use super::super::installer_jobs::InstallTarget;
    let root = TestDir::new("registration-overlap");
    let mut engine = new_seeded_for_test(&root);
    let shared = root.join("prefix");
    for (i, inst) in engine.config.installations.iter_mut().enumerate() {
        inst.ffxi_dir = root.join(format!("ffxi{i}")).to_string_lossy().into_owned();
        inst.pol_dir = root
            .join(format!("viewer{i}"))
            .to_string_lossy()
            .into_owned();
        inst.wine_prefix = Some(shared.to_string_lossy().into_owned());
    }
    let client = &engine.config.installations[0];
    let normal = InstallTarget::client(client, false);
    let repair = InstallTarget::client(client, true);
    let other = &mut engine.config.installations[1];
    assert!(!normal.overlaps(&InstallTarget::client(other, true)));
    assert!(repair.overlaps(&InstallTarget::client(other, true)));
    other.region = Region::Jp;
    assert!(!repair.overlaps(&InstallTarget::client(other, true)));
    #[cfg(not(windows))]
    {
        other.region = Region::Us;
        other.wine_prefix = Some(root.join("separate").to_string_lossy().into_owned());
        assert!(!repair.overlaps(&InstallTarget::client(other, true)));
    }
}

fn active_install_fixture(root: &TestDir) -> Engine {
    let mut engine = new_seeded_for_test(root);
    for (idx, inst) in engine.config.installations.iter_mut().enumerate() {
        inst.ffxi_dir = root
            .join(format!("ffxi-{idx}"))
            .to_string_lossy()
            .into_owned();
        inst.pol_dir = root
            .join(format!("viewer-{idx}"))
            .to_string_lossy()
            .into_owned();
        inst.wine_prefix = Some(
            root.join(format!("wine-{idx}"))
                .to_string_lossy()
                .into_owned(),
        );
    }
    engine.sessions.entry("main".into()).or_default().lamp = AccountLamp::Game;
    engine
}

#[test]
fn active_game_keeps_its_install_guard_after_account_edit() {
    use super::super::installer_jobs::InstallTarget;
    let root = TestDir::new("profile-retarget");
    let mut engine = active_install_fixture(&root);
    let first = engine.config.installations[0].clone();
    let second = engine.config.installations[1].id.clone();
    let edit = || EngineAction::UpdateAccountIdentity {
        idx: 0,
        name: "Renamed".into(),
        pol_id: "ZZZZ9876".into(),
        install_id: second.clone(),
        target: ServerTarget::Retail { region: Region::Us },
    };
    let original = engine.config.accounts[0].clone();
    assert!(engine.account_install_change_blocked(0, &second));
    assert!(!engine.account_install_change_blocked(0, ""));
    assert!(!engine.account_install_change_blocked(1, &second));
    engine.dispatch(edit());
    assert_eq!(engine.config.accounts[0], original);
    assert!(!engine.release_install_clients(&InstallTarget::client(&first, false)));
    assert!(!engine.account_install_change_blocked(0, &first.id));
    engine.dispatch(EngineAction::UpdateAccountIdentity {
        idx: 0,
        name: "Renamed".into(),
        pol_id: "ZZZZ9876".into(),
        install_id: first.id.clone(),
        target: original.target,
    });
    engine.dispatch(EngineAction::UpdateAccountHook {
        idx: 0,
        hook: HookLayer::Vanilla,
    });
    assert_eq!(engine.config.accounts[0].name, "Renamed");
    assert_eq!(engine.config.accounts[0].pol_id, "ZZZZ9876");
    assert_eq!(engine.config.accounts[0].hook, HookLayer::Vanilla);
    let sess = engine.sessions.get_mut("main").unwrap();
    sess.reset_to_ready();
    sess.external_live = true;
    assert!(engine.account_install_change_blocked(0, &second));
    engine.sessions.get_mut("main").unwrap().reset_to_ready();
    engine.dispatch(edit());
    assert_eq!(engine.config.accounts[0].install_id, second);
    assert!(engine.release_install_clients(&InstallTarget::client(&first, false)));
}

#[cfg(not(windows))]
#[test]
fn browsing_a_new_folder_does_not_reuse_the_missing_live_installation() {
    use super::super::installer_jobs::InstallTarget;
    let root = TestDir::new("missing-live-game");
    let mut engine = active_install_fixture(&root);
    let original = engine.config.installations[0].clone();
    let game = root.join("replacement/FINAL FANTASY XI");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join("FFXiMain.dll"), b"MZ").unwrap();
    // No viewer is present, so the Browse control cannot start a network check.
    engine.dispatch(EngineAction::SetCustomGameDir(game.clone()));
    assert_eq!(Path::new(&engine.config.installations[0].ffxi_dir), game);
    assert_ne!(engine.config.installations[0].id, original.id);
    assert_eq!(engine.config.accounts[0].install_id, original.id);
    assert!(!engine.release_install_clients(&InstallTarget::client(&original, false)));
    engine.dispatch(EngineAction::SetInstallWinePrefix {
        install_id: original.id.clone(),
        path: Some(root.join("new").to_string_lossy().into_owned()),
    });
    assert!(engine.config.installations.contains(&original));
}

#[test]
fn unlocked_update_cannot_queue_against_a_patch_locked_file_alias() {
    let root = TestDir::new("locked-shared-files");
    let mut engine = active_install_fixture(&root);
    engine.sessions.clear();
    let inst = engine.config.installations[0].clone();
    engine.update_job = Some(UpdateJobProgress {
        active: true,
        install_id: "unrelated".into(),
        ..Default::default()
    });
    let locked = engine.config.installations[1].clone();
    for game in [true, false] {
        let other = &mut engine.config.installations[1];
        *other = locked.clone();
        if game {
            other.ffxi_dir = inst.ffxi_dir.clone();
        } else {
            other.pol_dir = inst.pol_dir.clone();
        }
        engine.start_retail_job(inst.id.clone(), vec![0], false);
        assert!(engine.pending_launch_after_update.is_empty());
    }
    engine.config.installations[1] = locked;
    engine.config.installations[1]
        .wine_prefix
        .clone_from(&inst.wine_prefix);
    engine.start_retail_job(inst.id.clone(), vec![0], false);
    assert_eq!(engine.pending_launch_after_update[&inst.id], vec![0]);
}

#[cfg(not(windows))]
#[test]
fn browsing_the_same_partial_game_keeps_the_live_viewer_mapping() {
    let root = TestDir::new("live-viewer");
    let mut engine = active_install_fixture(&root);
    let original = engine.config.installations[0].clone();
    let game = Path::new(&original.ffxi_dir);
    std::fs::create_dir_all(game).unwrap();
    std::fs::write(game.join("FFXiMain.dll"), b"MZ").unwrap();
    engine.dispatch(EngineAction::SetCustomGameDir(game.to_path_buf()));
    assert_eq!(engine.config.installations[0], original);
    engine.sessions.get_mut("main").unwrap().reset_to_ready();
    engine.dispatch(EngineAction::SetCustomGameDir(game.to_path_buf()));
    assert_ne!(engine.config.installations[0].pol_dir, original.pol_dir);
}

#[cfg(not(windows))]
fn deps_host(
    engine: &mut Engine,
    index: usize,
    root: &Path,
    lamp: AccountLamp,
    exits: bool,
) -> std::sync::mpsc::Receiver<Option<HostCommand>> {
    use std::sync::{Arc, Condvar, Mutex, atomic::AtomicBool, mpsc};
    let id = engine.config.accounts[index].id.clone();
    let session = engine.sessions.entry(id.clone()).or_default();
    session.lamp = lamp;
    session.signed_in = lamp == AccountLamp::SignedIn;
    let (cmd_tx, rx) = mpsc::channel();
    engine.supervisor.lock_hosts().unwrap().insert(id, crate::supervisor::ActiveHost {
        session_id: index as u64 + 1,
        cmd_tx,
        detached: Arc::new(AtomicBool::new(false)),
        connected: Arc::new(AtomicBool::new(true)),
        supports_sibling_spawn: Arc::new(AtomicBool::new(false)),
        token_hex: String::new(),
        prefix_key: Some(root.to_owned()),
        wrapper: GraphicsWrapper::Native,
        used_ashita_cli: false,
        child_pid: None,
        exited: Arc::new((Mutex::new(exits), Condvar::new())),
        lsb_proxy: None,
    });
    rx
}

#[cfg(not(windows))]
#[test]
fn windower_deps_refuse_an_attached_error_before_stopping_any_login() {
    let dir = TestDir::new("windower-deps-error");
    let mut engine = new_seeded_for_test(&dir);
    let prefix = dir.join("compat");
    std::fs::create_dir_all(prefix.join("pfx/drive_c")).unwrap();
    engine.config.installations[0].wine_prefix = Some(prefix.to_string_lossy().into_owned());
    let idle = deps_host(&mut engine, 0, &prefix, AccountLamp::SignedIn, true);
    let game = deps_host(&mut engine, 1, &prefix, AccountLamp::Error, true);
    assert!(!engine.release_windower_deps_hosts());
    assert!(game.try_recv().is_err() && idle.try_recv().is_err());
    assert!(engine.supervisor.has_host("alt-1"));
    assert!(engine.supervisor.has_host("main"));
    assert!(!engine.sessions["alt-1"].shutdown_requested);
    assert!(engine.sessions["main"].signed_in);
}

#[cfg(not(windows))]
#[test]
fn windower_deps_release_only_idle_logins_in_the_selected_prefix() {
    let dir = TestDir::new("windower-deps-idle");
    let mut engine = new_seeded_for_test(&dir);
    let same = dir.join("compat");
    let other = dir.join("other");
    std::fs::create_dir_all(same.join("pfx/drive_c")).unwrap();
    std::fs::create_dir_all(other.join("drive_c")).unwrap();
    engine.config.installations[0].wine_prefix = Some(same.join("pfx").to_string_lossy().into_owned());
    engine.config.installations[1].wine_prefix = Some(other.to_string_lossy().into_owned());
    let idle = deps_host(&mut engine, 0, &same, AccountLamp::SignedIn, true);
    // Host identity wins over the current account binding.
    let outside = deps_host(&mut engine, 1, &other, AccountLamp::SignedIn, true);
    let parked = deps_host(&mut engine, 2, &same, AccountLamp::Ready, true);
    engine.sessions.get_mut("lsb-1").unwrap().parked = true;
    assert!(engine.release_windower_deps_hosts());
    assert_eq!(idle.try_recv().unwrap(), Some(HostCommand::SignOut));
    assert_eq!(parked.try_recv().unwrap(), Some(HostCommand::SignOut));
    assert!(outside.try_recv().is_err());
    assert!(engine.supervisor.has_host("alt-1"));
    assert!(engine.sessions["alt-1"].signed_in);
    assert_eq!(engine.sessions["main"].lamp, AccountLamp::Ready);
    assert!(!engine.sessions["lsb-1"].parked);
}

#[cfg(not(windows))]
#[test]
fn windower_deps_wait_for_the_idle_host_to_exit() {
    let dir = TestDir::new("windower-deps-timeout");
    let mut engine = new_seeded_for_test(&dir);
    let prefix = dir.join("bottle");
    std::fs::create_dir_all(prefix.join("drive_c")).unwrap();
    engine.config.installations[0].wine_prefix = Some(prefix.to_string_lossy().into_owned());
    let slow = deps_host(&mut engine, 0, &prefix, AccountLamp::SignedIn, false);
    assert!(!engine.release_windower_deps_hosts());
    assert_eq!(slow.try_recv().unwrap(), Some(HostCommand::SignOut));
}

#[cfg(not(windows))]
#[test]
fn windower_deps_block_pending_play_and_unknown_hosts_but_allow_stale_errors() {
    let dir = TestDir::new("windower-deps-check");
    let mut engine = new_seeded_for_test(&dir);
    let prefix = dir.join("prefix");
    std::fs::create_dir_all(prefix.join("drive_c")).unwrap();
    engine.config.installations[0].wine_prefix = Some(prefix.to_string_lossy().into_owned());
    let idle = deps_host(&mut engine, 0, &prefix, AccountLamp::SignedIn, true);
    for lamp in [AccountLamp::Game, AccountLamp::Working, AccountLamp::Code] {
        engine.sessions.entry("alt-1".into()).or_default().lamp = lamp;
        assert!(!engine.release_windower_deps_hosts());
    }
    let other = engine.sessions.get_mut("alt-1").unwrap();
    other.lamp = AccountLamp::Ready;
    other.pending_start_after_signin = true;
    assert!(!engine.release_windower_deps_hosts());
    let other = engine.sessions.get_mut("alt-1").unwrap();
    other.pending_start_after_signin = false;
    other.lamp = AccountLamp::Error;
    let unknown = deps_host(&mut engine, 2, &prefix, AccountLamp::Ready, true);
    assert!(!engine.release_windower_deps_hosts());
    engine.sessions.get_mut("lsb-1").unwrap().parked = true;
    engine.supervisor.lock_hosts().unwrap().get_mut("lsb-1").unwrap().prefix_key = None;
    assert!(!engine.release_windower_deps_hosts());
    assert!(idle.try_recv().is_err() && unknown.try_recv().is_err());
    engine.supervisor.lock_hosts().unwrap().remove("lsb-1");
    assert!(engine.release_windower_deps_hosts());
    assert_eq!(idle.try_recv().unwrap(), Some(HostCommand::SignOut));
    assert_eq!(engine.sessions["alt-1"].lamp, AccountLamp::Error);
}

#[cfg(target_os = "linux")]
#[test]
fn windower_deps_hold_the_selected_prefix_until_terminal_progress() {
    let root = TestDir::new("deps-during-play");
    let mut engine = setup_fixture(&root);
    let raw = engine.config.settings.install_prefix_dir.clone().unwrap();
    let pfx = Path::new(&raw).join("pfx");
    // Complete locally without ever invoking a Wine runner. Hold the terminal
    // message so the engine remains in the real in-progress state.
    std::fs::write(pfx.join("winetricks.log"), "dotnet48\ngdiplus\ncorefonts\n").unwrap();
    assert!(crate::installer::prefix_missing_windower_linux_verbs(Path::new(&raw)).is_empty());
    engine.config.installations[0].wine_prefix = Some(raw);
    let inst = engine.config.installations[0].clone();
    engine.dispatch(EngineAction::InstallWindowerLinuxDeps);
    let mut done = engine
        .tool_install_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(!done.active && done.succeeded);
    assert!(engine.tool_install_job.as_ref().unwrap().active);
    let other = engine.config.installations[1].id.clone();
    assert!(!engine.game_files_busy(&other));
    engine.config.installations[1].wine_prefix = Some(pfx.to_string_lossy().into_owned());
    engine.config.installations.swap(0, 1);
    assert!(engine.game_files_busy(&other));
    assert!(engine.warm_standby_candidates(&inst.id).is_empty());
    // Even without an active game, delayed Play must not reach target dispatch.
    engine.config.accounts[0].target = ServerTarget::ExternalBootloader {
        name: "Inert".into(),
        exe_path: String::new(),
        args: Vec::new(),
    };
    engine.dispatch(EngineAction::LaunchOne(0));
    assert_eq!(
        engine.sessions["main"].status_text,
        "Wait for game files to finish updating."
    );
    engine.launch_index(0);
    assert_eq!(
        engine.sessions["main"].status_text,
        "Wait for game files to finish updating."
    );
    // A different region still registers into this drive. An unrelated update
    // keeps the repair probe inert even if the dependency check regresses.
    engine.installer_region = Region::Us;
    engine.start_run_official_setup();
    let job = engine.install_job.as_ref().unwrap();
    assert!(!job.active && job.detail.contains("Windower"));
    engine.update_job = Some(UpdateJobProgress {
        active: true,
        install_id: "unrelated".into(),
        ..Default::default()
    });
    engine.start_retail_job(inst.id.clone(), vec![0], true);
    assert!(engine.pending_launch_after_update.is_empty());
    engine.update_job = None;
    engine.dispatch(EngineAction::CancelToolInstall);
    assert!(engine.game_files_busy(&inst.id));
    done.rescan_tools = false;
    engine.tool_install_tx.send(done).unwrap();
    engine.poll_events();
    assert!(!engine.game_files_busy(&inst.id) && !engine.game_files_busy(&other));
    assert!(!engine.warm_standby_candidates(&inst.id).is_empty());
    engine.launch_index(0);
    assert_eq!(
        engine.sessions["main"].status_text,
        "Switch to LandSandBoat"
    );
}
