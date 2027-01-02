use super::*;
use crate::discovery::unique_install_id;
use crate::graphics::DgVoodooProgress;
use crate::hook_manager::{
    HookItemKind, HookItemSource, HookManagedItem, HookManagerTool, TrackedGithubItem,
    WindowerProfileSummary,
};
use crate::market::MarketSearchResult;
use crate::tool_updates::HookUpdateState;
use crate::updater::{InstallUpdateStatus, UpdateJobProgress};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

fn make_retail_dirs(dir: &TestDir, tag: &str) -> (PathBuf, PathBuf) {
    let ffxi_dir = dir.join(format!("FFXI-{tag}"));
    let pol_dir = dir.join(format!("POL-{tag}"));
    std::fs::create_dir_all(&ffxi_dir).unwrap();
    std::fs::create_dir_all(&pol_dir).unwrap();
    std::fs::write(ffxi_dir.join("FFXiMain.dll"), b"MZ").unwrap();
    std::fs::write(pol_dir.join("polcore.dll"), b"MZ").unwrap();
    std::fs::write(ffxi_dir.join("patch.ver"), b"ver").unwrap();
    std::fs::write(pol_dir.join("patch.ver"), b"ver").unwrap();
    (ffxi_dir, pol_dir)
}

fn make_install(id: &str, name: &str, root: &str) -> Installation {
    Installation {
        id: id.into(),
        name: name.into(),
        region: Region::Us,
        ffxi_dir: format!("{root}/FFXI"),
        pol_dir: format!("{root}/POL"),
        patch_locked: false,
        wrapper: GraphicsWrapper::Native,
        wine_prefix: None,
        proton_path: None,
    }
}

fn make_hook_item(kind: HookItemKind, name: &str) -> HookManagedItem {
    HookManagedItem {
        id: format!("{}:{name}", kind.label().to_ascii_lowercase()),
        name: name.into(),
        kind,
        source: HookItemSource::Custom,
        installed: true,
        enabled: true,
        via_init_txt: false,
        autoload_order: None,
        init_txt_order: None,
        version: String::new(),
        author: String::new(),
        description: String::new(),
        has_data_dir: false,
        url: None,
        github: None,
        status: None,
    }
}

pub(super) fn attach_mock_host(
    engine: &Engine,
    acc_id: &str,
    token_byte: u8,
    expected_cmds: usize,
) -> (mpsc::Receiver<HostCommand>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let token = [token_byte; 32];
    let token_hex = crystal_ipc::encode_token_hex(&token);
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        crystal_ipc::accept_server_handshake(&mut s, &token).unwrap();
        for _ in 0..expected_cmds {
            if let Ok(Some(cmd)) = crystal_ipc::read_frame::<_, HostCommand>(&mut s) {
                let _ = cmd_tx.send(cmd);
            }
        }
    });
    reattach_mock(engine, acc_id, "Main", port, &token_hex);
    (cmd_rx, handle)
}

#[test]
fn beta4_wrapper_startup_race_gates_auto_presign_clears_errors_and_resumes_on_ready() {
    let dir = TestDir::new("b5-wrapper-race");
    let fake_host = dir.join("pol.exe");
    std::fs::write(&fake_host, b"MZ-HOST").unwrap();
    let mut engine = Engine::new(dir.to_path_buf(), fake_host);
    seed_starter_workspace(&mut engine.config);

    let (ffxi_dir, pol_dir) = make_retail_dirs(&dir, "dg");
    let inst_id = engine.config.installations[0].id.clone();
    engine.config.installations[0].ffxi_dir = ffxi_dir.to_string_lossy().into_owned();
    engine.config.installations[0].pol_dir = pol_dir.to_string_lossy().into_owned();
    engine.config.installations[0].wrapper = GraphicsWrapper::DgVoodoo2;
    engine.config.settings.pre_sign_in = true;
    engine.config.settings.warm_standby = false;
    engine.config.accounts[0].install_id = inst_id.clone();
    engine.config.accounts[0].pol_id = "ABCD1234".into();
    engine.config.accounts[0].hook = HookLayer::Windower4;
    let acc_id = engine.config.accounts[0].id.clone();
    engine.vault.set(
        &acc_id,
        make_creds("hero_se", "SePass123", "PolPass123", None),
    );
    engine.windower_update = HookUpdateState::Updating {
        percent: 50,
        step: "Updating…".into(),
    };
    engine.install_update_status.insert(
        inst_id.clone(),
        InstallUpdateStatus::UpToDate {
            pol_ver: "20261022_0".into(),
            ffxi_ver: "30261102_1".into(),
        },
    );
    engine.refresh_fs_probe_cache();

    // 1. Missing dgVoodoo2 skips auto-presign cleanly; manual PreSignInOne still reports error.
    assert!(!engine.is_wrapper_ready_for_auto_presign(GraphicsWrapper::DgVoodoo2));
    engine.queue_auto_presign_for_install(&inst_id);
    assert!(engine.pending_presigns.is_empty());

    engine.windower_update = HookUpdateState::NotInstalled;
    engine.pre_sign_in_index(0, true);
    assert_ne!(
        engine.sessions.get(&acc_id).map(|s| s.lamp),
        Some(AccountLamp::Error)
    );
    engine.pre_sign_in_index(0, false);
    assert_eq!(engine.sessions[&acc_id].lamp, AccountLamp::Error);
    assert!(engine.sessions[&acc_id].is_wrapper_missing_error());

    // 2. dg_job completion while Checking clears stale error without queueing presign.
    let dg_dir = crate::graphics::dgvoodoo_dir(&dir);
    std::fs::create_dir_all(&dg_dir).unwrap();
    std::fs::write(dg_dir.join("D3D8.dll"), b"MZ-DG").unwrap();
    std::fs::write(dg_dir.join("dgVoodoo.conf"), b"[DirectX]\n").unwrap();
    std::fs::write(dg_dir.join("pol.exe"), b"MZ-HOST").unwrap();
    engine.windower_update = HookUpdateState::Updating {
        percent: 50,
        step: "Updating…".into(),
    };
    engine
        .install_update_status
        .insert(inst_id.clone(), InstallUpdateStatus::Checking);
    engine.dg_job = Some(DgVoodooProgress {
        active: true,
        step: "Downloading…".into(),
        percent: 50,
        error: None,
    });
    engine
        .dg_job_tx
        .send(DgVoodooProgress {
            active: false,
            step: "Installed verified dgVoodoo2".into(),
            percent: 100,
            error: None,
        })
        .unwrap();
    engine.poll_events();
    assert_eq!(engine.sessions[&acc_id].lamp, AccountLamp::Ready);
    assert!(engine.pending_presigns.is_empty());

    // 3. dg_job completion when UpToDate clears stale error and resumes auto-pre-sign-in.
    engine.sessions.get_mut(&acc_id).unwrap().lamp = AccountLamp::Error;
    engine.sessions.get_mut(&acc_id).unwrap().status_text =
        "Install dgVoodoo2 in Settings -> Graphics".into();
    engine.install_update_status.insert(
        inst_id.clone(),
        InstallUpdateStatus::UpToDate {
            pol_ver: "20261022_0".into(),
            ffxi_ver: "30261102_1".into(),
        },
    );
    engine
        .dg_job_tx
        .send(DgVoodooProgress {
            active: false,
            step: "Installed verified dgVoodoo2".into(),
            percent: 100,
            error: None,
        })
        .unwrap();
    engine.poll_events();
    assert_eq!(engine.sessions[&acc_id].lamp, AccountLamp::Ready);
    assert!(engine.pending_presigns.iter().any(|p| p.idx == 0 && p.auto_presign));

    // 4. Switching to missing XIris clears errors without presign; xiris_job completion resumes.
    engine.pending_presigns.clear();
    engine.sessions.get_mut(&acc_id).unwrap().lamp = AccountLamp::Error;
    engine.sessions.get_mut(&acc_id).unwrap().status_text =
        "Install dgVoodoo2 in Settings -> Graphics".into();
    engine.set_install_wrapper(&inst_id, GraphicsWrapper::XIris);
    assert_eq!(engine.sessions[&acc_id].lamp, AccountLamp::Ready);
    assert!(engine.pending_presigns.is_empty());

    let xi_dir = crate::graphics::xiris_dir(&dir);
    std::fs::create_dir_all(&xi_dir).unwrap();
    std::fs::write(xi_dir.join("d3d8.dll"), b"MZ-XIRIS").unwrap();
    std::fs::write(xi_dir.join("xiris-helper.exe"), b"MZ-HELPER").unwrap();
    std::fs::write(xi_dir.join("pol.exe"), b"MZ-HOST").unwrap();
    engine.sessions.get_mut(&acc_id).unwrap().lamp = AccountLamp::Error;
    engine.sessions.get_mut(&acc_id).unwrap().status_text =
        "Install XIris in Settings -> Graphics".into();
    engine
        .xiris_job_tx
        .send((
            DgVoodooProgress {
                active: false,
                step: "Installed verified XIris".into(),
                percent: 100,
                error: None,
            },
            Some(crate::engine::XIrisJobResult::Release("v1.0.17".into())),
        ))
        .unwrap();
    engine.poll_events();
    assert_eq!(engine.sessions[&acc_id].lamp, AccountLamp::Ready);
    assert!(engine.pending_presigns.iter().any(|p| p.idx == 0 && p.auto_presign));

    // 5. Switching to ready Native wrapper clears error and resumes auto-pre-sign-in.
    engine.pending_presigns.clear();
    engine.sessions.get_mut(&acc_id).unwrap().lamp = AccountLamp::Error;
    engine.sessions.get_mut(&acc_id).unwrap().status_text =
        "Install XIris in Settings -> Graphics".into();
    engine.set_install_wrapper(&inst_id, GraphicsWrapper::Native);
    assert_eq!(engine.sessions[&acc_id].lamp, AccountLamp::Ready);
    assert!(engine.pending_presigns.iter().any(|p| p.idx == 0 && p.auto_presign));
}

#[test]
fn beta4_install_xiris_addons_enables_autoload_and_defers_missing_luacore_off_ui_thread() {
    let dir = TestDir::new("b5-xiris-addons");
    let mut engine = new_seeded_for_test(&dir);

    let xi_dir = crate::graphics::xiris_dir(&dir);
    std::fs::create_dir_all(xi_dir.join("windower").join("xiris")).unwrap();
    std::fs::create_dir_all(xi_dir.join("addons").join("xiris")).unwrap();
    std::fs::write(xi_dir.join("d3d8.dll"), b"MZ-XIRIS").unwrap();
    std::fs::write(xi_dir.join("xiris-helper.exe"), b"MZ-HELPER").unwrap();
    std::fs::write(xi_dir.join("windower/xiris/xiris.lua"), b"-- windower xiris\n").unwrap();
    std::fs::write(xi_dir.join("addons/xiris/xiris.lua"), b"-- ashita xiris\n").unwrap();
    crate::graphics::xiris_tests::record_stock_templates(&xi_dir);

    let wdir = dir.join("Windower4");
    std::fs::create_dir_all(wdir.join("plugins")).unwrap();
    std::fs::write(wdir.join("Hook.dll"), b"MZ").unwrap();
    std::fs::write(wdir.join("plugins/LuaCore.dll"), b"MZ").unwrap();
    engine.config.settings.windower_path =
        Some(wdir.join("Hook.dll").to_string_lossy().into_owned());

    let adir = dir.join("Ashita4");
    std::fs::create_dir_all(adir.join("config/boot")).unwrap();
    std::fs::create_dir_all(adir.join("scripts")).unwrap();
    std::fs::write(adir.join("Ashita.dll"), b"MZ").unwrap();
    std::fs::write(
        adir.join("config/boot/example-retail.ini"),
        "[ashita.boot]\nscript = default.txt\n",
    )
    .unwrap();
    std::fs::write(adir.join("scripts/default.txt"), "/wait 3\n/exec init.txt\n").unwrap();
    engine.config.settings.ashita_path =
        Some(adir.join("Ashita.dll").to_string_lossy().into_owned());

    // A second click during an install or import must not copy a partially staged addon.
    engine.xiris_job = Some(DgVoodooProgress {
        active: true,
        step: "Staging XIris runtime…".into(),
        percent: 96,
        error: None,
    });
    engine.dispatch(EngineAction::InstallXIrisAddons);
    assert!(!wdir.join("addons").exists() && !adir.join("addons").exists());
    assert!(!wdir.join("settings.xml").exists());
    assert_eq!(
        std::fs::read_to_string(adir.join("scripts/default.txt")).unwrap(),
        "/wait 3\n/exec init.txt\n",
    );
    engine.xiris_job = None;

    // A local addon with the same name must not be replaced or enabled. The other tool
    // should still get the official version and autoload configuration.
    let custom = wdir.join("addons/xiris/xiris.lua");
    std::fs::create_dir_all(custom.parent().unwrap()).unwrap();
    std::fs::write(&custom, b"custom xiris").unwrap();
    engine.install_xiris_addons_action();
    assert_eq!(std::fs::read(&custom).unwrap(), b"custom xiris");
    assert!(!std::fs::read_to_string(wdir.join("settings.xml")).unwrap_or_default().contains("<addon>xiris</addon>"));
    assert!(std::fs::read_to_string(adir.join("scripts/default.txt")).unwrap().contains("/addon load xiris"));
    assert!(engine.logs.snapshot().iter().any(|e| e.message.contains("Kept local XIris addon")));

    std::fs::remove_file(&custom).unwrap();
    engine.config.settings.windower_prefer_init_txt = true;
    engine.install_xiris_addons_action();
    assert!(custom.is_file());
    assert!(!wdir.join("settings.xml").exists());
    assert!(engine.logs.snapshot().iter().any(|e| e.message.contains("Prefer init.txt is on")));
    engine.config.settings.windower_prefer_init_txt = false;
    engine.install_xiris_addons_action();

    assert!(wdir.join("addons/xiris/xiris.lua").is_file());
    let settings_xml = std::fs::read_to_string(wdir.join("settings.xml")).unwrap();
    assert!(settings_xml.contains("<plugin>LuaCore</plugin>"));
    assert!(settings_xml.contains("<addon>xiris</addon>"));
    assert!(engine.hook_mgr.busy_item.is_none());

    assert!(adir.join("addons/xiris/xiris.lua").is_file());
    let ashita_script = std::fs::read_to_string(adir.join("scripts/default.txt")).unwrap();
    let load_addons = ashita_script.find("/load addons").unwrap();
    let addon_xiris = ashita_script.find("/addon load xiris").unwrap();
    let wait_pos = ashita_script.find("/wait 3").unwrap();
    assert!(load_addons < wait_pos && addon_xiris < wait_pos);

    // Must-Fix #4: When LuaCore.dll is missing and a Windower update is busy, action completes
    // immediately without blocking on network while keeping autoload enabled and logging guidance.
    std::fs::remove_file(wdir.join("plugins/LuaCore.dll")).unwrap();
    engine.windower_update = HookUpdateState::Updating {
        percent: 10,
        step: "Updating…".into(),
    };
    engine.install_xiris_addons_action();
    assert!(
        engine
            .logs
            .snapshot()
            .iter()
            .any(|e| e.message.contains("LuaCore.dll is missing"))
    );
}

#[test]
fn shutdown_index_handles_error_lamp_with_live_host_and_prunes_all_deferred_queues() {
    let dir = TestDir::new("b5-shutdown-live-and-queues");
    let mut engine = new_seeded_for_test(&dir);
    let acc_id = engine.config.accounts[0].id.clone();

    engine
        .pending_launch_after_check
        .insert("retail-us".into(), (vec![0, 1], Instant::now()));
    engine
        .pending_launch_after_update
        .insert("retail-us".into(), vec![0]);
    engine.pending_hook_update_launches.push(0);
    {
        let sess = engine.sessions.entry(acc_id.clone()).or_default();
        sess.lamp = AccountLamp::Working;
        sess.status_text = "Checking for updates…".into();
    }
    engine.shutdown_index(0);
    assert_eq!(
        engine
            .pending_launch_after_check
            .get("retail-us")
            .map(|(q, _)| q.as_slice()),
        Some(&[1][..])
    );
    assert!(!engine.pending_launch_after_update.contains_key("retail-us"));
    assert!(engine.pending_hook_update_launches.is_empty());
    assert_eq!(engine.sessions[&acc_id].lamp, AccountLamp::Ready);

    let (cmd_rx, host_thread) = attach_mock_host(&engine, &acc_id, 0x61, 2);
    {
        let sess = engine.sessions.entry(acc_id.clone()).or_default();
        sess.lamp = AccountLamp::Error;
        sess.status_text = "Crashed".into();
        sess.shutdown_requested = false;
    }
    engine.shutdown_index(0);
    engine.shutdown_index(0);

    assert_eq!(cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(), HostCommand::Shutdown);
    assert_eq!(
        cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        HostCommand::ForceTerminate
    );
    let _ = engine.supervisor.detach_and_sign_out(&acc_id);
    host_thread.join().unwrap();
}

#[test]
fn p0_2_active_update_job_blocks_prelaunch_gate_and_prevents_check_timeout_launch() {
    let dir = TestDir::new("b5-p0-2-update-gate");
    let mut engine = new_seeded_for_test(&dir);
    let (ffxi_dir, pol_dir) = make_retail_dirs(&dir, "p02");
    let inst_id = engine.config.installations[0].id.clone();
    engine.config.installations[0].ffxi_dir = ffxi_dir.to_string_lossy().into_owned();
    engine.config.installations[0].pol_dir = pol_dir.to_string_lossy().into_owned();
    engine.config.installations[0].patch_locked = false;
    engine
        .install_update_status
        .insert(inst_id.clone(), InstallUpdateStatus::Checking);
    engine.update_job = Some(UpdateJobProgress {
        install_id: inst_id.clone(),
        install_name: "PlayOnline US".into(),
        active: true,
        is_verify: false,
        step: "Patching…".into(),
        ..Default::default()
    });

    assert_eq!(
        engine.prelaunch_update_gate(&engine.config.installations[0]),
        super::types::PrelaunchUpdateGate::NeedsUpdate
    );
    engine.request_launch_indices(vec![0]);
    assert_eq!(engine.pending_launch_after_update.get(&inst_id), Some(&vec![0]));
    assert!(!engine.pending_launch_after_check.contains_key(&inst_id));

    engine.pending_launch_after_check.insert(
        inst_id.clone(),
        (vec![1], Instant::now() - Duration::from_secs(10)),
    );
    engine.poll_events();
    assert!(engine.pending_launch_after_check.contains_key(&inst_id));
    assert!(!engine.supervisor.has_host(&engine.config.accounts[1].id));
}

#[test]
fn p1_8_external_bootloader_rejected_with_actionable_error() {
    let dir = TestDir::new("b5-p1-8-extboot");
    let mut engine = new_seeded_for_test(&dir);
    let acc_id = engine.config.accounts[0].id.clone();
    engine.config.accounts[0].target = ServerTarget::ExternalBootloader {
        name: "LegacyPriv".into(),
        exe_path: r"C:\Games\xiloader.exe".into(),
        args: vec!["--server".into(), "example.org".into()],
    };

    engine.launch_index(0);
    assert_eq!(engine.sessions[&acc_id].lamp, AccountLamp::Error);
    assert_eq!(engine.sessions[&acc_id].status_text, "Switch to LandSandBoat");
    assert!(!engine.supervisor.has_host(&acc_id));
    assert!(engine.logs.snapshot().iter().any(|e| e.message.contains("LandSandBoat")));
}

#[test]
fn p1_9_hook_manager_done_resets_updating_status_and_drains_queued_launch() {
    let dir = TestDir::new("b5-p1-9-hook-drain");
    let mut engine = new_seeded_for_test(&dir);
    let (ffxi_dir, pol_dir) = make_retail_dirs(&dir, "p19");
    let inst_id = engine.config.installations[0].id.clone();
    engine.config.installations[0].ffxi_dir = ffxi_dir.to_string_lossy().into_owned();
    engine.config.installations[0].pol_dir = pol_dir.to_string_lossy().into_owned();
    engine
        .install_update_status
        .insert(inst_id.clone(), InstallUpdateStatus::Checking);
    engine.config.accounts[0].hook = HookLayer::Windower4;
    let acc_id = engine.config.accounts[0].id.clone();

    engine.hook_mgr.busy_item = Some((HookManagerTool::Windower4, HookItemKind::Addon, "test".into()));
    engine.request_launch_indices(vec![0]);
    assert_eq!(engine.pending_hook_update_launches, vec![0]);
    assert!(engine.sessions[&acc_id].status_text.starts_with("Updating"));

    engine
        .hook_mgr
        .tx
        .send(super::hook_manager_ops::HookManagerWorkerMsg::WindowerInstallDone {
            kind: HookItemKind::Addon,
            name: "test".into(),
            result: Ok(Some("Kept local files in addons/libs/packets.lua.".into())),
        })
        .unwrap();
    engine.poll_events();

    assert!(engine.logs.snapshot().iter().any(|e| e.message.contains("Kept local files in addons/libs/packets.lua.")));
    assert!(engine.hook_mgr.status_notice.as_ref().is_some_and(|(ok, msg)| *ok && msg.contains("addons/libs")));
    assert!(engine.pending_hook_update_launches.is_empty());
    assert_eq!(
        engine
            .pending_launch_after_check
            .get(&inst_id)
            .map(|(q, _)| q.as_slice()),
        Some(&[0][..])
    );
}

#[test]
fn p1_10_verify_completion_routes_through_request_launch_indices_instead_of_direct_launch() {
    let dir = TestDir::new("b5-p1-10-verify");
    let mut engine = new_seeded_for_test(&dir);
    let (ffxi_dir, pol_dir) = make_retail_dirs(&dir, "p110");
    let inst_id = engine.config.installations[0].id.clone();
    let acc_id = engine.config.accounts[0].id.clone();
    engine.config.installations[0].ffxi_dir = ffxi_dir.to_string_lossy().into_owned();
    engine.config.installations[0].pol_dir = pol_dir.to_string_lossy().into_owned();
    engine
        .install_update_status
        .insert(inst_id.clone(), InstallUpdateStatus::Checking);

    engine.update_job = Some(UpdateJobProgress {
        install_id: inst_id.clone(),
        install_name: "PlayOnline US".into(),
        active: true,
        is_verify: true,
        step: "Verifying…".into(),
        ..Default::default()
    });
    engine.request_launch_indices(vec![0]);
    assert_eq!(engine.pending_launch_after_update.get(&inst_id), Some(&vec![0]));

    engine
        .update_tx
        .send(UpdateJobProgress {
            install_id: inst_id.clone(),
            install_name: "PlayOnline US".into(),
            active: false,
            is_verify: true,
            step: "Verification complete".into(),
            percent: 100,
            succeeded: true,
            ..Default::default()
        })
        .unwrap();
    engine.poll_events();
    assert!(!engine.supervisor.has_host(&acc_id));
    assert_eq!(
        engine
            .pending_launch_after_check
            .get(&inst_id)
            .map(|(q, _)| q.as_slice()),
        Some(&[0][..])
    );

    engine.pending_launch_after_check.clear();
    engine.sessions.get_mut(&acc_id).unwrap().reset_to_ready();
    engine.install_update_status.insert(
        inst_id.clone(),
        InstallUpdateStatus::UpdateAvailable {
            pol_local: Some("old".into()),
            pol_server: "new".into(),
            pol_needs_update: true,
            ffxi_local: Some("old".into()),
            ffxi_server: "new".into(),
            ffxi_needs_update: true,
        },
    );
    engine.update_job = Some(UpdateJobProgress {
        install_id: inst_id.clone(),
        install_name: "PlayOnline US".into(),
        active: true,
        is_verify: true,
        step: "Verifying…".into(),
        ..Default::default()
    });
    engine.request_launch_indices(vec![0]);
    engine
        .update_tx
        .send(UpdateJobProgress {
            install_id: inst_id.clone(),
            install_name: "PlayOnline US".into(),
            active: false,
            is_verify: true,
            step: "Verification found missing files".into(),
            missing_count: 3,
            percent: 100,
            succeeded: false,
            ..Default::default()
        })
        .unwrap();
    engine.poll_events();
    assert_eq!(engine.sessions[&acc_id].lamp, AccountLamp::Ready);
    assert!(engine
        .install_update_status
        .get(&inst_id)
        .is_some_and(InstallUpdateStatus::needs_update));
}

#[test]
fn p1_11_identity_and_credential_changes_sign_out_idle_host_without_touching_live_game() {
    let dir = TestDir::new("b5-p1-11-signout-idle");
    let mut engine = new_seeded_for_test(&dir);
    let acc_id = engine.config.accounts[0].id.clone();

    let arm_signed_in = |engine: &mut Engine, tok: u8| {
        let pair = attach_mock_host(engine, &acc_id, tok, 1);
        let sess = engine.sessions.entry(acc_id.clone()).or_default();
        sess.signed_in = true;
        sess.lamp = AccountLamp::SignedIn;
        sess.status_text = "Signed in".into();
        pair
    };

    // 1. Editing `pol_id` signs out idle host.
    let (rx1, th1) = arm_signed_in(&mut engine, 0x71);
    engine.update_account_identity(
        0,
        "Main".into(),
        "WXYZ9999".into(),
        engine.config.accounts[0].install_id.clone(),
        engine.config.accounts[0].target.clone(),
    );
    assert_eq!(rx1.recv_timeout(Duration::from_secs(2)).unwrap(), HostCommand::SignOut);
    assert!(!engine.sessions[&acc_id].signed_in);
    let _ = engine.supervisor.detach_and_sign_out(&acc_id);
    th1.join().unwrap();

    // 2. Clearing credentials signs out idle host.
    let (rx2, th2) = arm_signed_in(&mut engine, 0x72);
    engine.dispatch(EngineAction::ClearAccountCredentials(0));
    assert_eq!(rx2.recv_timeout(Duration::from_secs(2)).unwrap(), HostCommand::SignOut);
    assert!(!engine.sessions[&acc_id].signed_in);
    let _ = engine.supervisor.detach_and_sign_out(&acc_id);
    th2.join().unwrap();

    // 3. Saving changed credentials signs out idle host.
    let (rx3, th3) = arm_signed_in(&mut engine, 0x73);
    engine.save_account_credentials(0, make_creds("new_se", "NewPass!", "NewPol!", None));
    assert_eq!(rx3.recv_timeout(Duration::from_secs(2)).unwrap(), HostCommand::SignOut);
    assert!(!engine.sessions[&acc_id].signed_in);
    let _ = engine.supervisor.detach_and_sign_out(&acc_id);
    th3.join().unwrap();

    // 4. Live in-game session is NEVER signed out when credentials are edited.
    let (rx4, th4) = attach_mock_host(&engine, &acc_id, 0x74, 1);
    {
        let sess = engine.sessions.entry(acc_id.clone()).or_default();
        sess.signed_in = false;
        sess.lamp = AccountLamp::Game;
        sess.status_text = "In game".into();
    }
    engine.save_account_credentials(0, make_creds("other_se", "Other!", "Other!", None));
    assert_eq!(engine.sessions[&acc_id].lamp, AccountLamp::Game);
    assert!(rx4.recv_timeout(Duration::from_millis(80)).is_err());
    let _ = engine.supervisor.detach_and_sign_out(&acc_id);
    let _ = rx4.recv_timeout(Duration::from_secs(2));
    th4.join().unwrap();
}

#[test]
fn p1_18_deduplicates_colliding_installation_ids_across_startup_and_merge() {
    let mut installs = vec![
        make_install("retail-us", "First", "/a"),
        make_install("retail-us", "Second", "/b"),
        make_install("retail-us-2", "Third", "/c"),
    ];
    assert!(super::import_merge::deduplicate_installation_ids(&mut installs));
    assert_eq!(installs[0].id, "retail-us");
    assert_eq!(installs[1].id, "retail-us-3");
    assert_eq!(installs[2].id, "retail-us-2");
    assert_eq!(unique_install_id("retail-us", &installs), "retail-us-4");
}

#[test]
fn p2_ah_clear_github_batch_policy_eco_cycle_and_windower_profile_rename() {
    let dir = TestDir::new("b5-p2-ah-gh-profile");
    let mut engine = new_seeded_for_test(&dir);

    // 1. EcoMode::next_cycle cycles Full -> Eco -> ZeroGpu -> Ghost -> Full.
    assert_eq!(EcoMode::Full.next_cycle(), EcoMode::default_eco());
    assert_eq!(EcoMode::default_eco().next_cycle(), EcoMode::default_zero_gpu());
    assert_eq!(EcoMode::default_zero_gpu().next_cycle(), EcoMode::default_ghost());
    assert_eq!(EcoMode::default_ghost().next_cycle(), EcoMode::Full);

    // 2. SetAhServer & CycleAhServer clear stale market_search and invalidate in-flight gen.
    engine.config.settings.ah_server = "Asura".into();
    let old_gen = engine.market_search_gen;
    engine.market_searching = true;
    engine.market_search = Some(Ok(MarketSearchResult {
        query: "Behemoth Hide".into(),
        world_id: 28,
        stack: false,
        items: Vec::new(),
        truncated: false,
    }));
    engine.dispatch(EngineAction::SetAhServer("Bahamut".into()));
    assert_eq!(engine.config.settings.ah_server, "Bahamut");
    assert!(engine.market_search.is_none());
    assert!(!engine.market_searching);
    assert_ne!(engine.market_search_gen, old_gen);
    engine.market_tx.send((old_gen, Err("stale".into()))).unwrap();
    engine.poll_events();
    assert!(engine.market_search.is_none());
    engine.market_search = Some(Err("old".into()));
    engine.dispatch(EngineAction::CycleAhServer);
    assert!(engine.market_search.is_none());

    // 3. Pure Lua GitHub batch updates allowed while Windower host active; github_batch_busy exposed.
    let wdir = dir.join("Windower4");
    std::fs::create_dir_all(wdir.join("addons/myaddon")).unwrap();
    std::fs::write(wdir.join("Hook.dll"), b"MZ").unwrap();
    std::fs::write(wdir.join("addons/myaddon/myaddon.lua"), b"-- v1\n").unwrap();
    engine.config.settings.windower_path =
        Some(wdir.join("Hook.dll").to_string_lossy().into_owned());
    let acc_id = engine.config.accounts[0].id.clone();
    engine.config.accounts[0].hook = HookLayer::Windower4;
    engine.sessions.entry(acc_id).or_default().lamp = AccountLamp::Game;

    let plugin_item = TrackedGithubItem {
        owner: "example".into(),
        repo: "myplugin".into(),
        branch: "main".into(),
        subpath: String::new(),
        tool: HookManagerTool::Windower4,
        kind: HookItemKind::Plugin,
        name: "myplugin".into(),
        installed_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        latest_remote_sha: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into()),
        installed_content_hash: String::new(),
        approved_capabilities: Vec::new(),
        pending_capability_review: Vec::new(),
        last_checked_unix: 0,
    };
    let addon_item = TrackedGithubItem {
        kind: HookItemKind::Addon,
        name: "myaddon".into(),
        repo: "myaddon".into(),
        ..plugin_item.clone()
    };
    engine.hook_mgr.tracked_github.push(plugin_item.clone());
    engine
        .hook_mgr
        .cached
        .windower_items
        .push(make_hook_item(HookItemKind::Plugin, "myplugin"));
    engine
        .hook_mgr
        .cached
        .windower_items
        .push(make_hook_item(HookItemKind::Addon, "myaddon"));
    assert!(!engine.can_batch_update_github_item(&plugin_item));
    assert!(engine.can_batch_update_github_item(&addon_item));
    engine.update_all_github_addons_action(true);
    assert!(!engine.hook_mgr.github_batch_busy);

    // Must-Fix #5: `github_batch_busy` propagates into `HookManagerInventory` snapshot.
    engine.hook_mgr.github_batch_busy = true;
    engine.hook_mgr.sync_transient_flags();
    assert!(engine.snapshot().hook_manager.github_batch_busy);
    engine.hook_mgr.github_batch_busy = false;
    engine.hook_mgr.sync_transient_flags();
    assert!(!engine.snapshot().hook_manager.github_batch_busy);

    // 4. `SaveWindowerProfile { rename_from }` renames in place, preserves non-summary tags,
    // refreshes `cached_windower_profile_displays`, and rebinds accounts.
    let old_prof = WindowerProfileSummary {
        name: "MainProfile".into(),
        ..Default::default()
    };
    engine.dispatch(EngineAction::SaveWindowerProfile {
        profile: old_prof,
        rename_from: None,
    });
    crate::hook_manager::sync_windower_profile_display(&wdir, "MainProfile", 2560, 1440, 3)
        .unwrap();
    engine.config.accounts[0].windower_profile = Some("MainProfile".into());
    engine.dispatch(EngineAction::SaveWindowerProfile {
        profile: WindowerProfileSummary {
            name: "RenamedProfile".into(),
            ui_scale: 1.5,
            ..Default::default()
        },
        rename_from: Some("MainProfile".into()),
    });
    assert_eq!(
        engine.config.accounts[0].windower_profile.as_deref(),
        Some("RenamedProfile")
    );
    let xml = std::fs::read_to_string(wdir.join("settings.xml")).unwrap();
    assert!(xml.contains("name=\"RenamedProfile\""));
    assert!(!xml.contains("name=\"MainProfile\""));
    assert!(xml.contains("<width>2560</width>"));
    assert!(xml.contains("<height>1440</height>"));
    assert!(engine
        .cached_windower_profile_displays
        .iter()
        .any(|d| d.name == "RenamedProfile" && d.width == Some(2560) && d.height == Some(1440)));
    assert!(!engine
        .cached_windower_profile_displays
        .iter()
        .any(|d| d.name == "MainProfile"));
    assert!(engine
        .snapshot()
        .hook_manager
        .status_notice
        .is_some_and(|(ok, msg)| ok && msg.contains("Saved Windower profile 'RenamedProfile'")));

    // Deleting the profile also clears it from `cached_windower_profile_displays`.
    engine.dispatch(EngineAction::DeleteWindowerProfile {
        name: "RenamedProfile".into(),
    });
    assert!(!engine
        .cached_windower_profile_displays
        .iter()
        .any(|d| d.name == "RenamedProfile"));
}

#[test]
fn xiris_fps_sync_skips_non_xiris_installations() {
    let dir = TestDir::new("e2e-xiris-sync-guard");
    let mut engine = new_seeded_for_test(&dir);

    let xi_dir = crate::graphics::xiris_dir(&dir);
    std::fs::create_dir_all(&xi_dir).unwrap();
    std::fs::write(xi_dir.join("d3d8.dll"), b"MZ-XIRIS").unwrap();
    std::fs::write(xi_dir.join("xiris-helper.exe"), b"MZ-HELPER").unwrap();
    let ini_path = xi_dir.join("xiris.ini");
    std::fs::write(&ini_path, "[native]\nfps_limit = 60\nfps_background = 30\n").unwrap();
    engine.refresh_fs_probe_cache();

    // All seeded installs use DxvkD3d8: Eco / EcoPolicy changes must NOT touch xiris.ini or log.
    for inst in &mut engine.config.installations {
        inst.wrapper = GraphicsWrapper::DxvkD3d8;
    }
    engine.dispatch(EngineAction::SetAccountEco {
        idx: 0,
        mode: EcoMode::EcoFps { target_fps: 15 },
    });
    engine.dispatch(EngineAction::SetEcoPolicy(crystal_ipc::EcoPolicy {
        foreground_fps_cap: Some(72),
        ..Default::default()
    }));
    engine.dispatch(EngineAction::ApplyEcoToAll(EcoMode::ZeroGpu {
        target_fps: 12,
    }));
    let ini_untouched = std::fs::read_to_string(&ini_path).unwrap();
    assert!(ini_untouched.contains("fps_limit = 60"));
    assert!(ini_untouched.contains("fps_background = 30"));
    assert!(
        !engine
            .logs
            .snapshot()
            .iter()
            .any(|e| e.message.contains("Synced XIris native")),
        "non-XIris Eco actions must not touch xiris.ini or spam XIris sync logs"
    );

    // Switch ONLY installation 1 (`lsb-private`) to XIris: per-box Eco mode must NEVER clobber
    // shared `fps_background` in `xiris.ini` (Eco / 0-GPU / Ghost run independently per box),
    // while explicit global `foreground_fps_cap` syncs `fps_limit` into `xiris.ini`.
    engine.config.installations[1].wrapper = GraphicsWrapper::XIris;
    engine.dispatch(EngineAction::SetAccountEco {
        idx: 2,
        mode: EcoMode::EcoFps { target_fps: 20 },
    });
    let after_eco = std::fs::read_to_string(&ini_path).unwrap();
    assert!(
        after_eco.contains("fps_limit = 60") && after_eco.contains("fps_background = 30"),
        "per-box Eco mode must not clobber shared xiris.ini, got:\n{after_eco}"
    );

    engine.dispatch(EngineAction::SetEcoPolicy(crystal_ipc::EcoPolicy {
        foreground_fps_cap: Some(72),
        ..Default::default()
    }));
    let ini_synced = std::fs::read_to_string(&ini_path).unwrap();
    assert!(
        ini_synced.contains("fps_limit = 72") && ini_synced.contains("fps_background = 30"),
        "expected XIris foreground FPS cap to sync fps_limit without clobbering fps_background, got:\n{ini_synced}"
    );
}

#[test]
fn cold_prefix_defers_sibling_launch_until_anchor_connects_or_cancels() {
    let dir = TestDir::new("e2e-cold-prefix-anchor");
    let mut engine = new_seeded_for_test(&dir);
    let prefix_dir = dir.join("wine-prefix");
    std::fs::create_dir_all(&prefix_dir).unwrap();
    let inst_id = engine.config.installations[0].id.clone();
    engine.config.installations[0].wine_prefix = Some(prefix_dir.to_string_lossy().into_owned());
    engine.config.installations[0].wrapper = GraphicsWrapper::DxvkD3d8;
    engine.config.accounts[0].install_id = inst_id.clone();
    engine.config.accounts[1].install_id = inst_id.clone();
    let inst = engine.config.installations[0].clone();

    // Hold a live connecting anchor for account 0 (handshake completed, `HostEvent::Hello` not
    // sent yet, so `connected == false` inside `supervisor.hosts`).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let token = [0x42u8; 32];
    let token_hex = crystal_ipc::encode_token_hex(&token);
    let (send_hello_tx, send_hello_rx) = mpsc::channel::<bool>();
    let srv = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        crystal_ipc::accept_server_handshake(&mut stream, &token).unwrap();
        if send_hello_rx.recv().unwrap_or(false) {
            let _ = crystal_ipc::write_frame(
                &mut stream,
                &crystal_ipc::HostEvent::Hello {
                    supports_friend_roster: true,
                    supports_eco_policy: true,
                    pid: 4242,
                    wine_version: Some("10.0".into()),
                    reattach_port: None,
                    reattach_token: None,
                    start_time: 1,
                },
            );
            let _ = send_hello_rx.recv();
        }
    });

    engine
        .supervisor
        .reattach(ReattachTarget {
            account_id: engine.config.accounts[0].id.clone(),
            display_name: "Main",
            reattach_port: port,
            token_hex: &token_hex,
            expected_pid: 0,
            expected_start_time: 0,
            install: Some(&inst),
            bootstrapped_with_ashita: false,
            host_wrapper: inst.wrapper,
        })
        .unwrap();

    let now = Instant::now();
    #[cfg(target_os = "windows")]
    {
        assert!(!engine.should_wait_for_cold_prefix_anchor(
            &engine.config.accounts[1].id,
            &inst,
            None,
            now
        ));
        let _ = send_hello_tx.send(false);
    }
    #[cfg(not(target_os = "windows"))]
    {
        assert!(engine.supervisor.has_connecting_host_in_prefix(&inst));
        assert!(engine.should_wait_for_cold_prefix_anchor(
            &engine.config.accounts[1].id,
            &inst,
            None,
            now
        ));
        assert!(!engine.should_wait_for_cold_prefix_anchor(
            &engine.config.accounts[1].id,
            &inst,
            Some(now - Engine::COLD_PREFIX_ANCHOR_WAIT_CAP),
            now
        ));

        // Launching sibling account 1 while account 0 is still booting defers cleanly without error.
        engine.launch_index(1);
        let acc1_id = engine.config.accounts[1].id.clone();
        assert_eq!(engine.pending_cold_launches.len(), 1);
        assert_eq!(engine.pending_cold_launches[0].account_id, acc1_id);
        assert_eq!(engine.sessions[&acc1_id].lamp, AccountLamp::Working);
        assert_eq!(engine.sessions[&acc1_id].status_text, "Starting");

        // ShutdownOne cancels the deferred cold launch cleanly back to Ready.
        engine.dispatch(EngineAction::ShutdownOne(1));
        assert!(engine.pending_cold_launches.is_empty());
        assert_eq!(engine.sessions[&acc1_id].lamp, AccountLamp::Ready);

        // If the anchor wait cap expires while the anchor is STILL connecting, `poll_events`
        // must launch without re-deferring or stranding `acc1` in `Working`.
        engine.launch_index(1);
        assert_eq!(engine.pending_cold_launches.len(), 1);
        engine.pending_cold_launches[0].waiting_since =
            Instant::now() - Engine::COLD_PREFIX_ANCHOR_WAIT_CAP - Duration::from_secs(1);
        let _ = engine.poll_events();
        assert!(engine.pending_cold_launches.is_empty());
        assert_ne!(
            engine.sessions[&acc1_id].lamp,
            AccountLamp::Working,
            "timed-out deferred launch must never strand in Working without a queue entry"
        );
        engine.sessions.get_mut(&acc1_id).unwrap().reset_to_ready();

        // Re-defer, then deliver `Hello` from the anchor: waiting ends immediately on poll.
        engine.launch_index(1);
        assert_eq!(engine.pending_cold_launches.len(), 1);
        let _ = send_hello_tx.send(true);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !engine.supervisor.has_connected_anchor_in_prefix(&inst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(engine.supervisor.has_connected_anchor_in_prefix(&inst));
        assert!(!engine.should_wait_for_cold_prefix_anchor(&acc1_id, &inst, None, Instant::now()));
        let _ = engine.poll_events();
        assert!(engine.pending_cold_launches.is_empty());
        let _ = send_hello_tx.send(false);
    }

    let _ = engine.supervisor.detach_and_sign_out(&engine.config.accounts[0].id);
    let _ = srv.join();
}

#[test]
fn multiple_windower_folders_route_hooks_profiles_diagnostics_sync_and_removal() {
    let dir = TestDir::new("multi-windower-folders");
    let mut engine = new_seeded_for_test(&dir);

    let dir_4k = dir.join("Windower-4K");
    let dir_1080 = dir.join("Windower-1080p");
    std::fs::create_dir_all(&dir_4k).unwrap();
    std::fs::create_dir_all(&dir_1080).unwrap();
    let hook_4k = dir_4k.join("Hook.dll");
    let hook_1080 = dir_1080.join("Hook.dll");
    std::fs::write(&hook_4k, b"MZ-4K").unwrap();
    std::fs::write(&hook_1080, b"MZ-1080").unwrap();
    std::fs::write(
        dir_4k.join("settings.xml"),
        r#"<?xml version="1.0" encoding="utf-8"?>
<settings>
  <profile name="">
    <width>3840</width>
    <height>2160</height>
    <windowmode>Borderless</windowmode>
  </profile>
  <profile name="Main4K">
    <width>3840</width>
    <height>2160</height>
    <windowmode>Borderless</windowmode>
  </profile>
</settings>"#,
    )
    .unwrap();
    std::fs::write(
        dir_1080.join("settings.xml"),
        r#"<?xml version="1.0" encoding="utf-8"?>
<settings>
  <profile name="">
    <width>1920</width>
    <height>1080</height>
    <windowmode>Windowed</windowmode>
  </profile>
  <profile name="Alt1080p">
    <width>1920</width>
    <height>1080</height>
    <windowmode>Windowed</windowmode>
  </profile>
</settings>"#,
    )
    .unwrap();

    // Global default Windower is the 4K folder; add & assign 1080p folder to account 1.
    engine.dispatch(EngineAction::SetWindowerPath(Some(
        dir_4k.to_string_lossy().into_owned(),
    )));
    engine.dispatch(EngineAction::AddWindowerPath {
        path: dir_1080.to_string_lossy().into_owned(),
        assign_to_account: Some(1),
    });
    assert_eq!(
        engine.config.settings.windower_paths,
        vec![hook_1080.to_string_lossy().into_owned()]
    );
    // Duplicate add does not duplicate the saved list.
    engine.dispatch(EngineAction::AddWindowerPath {
        path: dir_1080.to_string_lossy().into_owned(),
        assign_to_account: None,
    });
    assert_eq!(engine.config.settings.windower_paths.len(), 1);

    // 1. Launch specs route each account to its own Windower Hook.dll.
    let (_, _, spec0) = engine.build_launch_spec(0, true, true).unwrap();
    let (_, _, spec1) = engine.build_launch_spec(1, true, true).unwrap();
    assert_eq!(
        spec0.hook_dll_path.as_deref(),
        Some(hook_4k.to_string_lossy().as_ref())
    );
    assert_eq!(
        spec1.hook_dll_path.as_deref(),
        Some(hook_1080.to_string_lossy().as_ref())
    );

    // 2. Per-account profile lists & override diagnostics reflect each account's own folder.
    engine.dispatch(EngineAction::SetAccountResolution {
        idx: 0,
        width: 1280,
        height: 720,
    });
    engine.dispatch(EngineAction::SetAccountResolution {
        idx: 1,
        width: 1280,
        height: 720,
    });
    let snap = engine.snapshot();
    assert_eq!(snap.accounts[0].windower_profiles, vec!["Main4K".to_string()]);
    assert_eq!(snap.accounts[1].windower_profiles, vec!["Alt1080p".to_string()]);
    assert_eq!(
        snap.accounts[0].overrides.windower_overrides_res,
        Some((3840, 2160, "Default".into()))
    );
    assert_eq!(
        snap.accounts[1].overrides.windower_overrides_res,
        Some((1920, 1080, "Default".into()))
    );

    // 3. SyncCrystalDisplayToWindowerProfile writes ONLY into account 1's 1080p folder, not 4K.
    engine.dispatch(EngineAction::SyncCrystalDisplayToWindowerProfile { account_idx: 1 });
    let xml_4k = std::fs::read_to_string(dir_4k.join("settings.xml")).unwrap();
    let xml_1080 = std::fs::read_to_string(dir_1080.join("settings.xml")).unwrap();
    assert!(xml_4k.contains("<width>3840</width>"), "4K folder must stay untouched");
    assert!(xml_1080.contains("<width>1280</width>"), "1080p folder must receive account 1 sync");

    // 4. Renaming or deleting a Windower profile in the global default folder must NOT mutate
    // accounts bound to a separate custom Windower folder with the same profile name.
    engine.dispatch(EngineAction::SetAccountWindowerProfile {
        idx: 0,
        profile: Some("Main4K".into()),
    });
    engine.dispatch(EngineAction::SetAccountWindowerProfile {
        idx: 1,
        profile: Some("Main4K".into()),
    });
    engine.dispatch(EngineAction::DeleteWindowerProfile {
        name: "Main4K".into(),
    });
    assert!(
        engine.config.accounts[0].windower_profile.is_none(),
        "account on default Windower folder should have deleted profile cleared"
    );
    assert_eq!(
        engine.config.accounts[1].windower_profile.as_deref(),
        Some("Main4K"),
        "account on custom Windower folder must not be mutated by default-folder profile delete"
    );

    // 5. Privacy mode scrubs extra Windower folder paths and extra-folder profile names.
    engine.logs.info(
        "test",
        format!(
            "Using {} profile Alt1080p",
            hook_1080.to_string_lossy()
        ),
    );
    engine.dispatch(EngineAction::TogglePrivacy);
    let priv_snap = engine.snapshot();
    assert!(
        !priv_snap
            .logs
            .iter()
            .any(|e| e.target == "test" && e.message.contains("Alt1080p")),
        "extra-folder profile names must be scrubbed in privacy mode"
    );
    engine.dispatch(EngineAction::TogglePrivacy);

    // 6. Missing/deleted custom Windower folder must NOT overwrite default settings.xml and
    // must report windower_hook_available = false for that account only.
    std::fs::remove_dir_all(&dir_1080).unwrap();
    engine.refresh_hook_profiles();
    engine.refresh_fs_probe_cache();
    let missing_snap = engine.snapshot();
    assert!(missing_snap.windower_detected, "default 4K folder is still present");
    assert!(missing_snap.accounts[0].windower_hook_available);
    assert!(
        !missing_snap.accounts[1].windower_hook_available,
        "deleted custom folder must report windower_hook_available=false"
    );
    assert!(
        missing_snap.accounts[1].overrides.windower_overrides_res.is_none(),
        "deleted custom folder must not show false default-folder conflict badges"
    );
    engine.dispatch(EngineAction::SetAccountResolution {
        idx: 1,
        width: 800,
        height: 600,
    });
    engine.dispatch(EngineAction::SyncCrystalDisplayToWindowerProfile { account_idx: 1 });
    let xml_4k_after = std::fs::read_to_string(dir_4k.join("settings.xml")).unwrap();
    assert!(
        xml_4k_after.contains("<width>3840</width>"),
        "Sync to missing custom folder must NEVER overwrite global default settings.xml"
    );

    // 7. Removing the saved 1080p path resets account 1 back to default (4K) cleanly.
    engine.dispatch(EngineAction::RemoveWindowerPath(0));
    assert!(engine.config.settings.windower_paths.is_empty());
    assert!(engine.config.accounts[1].windower_path.is_none());
    let (_, _, fallback_spec) = engine.build_launch_spec(1, true, true).unwrap();
    assert_eq!(
        fallback_spec.hook_dll_path.as_deref(),
        Some(hook_4k.to_string_lossy().as_ref())
    );

    // 8. Having ONLY an extra Windower path (no global default) must NOT set global windower_detected.
    engine.discovered.windower_hook_dll = None;
    engine.config.settings.windower_path = None;
    std::fs::create_dir_all(&dir_1080).unwrap();
    std::fs::write(&hook_1080, b"MZ-1080").unwrap();
    engine.dispatch(EngineAction::AddWindowerPath {
        path: dir_1080.to_string_lossy().into_owned(),
        assign_to_account: Some(1),
    });
    let no_default_snap = engine.snapshot();
    assert!(
        !no_default_snap.windower_detected,
        "extra windower_paths alone must not pretend a global default Windower is installed"
    );
    assert!(!no_default_snap.accounts[0].windower_hook_available);
    assert!(no_default_snap.accounts[1].windower_hook_available);
}

#[test]
fn attached_windower_path_mismatch_forces_restart_on_folder_switch_and_missing_to_present() {
    let dir = TestDir::new("windower-path-mismatch");
    let mut engine = new_seeded_for_test(&dir);
    let w_a = dir.join("win-a");
    let w_b = dir.join("win-b");
    std::fs::create_dir_all(&w_a).unwrap();
    std::fs::create_dir_all(&w_b).unwrap();
    let hook_a = w_a.join("Hook.dll");
    let hook_b = w_b.join("Hook.dll");
    std::fs::write(&hook_a, b"MZ-A").unwrap();
    std::fs::write(&hook_b, b"MZ-B").unwrap();

    engine.dispatch(EngineAction::SetWindowerPath(Some(
        w_a.to_string_lossy().into_owned(),
    )));
    engine.dispatch(EngineAction::AddWindowerPath {
        path: w_b.to_string_lossy().into_owned(),
        assign_to_account: Some(0),
    });

    let desired = engine
        .effective_windower_hook_for(&engine.config.accounts[0])
        .map(|p| p.to_string_lossy().into_owned());
    assert_eq!(desired.as_deref(), Some(hook_b.to_string_lossy().as_ref()));

    // Same folder -> no mismatch; switched folder -> mismatch; None -> Some -> mismatch.
    use crate::engine::launch::windower_hook_path_changed;
    assert!(!windower_hook_path_changed(
        Some(&hook_b.to_string_lossy()),
        desired.as_deref(),
    ));
    assert!(windower_hook_path_changed(
        Some(&hook_a.to_string_lossy()),
        desired.as_deref(),
    ));
    assert!(windower_hook_path_changed(None, desired.as_deref()));
    assert!(windower_hook_path_changed(Some(&hook_b.to_string_lossy()), None));
    assert!(!windower_hook_path_changed(None, None));
}

#[test]
fn missing_windower_folder_never_reads_or_writes_its_parent() {
    let dir = TestDir::new("nested-profile");
    let mut engine = new_seeded_for_test(&dir);
    let parent = dir.join("Unrelated");
    let default = dir.join("Global");
    let original = r#"<settings><profile name="Old"><width>1600</width><height>900</height></profile></settings>"#;
    for folder in [&parent, &default] {
        std::fs::create_dir(folder).unwrap();
        std::fs::write(folder.join("Hook.dll"), b"inert").unwrap();
        std::fs::write(folder.join("Windower.exe"), b"inert").unwrap();
        std::fs::write(folder.join("settings.xml"), original).unwrap();
    }
    let missing = parent.join("Unplugged").to_string_lossy().into_owned();
    engine.config.settings.windower_path = Some(default.to_string_lossy().into_owned());
    engine.config.accounts[0].windower_path = Some(missing.clone());
    engine.config.accounts[0].windower_profile = Some("Old".into());
    engine.dispatch(EngineAction::SetAccountResolution {
        idx: 0,
        width: 1280,
        height: 720,
    });
    engine.refresh_hook_profiles();
    engine.refresh_fs_probe_cache();
    let (_, _, spec) = engine.build_launch_spec(0, true, true).unwrap();
    engine.dispatch(EngineAction::SyncCrystalDisplayToWindowerProfile { account_idx: 0 });
    for folder in [&parent, &default] {
        assert_eq!(
            std::fs::read_to_string(folder.join("settings.xml")).unwrap(),
            original
        );
    }
    let snap = engine.snapshot();
    assert!(!snap.accounts[0].windower_hook_available);
    assert!(snap.accounts[0].windower_profiles.is_empty());
    assert_eq!(
        spec.hook_dll_path.as_deref(),
        default.join("Hook.dll").to_str()
    );
    assert!(!engine.resolved_hook_dirs().contains(&parent));

    engine.config.settings.windower_path = Some(missing);
    engine.discovered.windower_hook_dll = None;
    assert!(engine.resolved_hook_dir(HookLayer::Windower4).is_none());
    assert_ne!(
        engine.find_windower_exe(),
        Some(parent.join("Windower.exe"))
    );
}

#[test]
fn windower_folder_stops_at_empty_child_and_accepts_legacy_exe() {
    use super::super::launch_ops::resolve_hook_dll_path;

    let dir = TestDir::new("empty-profile");
    let child = dir.join("Child");
    std::fs::create_dir(&child).unwrap();
    let dll = dir.join("Hook.dll");
    std::fs::write(&dll, b"inert").unwrap();
    assert!(resolve_hook_dll_path(child.to_str(), "Hook.dll").is_none());
    assert!(resolve_hook_dll_path(dir.join("Wrong.exe").to_str(), "Hook.dll").is_none());
    let exe = dir.join("WINDOWER.EXE");
    std::fs::write(&exe, b"inert").unwrap();
    for path in [&dll, &exe] {
        assert_eq!(
            resolve_hook_dll_path(path.to_str(), "Hook.dll").as_ref(),
            Some(&dll)
        );
    }
    let ashita = dir.join("Ashita.dll");
    std::fs::write(&ashita, b"inert").unwrap();
    let cli = dir.join("Ashita-cli.exe");
    std::fs::write(&cli, b"inert").unwrap();
    assert_eq!(
        resolve_hook_dll_path(cli.to_str(), "Ashita.dll"),
        Some(ashita)
    );
    assert!(resolve_hook_dll_path(child.to_str(), "Ashita.dll").is_none());
}
