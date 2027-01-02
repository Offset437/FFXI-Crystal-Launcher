use super::*;

fn queue_synthetic_recovery(engine: &mut Engine, idx: usize) -> String {
    use crate::hook_manager::{HookItemKind, HookManagerTool};
    // This in-memory gate catches any stale launch without starting a game.
    engine.hook_mgr.busy_item = Some((
        HookManagerTool::Windower4,
        HookItemKind::Addon,
        "Test".into(),
    ));
    engine.config.settings.auto_relaunch_crashes = true;
    engine.config.accounts[idx].hook = HookLayer::Windower4;
    let id = engine.config.accounts[idx].id.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    engine.evt_rx = rx;
    tx.send(SessionEvent {
        account_id: id.clone(),
        event: HostEvent::Stage(RuntimeStage::Exited { code: 1 }),
    })
    .unwrap();
    engine.poll_host_events(false);
    assert!(engine.pending_crash_relaunches.contains_key(&id));
    id
}

#[test]
fn close_games_and_quit_cancels_the_other_profiles_crash_timer() {
    let dir = TestDir::new("quit-during-recovery");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.settings.close_games_instantly = false;
    let retry = queue_synthetic_recovery(&mut engine, 1);
    let trap = engine.hook_mgr.busy_item.take();
    let game = engine.config.accounts[0].id.clone();
    let (rx, host) = super::b5_fixes::attach_mock_host(&engine, &game, 0x55, 1);
    let live = engine.sessions.entry(game.clone()).or_default();
    live.lamp = AccountLamp::Game;
    live.attached_hook = Some((HookLayer::Windower4, None));

    assert_eq!(engine.snapshot().shutdown_all.count, 1);
    assert_eq!(engine.begin_game_quit(), Some(vec![game]));
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        HostCommand::Shutdown
    );
    host.join().unwrap();
    // Catch any attempt to relaunch without opening a process.
    engine.hook_mgr.busy_item = trap;
    if let Some(due) = engine.pending_crash_relaunches.get_mut(&retry) {
        *due = Instant::now();
    }
    engine.poll_events();
    assert!(engine.sessions[&retry].auto_relaunch_times.is_empty());
    assert!(engine.pending_hook_update_launches.is_empty());
    assert!(engine
        .crashed
        .iter()
        .any(|c| c.account_id == retry && c.relaunch_in_secs.is_none()));
    assert!(engine.config.settings.auto_relaunch_crashes);
}

#[test]
fn recovery_waits_scope_credential_changes_to_the_active_login() {
    let dir = TestDir::new("change-login-relaunch");
    let mut engine = new_seeded_for_test(&dir);
    engine.vault.access_error = Some("Synthetic in-memory profile".into());
    let edit = |name: &str| EngineAction::SaveAccountCredentials {
        idx: 0,
        creds: make_creds(name, "", "", None),
    };
    engine.dispatch(edit("synthetic-first"));
    let id = queue_synthetic_recovery(&mut engine, 0);
    engine.dispatch(edit("synthetic-first"));
    assert!(engine.pending_crash_relaunches.contains_key(&id));
    engine.dispatch(edit("synthetic-updated"));
    assert!(!engine.pending_crash_relaunches.contains_key(&id));
    queue_synthetic_recovery(&mut engine, 0);
    engine.dispatch(EngineAction::ClearAccountCredentialsFor {
        idx: 0,
        private: true,
    });
    assert!(engine.pending_crash_relaunches.contains_key(&id));
    engine.dispatch(EngineAction::ClearAccountCredentials(0));
    assert!(!engine.pending_crash_relaunches.contains_key(&id));
    assert!(!dir.join("vault.bin").exists());
}

#[test]
fn recovery_waits_discard_private_session_edits_before_retry() {
    let dir = TestDir::new("discard-retry");
    let mut engine = new_seeded_for_test(&dir);
    engine.vault.access_error = Some("Synthetic in-memory profile".into());
    let mut creds = make_creds("", "", "", None);
    creds.lsb_username = "fixture".into();
    engine.dispatch(EngineAction::SaveAccountCredentials { idx: 2, creds });
    let id = queue_synthetic_recovery(&mut engine, 2);
    assert!(engine.vault.is_session_only(&id));
    engine.dispatch(EngineAction::DiscardLoginEdits {
        idx: 2,
        private: true,
    });
    assert!(!engine.pending_crash_relaunches.contains_key(&id));
    assert!(!dir.join("vault.bin").exists());
}

#[test]
fn recovery_waits_disabling_automatic_relaunch_prevents_another_attempt() {
    for reenable in [true, false] {
        let dir = TestDir::new("cancel-auto-relaunch");
        let mut engine = new_seeded_for_test(&dir);
        let id = queue_synthetic_recovery(&mut engine, 0);
        *engine.pending_crash_relaunches.get_mut(&id).unwrap() = Instant::now();
        engine.dispatch(EngineAction::ToggleAutoRelaunchCrashes);
        if reenable {
            engine.dispatch(EngineAction::ToggleAutoRelaunchCrashes);
        }
        assert_eq!(engine.config.settings.auto_relaunch_crashes, reenable);
        engine.poll_events();
        assert!(engine.pending_hook_update_launches.is_empty());
        assert!(engine.sessions[&id].auto_relaunch_times.is_empty());
        assert!(engine.pending_crash_relaunches.is_empty());
        assert_eq!(engine.crashed.len(), 1);
        assert_eq!(engine.crashed[0].relaunch_in_secs, None);
    }
}

#[test]
fn recovery_waits_manual_stop_cancels_scheduled_and_inflight_retries() {
    for launch in [false, true] {
        let dir = TestDir::new("manual-relaunch");
        let mut engine = new_seeded_for_test(&dir);
        let id = queue_synthetic_recovery(&mut engine, 0);
        if launch {
            engine.dispatch(EngineAction::LaunchOne(0));
            assert_eq!(engine.pending_hook_update_launches, [0]);
            assert!(!engine.pending_crash_relaunches.contains_key(&id));
        }
        engine.dispatch(EngineAction::ShutdownOne(0));
        assert!(engine.pending_hook_update_launches.is_empty());
        assert!(!engine.pending_crash_relaunches.contains_key(&id));
        assert_eq!(engine.sessions[&id].lamp, AccountLamp::Ready);
        assert!(engine.sessions[&id].auto_relaunch_times.is_empty());
    }
}

#[test]
fn recovery_waits_do_not_relaunch_an_edited_target_or_cancel_siblings() {
    let dir = TestDir::new("retarget-relaunch");
    let mut engine = new_seeded_for_test(&dir);
    let id = queue_synthetic_recovery(&mut engine, 0);
    let peer = queue_synthetic_recovery(&mut engine, 1);
    let original = engine.config.accounts[0].clone();
    let edit = |install_id| EngineAction::UpdateAccountIdentity {
        idx: 0,
        name: "Renamed".into(),
        pol_id: original.pol_id.clone(),
        install_id,
        target: original.target.clone(),
    };
    engine.dispatch(edit(original.install_id.clone()));
    assert_eq!(engine.pending_crash_relaunches.len(), 2);
    engine.dispatch(edit(engine.config.installations[1].id.clone()));
    assert!(!engine.pending_crash_relaunches.contains_key(&id));
    assert!(engine.pending_crash_relaunches.contains_key(&peer));
    assert!(
        engine
            .crashed
            .iter()
            .find(|c| c.account_id == id)
            .unwrap()
            .relaunch_in_secs
            .is_none()
    );
}

#[test]
fn recovery_waits_an_expired_timer_queued_behind_an_update_can_still_be_stopped() {
    let dir = TestDir::new("queued-retry-stop");
    let mut engine = new_seeded_for_test(&dir);
    let id = queue_synthetic_recovery(&mut engine, 0);
    *engine.pending_crash_relaunches.get_mut(&id).unwrap() = Instant::now();
    engine.poll_events();
    assert_eq!(engine.pending_hook_update_launches, [0]);
    engine.dispatch(EngineAction::ShutdownRunning);
    assert!(engine.pending_hook_update_launches.is_empty());
    assert_eq!(engine.sessions[&id].lamp, AccountLamp::Ready);
    assert!(!engine.pending_crash_relaunches.contains_key(&id));
}

#[test]
fn recovery_waits_recheck_the_setting_when_a_timer_is_due() {
    let dir = TestDir::new("disable-retry");
    let mut engine = new_seeded_for_test(&dir);
    let id = queue_synthetic_recovery(&mut engine, 0);
    *engine.pending_crash_relaunches.get_mut(&id).unwrap() = Instant::now();
    // Imported settings can change the option without dispatching its toggle.
    engine.config.settings.auto_relaunch_crashes = false;
    engine.poll_events();
    assert!(engine.pending_hook_update_launches.is_empty());
    assert!(engine.pending_crash_relaunches.is_empty());
    assert!(engine.sessions[&id].auto_relaunch_times.is_empty());
}

#[test]
fn profile_guard_playtime_preserves_a_broken_configuration() {
    for stage in [RuntimeStage::SignedIn, RuntimeStage::Exited { code: 0 }] {
        let data = TestDir::new("profile-broken-exit");
        let path = data.join("crystal.toml");
        let original = b"# saved game paths\n[settings\n";
        std::fs::write(&path, original).unwrap();
        let mut engine = new_seeded_for_test(&data);
        assert!(engine.config_load_error.is_some());
        engine.config.settings.record_playtime = true;
        let game = engine.sessions.entry("main".into()).or_default();
        game.lamp = AccountLamp::Game;
        game.started_at = Some(std::time::Instant::now() - Duration::from_secs(2));
        let (tx, rx) = mpsc::channel();
        engine.evt_rx = rx;
        tx.send(SessionEvent {
            account_id: "main".into(),
            event: HostEvent::Stage(stage),
        })
        .unwrap();
        engine.poll_events();
        assert_eq!(engine.config.accounts[0].sessions_count, 1);
        assert!(
            std::fs::read(&path).unwrap() == original,
            "keep the damaged file for recovery"
        );
    }
}

#[test]
fn profile_guard_failed_removal_keeps_the_saved_login() {
    let data = TestDir::new("profile-remove-blocked");
    let mut engine = new_seeded_for_test(&data);
    let saved = make_creds("synthetic", "test", "viewer", None);
    engine.vault.set("main", saved.clone());
    engine.vault.save(&data).unwrap();
    let path = data.join("crystal.toml");
    std::fs::rename(&path, data.join("previous")).unwrap();
    std::fs::create_dir(&path).unwrap();
    engine.dispatch(EngineAction::RemoveAccount(0));
    assert_eq!(
        CredentialVault::load_or_default(&data).unwrap().get("main"),
        Some(&saved)
    );
    assert_eq!(engine.config.accounts[0].id, "main");
    assert_eq!(engine.vault.get("main"), Some(&saved));
}

#[test]
fn profile_guard_vault_failure_restores_the_profile_and_groups() {
    let data = TestDir::new("profile-remove-vault");
    let mut engine = new_seeded_for_test(&data);
    let saved = make_creds("synthetic", "test", "viewer", None);
    engine.vault.set("main", saved.clone());
    engine.vault.save(&data).unwrap();
    engine.config.accounts[0].checked = true;
    engine.dispatch(EngineAction::SaveAccountGroup("One".into()));
    let before = std::fs::read(data.join("crystal.toml")).unwrap();
    let vault = data.join("vault.bin");
    let original = std::fs::metadata(&vault).unwrap().permissions();
    let mut locked = original.clone();
    locked.set_readonly(true);
    std::fs::set_permissions(&vault, locked).unwrap();
    engine.dispatch(EngineAction::RemoveAccount(0));
    std::fs::set_permissions(&vault, original).unwrap();
    assert_eq!(engine.config.accounts[0].id, "main");
    assert!(engine.snapshot().vault_error.is_some());
    assert!(std::fs::read(data.join("crystal.toml")).unwrap() == before);
    assert_eq!(
        CredentialVault::load_or_default(&data).unwrap().get("main"),
        Some(&saved)
    );
    engine.dispatch(EngineAction::UnlockVault);
    engine.dispatch(EngineAction::RemoveAccount(0));
    let disk = LauncherConfig::load_or_default(&data).unwrap();
    assert!(disk.accounts.iter().all(|a| a.id != "main"));
    assert!(
        disk.groups
            .iter()
            .all(|g| !g.account_ids.iter().any(|id| id == "main"))
    );
    assert!(
        CredentialVault::load_or_default(&data)
            .unwrap()
            .get("main")
            .is_none()
    );
}

#[cfg(unix)]
#[test]
fn profile_guard_writes_preserve_player_links() {
    let data = TestDir::new("profile-link");
    let engine = new_seeded_for_test(&data);
    let config = data.join("crystal.toml");
    let target = data.join("elsewhere.toml");
    std::fs::rename(&config, &target).unwrap();
    let original = std::fs::read(&target).unwrap();
    std::os::unix::fs::symlink(&target, &config).unwrap();
    assert!(LauncherConfig::load_or_default(&data).is_ok());
    assert!(engine.config.save(&data).is_err());
    assert!(config.is_symlink());
    assert!(std::fs::read(&target).unwrap() == original);
    std::fs::remove_file(&target).unwrap();
    assert!(LauncherConfig::load_or_default(&data).is_err());
    assert!(engine.config.save(&data).is_err());
    assert!(config.is_symlink());
    assert!(!target.exists());
}

#[test]
fn profile_guard_respects_read_only_settings_and_login_storage() {
    let data = TestDir::new("profile-locked");
    let mut engine = new_seeded_for_test(&data);
    let saved = make_creds("synthetic", "test", "viewer", None);
    engine.vault.set("main", saved.clone());
    engine.vault.save(&data).unwrap();
    let config = data.join("crystal.toml");
    let vault = data.join("vault.bin");
    let before = std::fs::read(&config).unwrap();
    let original = std::fs::metadata(&config).unwrap().permissions();
    let mut locked = original.clone();
    locked.set_readonly(true);
    std::fs::set_permissions(&config, locked.clone()).unwrap();
    std::fs::set_permissions(&vault, locked).unwrap();
    engine.dispatch(EngineAction::ToggleTheme);
    engine.dispatch(EngineAction::SaveAccountCredentials {
        idx: 0,
        creds: make_creds("synthetic", "edited", "viewer", None),
    });
    std::fs::set_permissions(&config, original.clone()).unwrap();
    std::fs::set_permissions(&vault, original).unwrap();
    assert!(
        std::fs::read(&config).unwrap() == before,
        "settings were read-only"
    );
    assert_eq!(
        CredentialVault::load_or_default(&data).unwrap().get("main"),
        Some(&saved)
    );
    assert!(engine.snapshot().has_pending_sign_ins());
    engine.dispatch(EngineAction::UnlockVault);
    assert!(!engine.snapshot().has_pending_sign_ins());
    assert_eq!(
        CredentialVault::load_or_default(&data)
            .unwrap()
            .get("main")
            .unwrap()
            .se_password,
        "edited"
    );
}

#[test]
fn stale_profile_keeps_a_newer_file_on_playtime_add_and_delete() {
    let dir = TestDir::new("restored-profile");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.settings.record_playtime = true;
    let id = engine.config.accounts[0].id.clone();
    let login = make_creds("old", "synthetic", "viewer", None);
    engine.vault.save_login(&dir, &id, login.clone()).unwrap();
    engine.save_config();
    let path = dir.join("crystal.toml");
    let mut fresh = LauncherConfig::load_or_default(&dir).unwrap();
    fresh.accounts[0].name = "Restored from backup".into();
    fresh.save(&dir).unwrap();
    let restored = std::fs::read(&path).unwrap();
    let session = engine.sessions.entry(id.clone()).or_default();
    session.lamp = AccountLamp::Game;
    session.started_at = Some(Instant::now() - Duration::from_secs(108));
    let (sender, receiver) = std::sync::mpsc::channel();
    engine.evt_rx = receiver;
    sender
        .send(SessionEvent {
            account_id: id.clone(),
            event: HostEvent::Stage(RuntimeStage::Exited { code: 0 }),
        })
        .unwrap();
    engine.poll_host_events(false);
    assert!(engine.config.accounts[0].playtime_secs >= 108);
    assert!(std::fs::read(&path).unwrap() == restored);
    engine.dispatch(EngineAction::AddStarterRetailAccount);
    engine.remove_account(0);
    assert!(std::fs::read(&path).unwrap() == restored);
    assert_eq!(
        CredentialVault::load_or_default(&dir).unwrap().get(&id),
        Some(&login)
    );
    assert_eq!(engine.config.accounts.len(), fresh.accounts.len());
}

#[test]
fn profile_commit_blocked_add_does_not_select_a_transient_account() {
    let dir = TestDir::new("blocked-profile-add");
    let mut engine = new_seeded_for_test(&dir);
    engine.save_config();
    let old = engine.config.accounts.clone();
    let picked = engine.selected_account;
    let file = dir.join("crystal.toml");
    std::fs::rename(&file, dir.join("original")).unwrap();
    std::fs::create_dir(&file).unwrap();
    engine.dispatch(EngineAction::AddStarterRetailAccount);
    let kept = engine.config.accounts == old && engine.selected_account == picked;
    std::fs::rename(&file, dir.join("blocker")).unwrap();
    std::fs::rename(dir.join("original"), &file).unwrap();
    assert!(kept);
    engine.dispatch(EngineAction::AddStarterRetailAccount);
    assert_eq!(
        LauncherConfig::load_or_default(&dir)
            .unwrap()
            .accounts
            .len(),
        old.len() + 1
    );
}

#[test]
fn profile_commit_failed_target_change_stays_on_the_old_profile() {
    let dir = TestDir::new("blocked-profile-change");
    let mut engine = new_seeded_for_test(&dir);
    engine.save_config();
    let old = engine.config.accounts.clone();
    let id = queue_synthetic_recovery(&mut engine, 0);
    let old_login = make_creds("original", "saved", "viewer", None);
    engine
        .vault
        .save_login(&dir, &id, old_login.clone())
        .unwrap();
    let edit = || EngineAction::UpdateAccountIdentity {
        idx: 0,
        name: "Edited profile".into(),
        pol_id: String::new(),
        install_id: old[2].install_id.clone(),
        target: old[2].target.clone(),
    };
    let file = dir.join("crystal.toml");
    let original = std::fs::metadata(&file).unwrap().permissions();
    let mut locked = original.clone();
    locked.set_readonly(true);
    std::fs::set_permissions(&file, locked).unwrap();
    engine.dispatch(edit());
    std::fs::set_permissions(&file, original).unwrap();
    assert!(engine.config.accounts == old);
    assert!(engine.pending_crash_relaunches.contains_key(&id));
    assert_eq!(
        CredentialVault::load_or_default(&dir).unwrap().get(&id),
        Some(&old_login)
    );
    engine.dispatch(edit());
    assert!(
        LauncherConfig::load_or_default(&dir).unwrap().accounts[0]
            .target
            .is_private()
    );
    assert!(!engine.pending_crash_relaunches.contains_key(&id));
}

#[test]
fn profile_guard_unsaved_sign_ins_prevent_an_update_restart() {
    let data = TestDir::new("profile-update");
    let mut engine = new_seeded_for_test(&data);
    engine.vault.access_error = Some("temporarily unavailable".into());
    engine
        .vault
        .set_temporary("main", make_creds("synthetic", "test", "viewer", None));
    engine.release_update = ReleaseUpdateState::Downloaded {
        version: "test".into(),
        path: data.join("missing.zip"),
        sha256: [0; 32],
    };
    engine.dispatch(EngineAction::ApplyLauncherUpdate);
    assert!(matches!(
        engine.release_update,
        ReleaseUpdateState::Downloaded { .. }
    ));
    assert!(!engine.restart_requested());
    assert!(engine.snapshot().has_pending_sign_ins());
}

#[test]
fn custom_game_dir_proton_override_totp_clear_cpl_sha_privacy_and_reattach_guards() {
    let dir = TestDir::new("hardening");
    let mut engine = new_seeded_for_test(&dir);

    let se_parent = dir.join("SquareEnix");
    let ffxi_dir = se_parent.join("FINAL FANTASY XI");
    let pol_dir = se_parent.join("PlayOnlineViewer");
    std::fs::create_dir_all(&ffxi_dir).unwrap();
    std::fs::create_dir_all(&pol_dir).unwrap();
    std::fs::write(ffxi_dir.join("FFXiMain.dll"), b"MZ").unwrap();
    std::fs::write(pol_dir.join("polcore.dll"), b"MZ").unwrap();
    engine.dispatch(EngineAction::SetCustomGameDir(se_parent));
    let inst_id = engine.config.installations[0].id.clone();
    assert_eq!(
        PathBuf::from(&engine.config.installations[0].ffxi_dir),
        ffxi_dir
    );
    assert_eq!(
        PathBuf::from(&engine.config.installations[0].pol_dir),
        pol_dir
    );

    let runner_dir = dir.join("GE-Proton10-4");
    std::fs::create_dir_all(&runner_dir).unwrap();
    let proton_file = runner_dir.join("proton");
    std::fs::write(&proton_file, b"#!/usr/bin/env python3\n").unwrap();
    engine.dispatch(EngineAction::SetInstallProtonPath {
        install_id: inst_id,
        path: Some(proton_file.to_string_lossy().into_owned()),
    });
    assert_eq!(
        engine.config.installations[0].proton_path.as_deref(),
        Some(runner_dir.to_string_lossy().as_ref())
    );

    engine.dispatch(EngineAction::SetAccountResolution {
        idx: 0,
        width: 3440,
        height: 1440,
    });
    engine.dispatch(EngineAction::ToggleAccountSound(0));
    assert!(!engine.snapshot().accounts[0].sound_enabled);
    engine.dispatch(EngineAction::ResetAccountSoundDefaults(0));
    let s_snd = engine.snapshot();
    assert!(s_snd.accounts[0].sound_enabled);
    assert_eq!(s_snd.accounts[0].resolution, (3440, 1440));

    engine.vault.access_error = Some("test-session-only".into());
    engine.dispatch(EngineAction::SaveAccountCredentials {
        idx: 0,
        creds: make_creds(
            "hero_se",
            "SePassword123",
            "PolPassword123",
            Some("JBSWY3DPEHPK3PXP"),
        ),
    });
    assert!(engine.snapshot().accounts[0].has_totp);
    engine.dispatch(EngineAction::SaveAccountCredentials {
        idx: 0,
        creds: make_creds("", "", "", Some("   ")),
    });
    assert!(!engine.snapshot().accounts[0].has_totp);
    assert_eq!(
        engine.vault.get("main").map(|c| c.se_password.as_str()),
        Some("SePassword123")
    );

    let dg_dir = graphics::dgvoodoo_dir(&dir);
    std::fs::create_dir_all(&dg_dir).unwrap();
    std::fs::write(dg_dir.join("dgVoodooCpl.exe"), b"MZ-UNTRUSTED").unwrap();
    engine.dispatch(EngineAction::OpenDgVoodooCpl);
    assert!(engine
        .logs
        .snapshot()
        .iter()
        .any(|e| e.message.contains("Blocked dgVoodooCpl.exe launch: SHA-256 mismatch")));

    engine.config.settings.reshade_enabled = true;
    engine.config.settings.reshade_preset_name = Some("MyPreset.ini".into());
    std::fs::write(dg_dir.join("dxgi.dll.disabled"), b"MZ-RESHADE").unwrap();
    std::fs::write(dg_dir.join("CrystalPreset.ini"), b"Techniques=LumaSharpen\n").unwrap();
    engine.refresh_fs_probe_cache();
    assert!(!engine.config.settings.reshade_enabled);
    engine.dispatch(EngineAction::RemoveDgVoodoo);
    assert_eq!(
        engine.config.settings.reshade_preset_name.as_deref(),
        Some("MyPreset.ini")
    );

    let (tx, rx) = mpsc::channel();
    engine.evt_rx = rx;
    {
        let sess = engine.sessions.entry("main".into()).or_default();
        sess.lamp = AccountLamp::Game;
        sess.reattached = true;
    }
    tx.send(SessionEvent {
        account_id: "main".into(),
        event: HostEvent::Stage(RuntimeStage::Parked),
    })
    .unwrap();
    let _ = engine.poll_events();
    assert!(!engine.sessions["main"].parked);

    engine.dispatch(EngineAction::SaveAccountGroup("Main6Box".into()));
    engine.crashed.push(CrashedAccountView {
        account_id: "main".into(),
        display_name: "Main".into(),
        reason: "Main ABCD1234 exited".into(),
        relaunch_in_secs: None,
    });
    engine.social_state = PolSocialState::SignedIn {
        account_id: "main".into(),
        pol_id: "ABCD1234".into(),
        updated_at: "12:00:00".into(),
        endpoint_note: "ok".into(),
    };
    engine.dispatch(EngineAction::SocialAddFriend("Hero".into()));
    engine.dispatch(EngineAction::SocialAddFriend("TempFriend".into()));
    let temp_friend_id = engine
        .social_store
        .friends
        .iter()
        .find(|f| f.handle == "TempFriend")
        .unwrap()
        .id
        .clone();
    engine.dispatch(EngineAction::SocialBlockFriend(temp_friend_id));
    let temp_blocked_id = engine
        .social_store
        .blocked
        .iter()
        .find(|b| b.handle == "TempFriend")
        .unwrap()
        .id
        .clone();
    engine.dispatch(EngineAction::SocialUnblock(temp_blocked_id));
    engine.dispatch(EngineAction::SocialAddFriend("RemovedFriend".into()));
    let rem_friend_id = engine
        .social_store
        .friends
        .iter()
        .find(|f| f.handle == "RemovedFriend")
        .unwrap()
        .id
        .clone();
    engine.dispatch(EngineAction::SocialRemoveFriend(rem_friend_id));
    engine.dispatch(EngineAction::SocialSendMessage {
        peer_handle: "Hero".into(),
        subject: "Hi".into(),
        body: "Secret body".into(),
    });
    assert!(
        !engine.logs.snapshot().iter().any(|e| {
            e.message.contains("TempFriend")
                || e.message.contains("RemovedFriend")
                || e.message.contains("Sent PlayOnline message to 'Hero'")
                || e.message.contains("Added 'Hero'")
        }),
        "social actions must never log raw friend handles"
    );
    engine.config.accounts[1].id = "forest-secretchar".into();
    engine.config.accounts[0].windower_profile = Some("SecretCharProfile".into());
    engine.config.accounts[0].ashita_ini = Some("SecretServer.ini".into());
    engine.hook_mgr.cached.ashita_script_name = "secret_startup.txt".into();
    engine.logs.info(
        "test",
        "Account Main ABCD1234 hero_se Hero forest-secretchar Main6Box SecretCharProfile SecretServer.ini secret_startup.txt Default default.ini default.txt",
    );
    engine.dispatch(EngineAction::TogglePrivacy);
    let priv_snap = engine.snapshot();
    assert_eq!(priv_snap.accounts[0].pol_id, "••••••••");
    assert_eq!(priv_snap.groups[0].name, "Group 1");
    assert_eq!(priv_snap.crashed[0].display_name, "Account 1");
    assert!(!priv_snap.crashed[0].reason.contains("ABCD1234"));
    assert!(matches!(
        priv_snap.social.state,
        PolSocialState::SignedIn { ref pol_id, .. } if pol_id == "••••••••"
    ));
    assert!(!priv_snap.social.friends[0].id.contains("hero"));
    assert!(!priv_snap.logs.iter().any(|e| {
        e.message.contains("ABCD1234")
            || e.message.contains("hero_se")
            || e.message.contains("forest-secretchar")
            || e.message.contains("Main6Box")
            || e.message.contains("TempFriend")
            || e.message.contains("RemovedFriend")
            || e.message.contains("SecretCharProfile")
            || e.message.contains("SecretServer.ini")
            || e.message.contains("secret_startup.txt")
    }));
    let test_log = priv_snap
        .logs
        .iter()
        .find(|e| e.target == "test")
        .expect("test log present");
    assert!(test_log.message.contains("Default"));
    assert!(test_log.message.contains("default.ini"));
    assert!(test_log.message.contains("default.txt"));
}

#[test]
fn local_windower_waits_are_not_network_disconnects() {
    for reason in [
        "Timed out waiting for Windower Hook.dll (windower.signal-injection) to finish reading settings",
        r"Timed out acquiring Local\CrystalWindowerMmfLock (rc=0x00000102)",
        "Windower Hook.dll startup timeout (MMF=per-process, signal=10000 ms)",
        "Windower settings lock timeout (30000 ms, message wakes=0)",
    ] {
        assert!(!reason_indicates_network_disconnect(reason));
    }
    assert!(reason_indicates_network_disconnect("Timed out waiting for the server"));
    assert!(reason_indicates_network_disconnect("FFXI-4001: connection lost"));
}

#[test]
fn auto_relaunch_blocks_maintenance_and_pol_auth_lockout_codes() {
    for blocked in [
        "POL-0202: PlayOnline ID or PlayOnline password incorrect",
        "POL-0205: PlayOnline login temporarily locked",
        "POL-0221: Square Enix account auth failure",
        "POL-1037: PlayOnline server flagged account status or maintenance",
        "POL-1039: PlayOnline session kicked",
        "POL-1152: PlayOnline server busy or under maintenance",
        "POL-1160: server busy",
        "POL-1186: server maintenance",
        "POL-5311: invalid one-time password",
        "POL-5315: account restricted",
        "pol-0205 lowercase",
        "Emergency Server Maintenance in progress",
    ] {
        assert!(
            auto_relaunch_block_reason(blocked, false).is_some(),
            "expected auto-relaunch block for: {blocked}"
        );
    }
    for allowed in [
        "Exited (-1)",
        "FFXI disconnected: FFXI-4001",
        "FFXI disconnected: FFXI-3001",
        "POL-0011: connection lost",
        "POL-1024: PlayOnline lobby socket closed unexpectedly",
        "POL-1151: generic network disconnect",
        "POL-1187: generic network disconnect",
    ] {
        assert!(auto_relaunch_block_reason(allowed, false).is_none());
        assert!(auto_relaunch_block_reason(allowed, true).is_some());
    }
    assert!(reason_indicates_network_disconnect("FFXI disconnected: FFXI-4001"));
    assert!(reason_indicates_network_disconnect("FFXI disconnected: FFXI-3001"));
    assert!(reason_indicates_network_disconnect("POL-0011: network timeout"));
    assert!(!reason_indicates_network_disconnect("Exited (-1)"));
    assert_eq!(network_disconnect_backoff_secs(0), 5);
    assert_eq!(network_disconnect_backoff_secs(1), 60);
    assert_eq!(network_disconnect_backoff_secs(2), 120);
    assert_eq!(network_disconnect_backoff_secs(3), 300);
    assert_eq!(network_disconnect_backoff_secs(7), 300);

    let dir = TestDir::new("relaunch-guard");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.settings.auto_relaunch_crashes = true;
    let (tx, rx) = mpsc::channel();
    engine.evt_rx = rx;
    let acc0 = engine.config.accounts[0].id.clone();
    let acc1 = engine.config.accounts[1].id.clone();

    // Background pre-sign-in failure must never trigger full-game crash auto-relaunch.
    {
        let sess0 = engine.sessions.entry(acc0.clone()).or_default();
        sess0.pre_signing_in = true;
        sess0.pending_start_after_signin = false;
    }
    tx.send(SessionEvent {
        account_id: acc0.clone(),
        event: HostEvent::Stage(RuntimeStage::Exited { code: 1 }),
    })
    .unwrap();
    let _ = engine.poll_events();
    assert!(engine.pending_crash_relaunches.is_empty());
    assert!(engine.crashed.is_empty());

    // A blocked startup is neither a crashed game nor a reason to sign in again.
    engine.config.settings.offer_relaunch = true;
    for reason in [
        format!("{} ROM/0/0.DAT is busy (Win32 32)", crystal_ipc::GAME_DATA_ERROR),
        crystal_ipc::WINDOWER_WINE_ERROR.to_owned(),
    ] {
        for event in [
            HostEvent::FatalError { message: reason.clone() },
            HostEvent::Stage(RuntimeStage::Exited { code: 1 }),
        ] {
            tx.send(SessionEvent { account_id: acc0.clone(), event }).unwrap();
        }
        let _ = engine.poll_events();
        assert!(engine.pending_crash_relaunches.is_empty());
        assert!(engine.crashed.is_empty(), "startup error shown as a crash");
        assert_eq!(engine.sessions[&acc0].status_text, reason);
    }

    // Auth lockout blocks relaunch and logs pre-lockout warning after 2 consecutive refusals.
    for _ in 0..2 {
        tx.send(SessionEvent {
            account_id: acc0.clone(),
            event: HostEvent::FatalError {
                message: "POL-0202: PlayOnline ID or PlayOnline password incorrect".into(),
            },
        })
        .unwrap();
        tx.send(SessionEvent {
            account_id: acc0.clone(),
            event: HostEvent::Stage(RuntimeStage::Exited { code: 1 }),
        })
        .unwrap();
        let _ = engine.poll_events();
    }
    assert!(engine.pending_crash_relaunches.is_empty());
    assert!(
        engine
            .logs
            .snapshot()
            .iter()
            .any(|e| e.target == "auth" && e.message.contains("2 consecutive PlayOnline auth failures")),
        "expected pre-lockout warning after 2 consecutive auth failures"
    );

    // Network disconnect schedules escalating backoff (5s -> 60s) and does not burn attempts
    // until execution time.
    tx.send(SessionEvent {
        account_id: acc0.clone(),
        event: HostEvent::FatalError {
            message: "FFXI disconnected: FFXI-4001".into(),
        },
    })
    .unwrap();
    tx.send(SessionEvent {
        account_id: acc0.clone(),
        event: HostEvent::Stage(RuntimeStage::Exited { code: 1 }),
    })
    .unwrap();
    let _ = engine.poll_events();
    assert_eq!(
        engine.crashed.iter().find(|c| c.account_id == acc0).and_then(|c| c.relaunch_in_secs),
        Some(5)
    );
    assert!(
        engine.sessions[&acc0].auto_relaunch_times.is_empty(),
        "cancelling a scheduled relaunch must not burn an attempt"
    );
    engine.dispatch(EngineAction::CancelScheduledRelaunch(acc0.clone()));
    tx.send(SessionEvent {
        account_id: acc0.clone(),
        event: HostEvent::FatalError {
            message: "FFXI disconnected: FFXI-3001".into(),
        },
    })
    .unwrap();
    tx.send(SessionEvent {
        account_id: acc0.clone(),
        event: HostEvent::Stage(RuntimeStage::Exited { code: 1 }),
    })
    .unwrap();
    let _ = engine.poll_events();
    assert_eq!(
        engine.crashed.iter().find(|c| c.account_id == acc0).and_then(|c| c.relaunch_in_secs),
        Some(60)
    );
    engine.dispatch(EngineAction::CancelScheduledRelaunch(acc0.clone()));
    engine.crashed.clear();

    tx.send(SessionEvent {
        account_id: acc0.clone(),
        event: HostEvent::FatalError {
            message: "POL-0205: PlayOnline login temporarily locked".into(),
        },
    })
    .unwrap();
    tx.send(SessionEvent {
        account_id: acc0.clone(),
        event: HostEvent::Stage(RuntimeStage::Exited { code: 1 }),
    })
    .unwrap();
    let _ = engine.poll_events();
    assert!(engine.pending_crash_relaunches.is_empty());
    assert!(engine
        .crashed
        .iter()
        .find(|c| c.account_id == acc0)
        .is_some_and(|c| c.relaunch_in_secs.is_none()));

    tx.send(SessionEvent {
        account_id: acc1.clone(),
        event: HostEvent::Stage(RuntimeStage::Exited { code: -1 }),
    })
    .unwrap();
    let _ = engine.poll_events();
    assert!(engine.pending_crash_relaunches.contains_key(&acc1));

    tx.send(SessionEvent {
        account_id: acc0.clone(),
        event: HostEvent::FatalError {
            message: "POL-1160: PlayOnline server busy or under maintenance".into(),
        },
    })
    .unwrap();
    tx.send(SessionEvent {
        account_id: acc0,
        event: HostEvent::Stage(RuntimeStage::Exited { code: 1 }),
    })
    .unwrap();
    let _ = engine.poll_events();
    assert!(engine.pending_crash_relaunches.is_empty());

    tx.send(SessionEvent {
        account_id: acc1,
        event: HostEvent::Stage(RuntimeStage::Exited { code: -1 }),
    })
    .unwrap();
    let _ = engine.poll_events();
    assert!(engine.pending_crash_relaunches.is_empty());
}

#[test]
fn checking_launch_gate_waits_for_inflight_probe_without_starting_full_update() {
    let dir = TestDir::new("checking-gate");
    let mut engine = new_seeded_for_test(&dir);
    let fake_ffxi = dir.join("ffxi");
    let fake_pol = dir.join("pol");
    std::fs::create_dir_all(&fake_ffxi).unwrap();
    std::fs::create_dir_all(&fake_pol).unwrap();
    std::fs::write(fake_ffxi.join("patch.ver"), b"30261102_0").unwrap();
    std::fs::write(fake_pol.join("patch.ver"), b"30261102_0").unwrap();

    let inst_id = engine.config.accounts[0].install_id.clone();
    if let Some(inst) = engine
        .config
        .installations
        .iter_mut()
        .find(|i| i.id == inst_id)
    {
        inst.ffxi_dir = fake_ffxi.to_string_lossy().into_owned();
        inst.pol_dir = fake_pol.to_string_lossy().into_owned();
        inst.patch_locked = false;
    }
    engine.refresh_fs_probe_cache();
    engine
        .install_update_status
        .insert(inst_id.clone(), InstallUpdateStatus::Checking);

    let acc0_id = engine.config.accounts[0].id.clone();
    engine.sessions.entry(acc0_id.clone()).or_default().parked = true;
    engine.config.accounts[0].checked = true;
    engine.config.accounts[1].checked = false;

    engine.dispatch(EngineAction::LaunchPicked);
    assert!(engine.update_job.is_none());
    assert!(engine.pending_launch_after_update.is_empty());
    assert_eq!(
        engine
            .pending_launch_after_check
            .get(&inst_id)
            .map(|(v, _)| v.as_slice()),
        Some(&[0usize][..])
    );
    assert!(engine.sessions[&acc0_id].parked);
    assert_eq!(
        engine.sessions[&acc0_id].status_text,
        "Checking for updates…"
    );

    engine
        .update_status_tx
        .send(RetailStatusReply::Status(
            inst_id.clone(),
            InstallUpdateStatus::UpToDate {
                pol_ver: "30261102_0".into(),
                ffxi_ver: "30261102_0".into(),
            },
        ))
        .unwrap();
    let _ = engine.poll_events();
    assert!(engine.pending_launch_after_check.is_empty());
    assert!(engine.update_job.is_none());

    engine.sessions.entry(acc0_id.clone()).or_default().parked = true;
    engine.sessions.entry(acc0_id.clone()).or_default().lamp = AccountLamp::Ready;
    engine
        .update_status_tx
        .send(RetailStatusReply::Status(
            inst_id,
            InstallUpdateStatus::UpdateAvailable {
                pol_local: Some("30250101_0".into()),
                pol_server: "30261102_0".into(),
                pol_needs_update: true,
                ffxi_local: Some("30250101_0".into()),
                ffxi_server: "30261102_0".into(),
                ffxi_needs_update: true,
            },
        ))
        .unwrap();
    let _ = engine.poll_events();
    assert!(!engine.sessions[&acc0_id].parked);
}

#[test]
fn presign_75ms_se_id_grouping_and_n_slot_warm_standby_candidates() {
    let plan = plan_presign_order(&[
        (0, "se_alpha".into()),
        (1, "se_alpha".into()),
        (2, "se_beta".into()),
        (3, "se_alpha".into()),
        (4, "se_gamma".into()),
    ]);
    assert_eq!(plan, vec![(0, 0), (2, 75), (4, 150), (1, 225), (3, 300)]);

    let dir = TestDir::new("warm-nslot");
    let mut engine = new_seeded_for_test(&dir);
    let inst_id = engine.config.installations[0].id.clone();
    engine.config.accounts.clear();
    for i in 0..12 {
        let id = format!("acct-{i}");
        engine.config.accounts.push(AccountProfile {
            id: id.clone(),
            name: format!("Box {i}"),
            pol_id: format!("ABCD10{i:02}"),
            install_id: inst_id.clone(),
            target: ServerTarget::Retail { region: Region::Us },
            hook: if i == 11 {
                HookLayer::Ashita4
            } else {
                HookLayer::Windower4
            },
            eco: EcoMode::Full,
            checked: true,
            auto_login_slot: None,
            pre_sign_in: Some(i == 0),
            prevent_idle_priority: true,
            block_unfocused_pad: false,
            playtime_secs: 0,
            sessions_count: 0,
            last_played: None,
            mute_in_background: false,
            virtual_config: VirtualGameConfig::default(),
            windower_profile: None,
            windower_path: None,
            ashita_ini: None,
            portrait: None,
            asset_pool: None,
        });
        engine.vault.set_temporary(
            id,
            make_creds(&format!("se_{i}"), "SePassword", "PolPassword", None),
        );
    }

    let cands = engine.warm_standby_candidates(&inst_id);
    assert_eq!(cands.len(), 8);
    assert_eq!(cands[0].id, "acct-1");
    assert_eq!(cands[7].id, "acct-8");

    for a in &mut engine.config.accounts {
        a.checked = matches!(a.id.as_str(), "acct-0" | "acct-2" | "acct-4" | "acct-6");
    }
    let cands3 = engine.warm_standby_candidates(&inst_id);
    let ids3: Vec<&str> = cands3.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids3, vec!["acct-2", "acct-4", "acct-6"]);

    // When only the auto-pre-sign-in account is checked, Warm Standby must NOT fall back to
    // parking an unchecked placeholder account that would contend with the cold prefix boot.
    for a in &mut engine.config.accounts {
        a.checked = a.id == "acct-0";
    }
    assert!(engine.warm_standby_candidates(&inst_id).is_empty());
}

#[test]
fn shared_se_id_totp_prestaging_caps_at_2_waves_never_leaks_sqex_creds_and_submits_on_window() {
    let dir = TestDir::new("totp-prestage");
    let mut engine = new_seeded_for_test(&dir);
    engine.test_clock_unix_ms = Some(10_000);
    let inst_id = engine.config.installations[0].id.clone();
    engine.config.accounts.clear();
    for i in 0..4 {
        let id = format!("box-{i}");
        engine.config.accounts.push(AccountProfile {
            id: id.clone(),
            name: format!("Box {i}"),
            pol_id: format!("ABCD200{i}"),
            install_id: inst_id.clone(),
            target: ServerTarget::Retail { region: Region::Us },
            hook: HookLayer::Vanilla,
            eco: EcoMode::Full,
            checked: true,
            auto_login_slot: None,
            pre_sign_in: None,
            prevent_idle_priority: true,
            block_unfocused_pad: false,
            playtime_secs: 0,
            sessions_count: 0,
            last_played: None,
            mute_in_background: false,
            virtual_config: VirtualGameConfig::default(),
            windower_profile: None,
            windower_path: None,
            ashita_ini: None,
            portrait: None,
            asset_pool: None,
        });
        engine.vault.set_temporary(
            id,
            make_creds(
                "SharedHero",
                "TopSecretSePassword",
                "PolPassword123",
                Some("JBSWY3DPEHPK3PXP"),
            ),
        );
    }

    let (_, _, spec0) = engine
        .build_launch_spec(0, true, false)
        .expect("wave 0 spec");
    let auth0 = spec0.retail_auth.as_ref().unwrap();
    assert!(!auth0.defer_sqex_auth);
    assert!(auth0.initial_otp.is_some());
    assert_eq!(auth0.se_id, "SharedHero");
    assert_eq!(auth0.se_password, "TopSecretSePassword");
    assert!(spec0
        .crash_dir
        .as_deref()
        .is_some_and(|d| d.ends_with("crashes")));

    let (_, _, spec1) = engine
        .build_launch_spec(1, true, false)
        .expect("wave 1 pre-staged spec");
    let auth1 = spec1.retail_auth.as_ref().unwrap();
    assert!(auth1.defer_sqex_auth);
    assert!(auth1.se_id.is_empty());
    assert!(auth1.se_password.is_empty());
    assert!(auth1.initial_otp.is_none());
    assert_eq!(auth1.pol_password, "PolPassword123");
    let key1 = engine.prestaged_otp_bucket_key(&spec1, "box-1");
    assert!(key1.is_some());
    engine
        .sessions
        .entry("box-1".into())
        .or_default()
        .deferred_sqex_otp_bucket_key = key1;

    let (_, _, spec2) = engine
        .build_launch_spec(2, true, false)
        .expect("wave 2 pre-staged spec");
    let auth2 = spec2.retail_auth.as_ref().unwrap();
    assert!(auth2.defer_sqex_auth);
    assert!(auth2.se_id.is_empty());
    assert!(auth2.se_password.is_empty());
    assert!(auth2.initial_otp.is_none());
    let key2 = engine.prestaged_otp_bucket_key(&spec2, "box-2");
    assert!(key2.is_some());
    engine
        .sessions
        .entry("box-2".into())
        .or_default()
        .deferred_sqex_otp_bucket_key = key2;

    assert!(engine.build_launch_spec(3, true, false).is_none());
    assert!(engine
        .deferred_totp_launches
        .iter()
        .any(|d| d.account_id == "box-3" && d.start_game));

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let token = [0x61u8; 32];
    let token_hex = crystal_ipc::encode_token_hex(&token);
    let mock_host = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        crystal_ipc::accept_server_handshake(&mut s, &token).unwrap();
        crystal_ipc::write_frame(&mut s, &HostEvent::ReadyForSqexAuth).unwrap();
        let cmd: HostCommand = crystal_ipc::read_frame(&mut s).unwrap().unwrap();
        match &cmd {
            HostCommand::SubmitDeferredSqexAuth {
                se_id,
                se_password,
                otp,
            } => {
                assert_eq!(se_id, "SharedHero");
                assert_eq!(se_password, "TopSecretSePassword");
                assert!(otp.as_deref().is_some_and(|c| c.len() == 6));
            }
            other => panic!("expected SubmitDeferredSqexAuth, got {other:?}"),
        }
    });

    reattach_mock(&engine, "box-1", "Box 1", port, &token_hex);

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && !engine
            .sessions
            .get("box-1")
            .is_some_and(|s| s.waiting_sqex_auth)
    {
        let _ = engine.poll_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(engine.sessions["box-1"].waiting_sqex_auth);
    assert!(
        engine.sessions["box-1"]
            .status_text
            .starts_with("Next OTP in "),
        "expected live OTP countdown, got {:?}",
        engine.sessions["box-1"].status_text
    );
    assert!(engine
        .pending_deferred_sqex_auth
        .iter()
        .any(|(id, _)| id == "box-1"));

    engine.test_clock_unix_ms = Some(41_000);
    for (_, due) in &mut engine.pending_deferred_sqex_auth {
        *due = Instant::now() - Duration::from_secs(1);
    }
    let _ = engine.poll_events();
    mock_host.join().unwrap();
    assert!(!engine.sessions["box-1"].waiting_sqex_auth);
    assert!(engine.sessions["box-1"].deferred_sqex_otp_bucket_key.is_none());

    engine.vault.remove("box-2");
    let listener2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port2 = listener2.local_addr().unwrap().port();
    let token2 = [0x62u8; 32];
    let token2_hex = crystal_ipc::encode_token_hex(&token2);
    let mock_host2 = std::thread::spawn(move || {
        let (mut s, _) = listener2.accept().unwrap();
        crystal_ipc::accept_server_handshake(&mut s, &token2).unwrap();
        crystal_ipc::write_frame(&mut s, &HostEvent::ReadyForSqexAuth).unwrap();
        let cmd: HostCommand = crystal_ipc::read_frame(&mut s).unwrap().unwrap();
        assert_eq!(cmd, HostCommand::SignOut);
    });
    reattach_mock(&engine, "box-2", "Box 2", port2, &token2_hex);
    let deadline2 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline2
        && !engine
            .sessions
            .get("box-2")
            .is_some_and(|s| s.shutdown_requested)
    {
        let _ = engine.poll_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    mock_host2.join().unwrap();
    assert!(engine.sessions["box-2"].deferred_sqex_otp_bucket_key.is_none());
}

#[test]
fn new_engine_actions_persist_and_push_live_commands_to_running_hosts() {
    let dir = TestDir::new("new-actions");
    let mut engine = new_seeded_for_test(&dir);
    let acc_id = engine.config.accounts[0].id.clone();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let token = [0x72u8; 32];
    let token_hex = crystal_ipc::encode_token_hex(&token);
    let mock_host = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        crystal_ipc::accept_server_handshake(&mut s, &token).unwrap();
        let c1: HostCommand = crystal_ipc::read_frame(&mut s).unwrap().unwrap();
        assert_eq!(
            c1,
            HostCommand::SetNativeFps {
                mode: NativeFpsMode::Fps60SafeCutscenes,
            }
        );
        let c2: HostCommand = crystal_ipc::read_frame(&mut s).unwrap().unwrap();
        assert_eq!(c2, HostCommand::ReconnectController);
    });
    reattach_mock(&engine, &acc_id, "Main", port, &token_hex);
    engine.sessions.entry(acc_id).or_default().supports_eco_policy = true;

    engine.dispatch(EngineAction::SetNativeFps(
        NativeFpsMode::Fps60SafeCutscenes,
    ));
    engine.dispatch(EngineAction::SetAnisoMode(AnisoMode::X16));
    engine.dispatch(EngineAction::ToggleUltrawideAspect);
    engine.dispatch(EngineAction::ToggleZeroDspMute);
    engine.dispatch(EngineAction::ToggleCrashMinidumps);
    engine.dispatch(EngineAction::ReconnectController);
    mock_host.join().unwrap();

    let reloaded = LauncherConfig::load_or_default(&dir).unwrap();
    assert_eq!(
        reloaded.settings.native_fps,
        NativeFpsMode::Fps60SafeCutscenes
    );
    assert_eq!(reloaded.settings.anisotropic_filtering, AnisoMode::X16);
    assert!(reloaded.settings.ultrawide_aspect);
    assert!(!reloaded.settings.zero_dsp_mute);
    assert!(!reloaded.settings.crash_minidumps);
}

#[test]
fn changing_install_cancels_a_queued_cold_launch_without_touching_peers() {
    use crate::engine::types::PendingColdLaunch;
    let dir = TestDir::new("switch-install-cold");
    let mut engine = new_seeded_for_test(&dir);
    for acc in &engine.config.accounts[..2] {
        engine.pending_cold_launches.push(PendingColdLaunch {
            account_id: acc.id.clone(),
            waiting_since: std::time::Instant::now(),
        });
        engine.sessions.entry(acc.id.clone()).or_default().lamp = AccountLamp::Working;
    }
    let acc = engine.config.accounts[0].clone();
    let update = |install_id| EngineAction::UpdateAccountIdentity {
        idx: 0,
        name: "Renamed".into(),
        pol_id: acc.pol_id.clone(),
        install_id,
        target: acc.target.clone(),
    };
    engine.dispatch(update(acc.install_id.clone()));
    assert_eq!(engine.pending_cold_launches.len(), 2);
    engine.dispatch(update(engine.config.installations[1].id.clone()));
    assert_eq!(engine.pending_cold_launches.len(), 1);
    assert_eq!(engine.sessions[&acc.id].lamp, AccountLamp::Ready);
    assert_eq!(
        engine.pending_cold_launches[0].account_id,
        engine.config.accounts[1].id
    );
}

#[test]
fn changing_hook_does_not_strand_a_player_waiting_for_a_tool_update() {
    use crate::hook_manager::{HookItemKind, HookManagerTool};
    use crate::tool_updates::HookUpdateState;
    for group in [false, true] {
        let dir = TestDir::new("switch-tool-queued");
        let mut engine = new_seeded_for_test(&dir);
        for (idx, acc) in engine.config.accounts.iter_mut().enumerate() {
            acc.checked = idx == 0;
        }
        let id = engine.config.accounts[0].id.clone();
        engine.hook_mgr.busy_item = Some((
            HookManagerTool::Windower4,
            HookItemKind::Addon,
            "Test".into(),
        ));
        engine.request_launch_indices(vec![0]);
        assert_eq!(engine.pending_hook_update_launches, [0]);
        engine.dispatch(EngineAction::UpdateAccountHook {
            idx: 0,
            hook: HookLayer::Windower4,
        });
        assert_eq!(engine.pending_hook_update_launches, [0]);
        engine.dispatch(if group {
            EngineAction::CyclePickedHook
        } else {
            EngineAction::UpdateAccountHook {
                idx: 0,
                hook: HookLayer::Vanilla,
            }
        });
        engine.hook_mgr.busy_item = None;
        engine.windower_update = HookUpdateState::NotInstalled;
        assert!(
            engine
                .take_pending_hook_launches(HookLayer::Windower4)
                .is_empty()
        );
        assert!(engine.pending_hook_update_launches.is_empty());
        assert_eq!(engine.sessions[&id].lamp, AccountLamp::Ready);
    }
}

#[test]
fn changing_hook_does_not_reset_a_live_game() {
    let dir = TestDir::new("switch-tool-running");
    let mut engine = new_seeded_for_test(&dir);
    let id = engine.config.accounts[0].id.clone();
    let session = engine.sessions.entry(id.clone()).or_default();
    session.lamp = AccountLamp::Game;
    session.attached_hook = Some((HookLayer::Windower4, None));
    engine.dispatch(EngineAction::UpdateAccountHook {
        idx: 0,
        hook: HookLayer::Vanilla,
    });
    let game = &engine.sessions[&id];
    assert_eq!(game.lamp, AccountLamp::Game);
    assert_eq!(game.attached_hook, Some((HookLayer::Windower4, None)));
    assert!(!game.shutdown_requested);
}
