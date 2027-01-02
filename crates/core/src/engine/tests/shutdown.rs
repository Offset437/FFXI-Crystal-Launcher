use super::b5_fixes::attach_mock_host;
use super::*;
use std::sync::mpsc;

const TIMEOUT: Duration = Duration::from_secs(3);

#[test]
fn windower_quit_waits_for_pending_games_without_escalating() {
    let dir = TestDir::new("windower-quit");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.settings.close_games_instantly = false;
    let game = engine.config.accounts[0].id.clone();
    let other = engine.config.accounts[1].id.clone();
    let (rx, host) = attach_mock_host(&engine, &game, 0x71, 3);
    let (other_rx, other_host) = attach_mock_host(&engine, &other, 0x72, 3);
    for id in [&game, &other] {
        let session = engine.sessions.entry(id.clone()).or_default();
        session.lamp = AccountLamp::Game;
        session.reattach_port = Some(12345);
        session.attached_hook = Some((HookLayer::Vanilla, None));
    }
    engine.config.accounts[0].hook = HookLayer::Windower4;
    assert!(engine.begin_game_quit().is_none());
    engine.config.accounts[0].hook = HookLayer::Vanilla;
    engine.sessions.get_mut(&game).unwrap().attached_hook = Some((HookLayer::Windower4, None));
    engine.dispatch(EngineAction::ShutdownOne(0));
    let games = engine.begin_game_quit().unwrap();
    assert_eq!(games, [game.clone(), other.clone()]);
    assert_eq!(engine.begin_game_quit().unwrap(), games);
    assert_eq!(engine.pending_quit_games(&games), Some(2));
    assert!(engine.live_sessions_path().is_file());
    assert!(engine.sessions[&game].reattach_port.is_some());
    assert!(engine.sessions[&other].reattach_port.is_none());

    // The next command on each socket must be our marker, never an implicit Force stop.
    for (id, commands) in [(&game, &rx), (&other, &other_rx)] {
        let marker = HostCommand::SetMuteInBackground { enabled: true };
        engine.supervisor.send(id, marker.clone()).unwrap();
        assert_eq!(commands.recv_timeout(TIMEOUT).unwrap(), HostCommand::Shutdown);
        assert_eq!(commands.recv_timeout(TIMEOUT).unwrap(), marker);
    }
    engine.sessions.get_mut(&game).unwrap().shutdown_requested = false;
    assert_eq!(engine.pending_quit_games(&games), None);
    engine.sessions.get_mut(&game).unwrap().shutdown_requested = true;
    engine.dispatch(EngineAction::ShutdownRunning);
    for commands in [rx, other_rx] {
        assert_eq!(commands.recv_timeout(TIMEOUT).unwrap(), HostCommand::ForceTerminate);
    }
    assert!(!engine.live_sessions_path().is_file());
    host.join().unwrap();
    other_host.join().unwrap();
}

#[test]
fn windower_lobby_cancellation_clears_force_and_late_frames_leave_idle_alone() {
    use crystal_ipc::GameShutdown;
    let dir = TestDir::new("windower-lobby");
    let mut engine = new_seeded_for_test(&dir);
    let id = engine.config.accounts[0].id.clone();
    let (events, receiver) = mpsc::channel();
    engine.evt_rx = receiver;
    let send = |engine: &mut Engine, event| {
        events.send(SessionEvent { account_id: id.clone(), event }).unwrap();
        engine.poll_host_events(false);
    };
    let state = |state| HostEvent::Telemetry(Telemetry {
        frame_count: 120, game_shutdown: Some(state), ..Default::default()
    });
    let live = engine.sessions.entry(id.clone()).or_default();
    live.attached_hook = Some((HookLayer::Windower4, None));
    live.lamp = AccountLamp::Working;
    send(&mut engine, state(GameShutdown::Manual));
    assert!(engine.sessions[&id].shutdown_requested);
    send(&mut engine, state(GameShutdown::Cancelled));
    assert_eq!(engine.sessions[&id].status_text, "Exit cancelled");
    assert!(!engine.sessions[&id].shutdown_requested);

    send(&mut engine, state(GameShutdown::Manual));
    send(&mut engine, HostEvent::Stage(RuntimeStage::InGame { zone: None }));
    assert!(engine.sessions[&id].status_text.contains("/shutdown"));
    send(&mut engine, HostEvent::Telemetry(Telemetry::default()));
    assert_eq!(
        engine.sessions[&id].telemetry.game_shutdown,
        Some(GameShutdown::Manual)
    );
    send(&mut engine, state(GameShutdown::Cancelled));
    assert_eq!(engine.pending_quit_games(std::slice::from_ref(&id)), None);
    send(
        &mut engine,
        HostEvent::Telemetry(Telemetry {
            frame_count: 180,
            ..Default::default()
        }),
    );
    assert_eq!(engine.sessions[&id].status_text, "In game");
    assert!(
        engine
            .logs
            .snapshot()
            .iter()
            .any(|e| e.message.contains("shutdown cancelled"))
    );

    send(&mut engine, HostEvent::Stage(RuntimeStage::Disconnected));
    send(&mut engine, state(GameShutdown::Requested));
    assert!(engine.sessions[&id].shutdown_requested);
    send(&mut engine, state(GameShutdown::Cancelled));
    assert!(!engine.sessions[&id].shutdown_requested);
    assert_eq!(engine.sessions[&id].lamp, AccountLamp::Error);

    for stage in [RuntimeStage::SignedIn, RuntimeStage::Exited { code: 0 }] {
        send(&mut engine, HostEvent::Stage(stage));
        let lamp = engine.sessions[&id].lamp;
        assert!(matches!(lamp, AccountLamp::SignedIn | AccountLamp::Ready));
        send(&mut engine, state(GameShutdown::Requested));
        assert!(!engine.sessions[&id].shutdown_requested);
        assert_eq!(engine.sessions[&id].lamp, lamp);
    }
}

#[test]
fn windower_lobby_quit_retains_reattach_and_allows_explicit_force() {
    let dir = TestDir::new("windower-lobby-quit");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.settings.close_games_instantly = false;
    let id = engine.config.accounts[0].id.clone();
    let (rx, host) = attach_mock_host(&engine, &id, 0x74, 2);
    let session = engine.sessions.entry(id.clone()).or_default();
    session.lamp = AccountLamp::Working;
    session.attached_hook = Some((HookLayer::Windower4, None));
    session.reattach_port = Some(12345);
    let games = engine.begin_game_quit().unwrap();
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::Shutdown);
    assert_eq!(engine.sessions[&id].lamp, AccountLamp::Working);
    assert!(engine.live_sessions_path().is_file());
    assert!(engine.snapshot().shutdown_all.all_pending);
    assert_eq!(engine.pending_quit_games(&games), Some(1));
    engine.dispatch(EngineAction::ShutdownOne(0));
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::ForceTerminate);
    assert!(!engine.live_sessions_path().is_file());
    host.join().unwrap();
}

#[test]
fn reported_failure_during_windower_countdown_stays_visible_without_relaunch() {
    use crystal_ipc::GameShutdown;
    let dir = TestDir::new("windower-countdown-failure");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.settings.auto_relaunch_crashes = true;
    let id = engine.config.accounts[0].id.clone();
    let (events, receiver) = mpsc::channel();
    engine.evt_rx = receiver;
    for (state, failure) in [
        (GameShutdown::Requested, HostEvent::CrashNotice {
            summary: "test failure".into(), dump_path: None,
        }),
        (GameShutdown::Manual, HostEvent::FatalError { message: "test failure".into() }),
    ] {
        let session = engine.sessions.entry(id.clone()).or_default();
        session.lamp = AccountLamp::Game;
        session.attached_hook = Some((HookLayer::Windower4, None));
        for event in [
            HostEvent::Telemetry(Telemetry { game_shutdown: Some(state), ..Default::default() }),
            // An immediate mute/focus/eco snapshot carries no countdown field.
            HostEvent::Telemetry(Telemetry {
                audio_muted: true,
                ..Default::default()
            }),
            failure,
            HostEvent::Telemetry(Telemetry::default()),
            HostEvent::Stage(RuntimeStage::SigningOut),
            HostEvent::Stage(RuntimeStage::Exited { code: -1 }),
        ] {
            events.send(SessionEvent { account_id: id.clone(), event }).unwrap();
        }
        engine.poll_host_events(false);
        assert_eq!(engine.sessions[&id].lamp, AccountLamp::Error);
        assert!(engine.sessions[&id].status_text.contains("test failure"));
        assert_eq!(engine.pending_quit_games(std::slice::from_ref(&id)), None);
        assert!(!engine.pending_crash_relaunches.contains_key(&id));
    }
}

#[test]
fn windower_quit_honors_instant_close_and_waits_for_exit() {
    let dir = TestDir::new("windower-instant");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.settings.close_games_instantly = true;
    let game = engine.config.accounts[0].id.clone();
    let (rx, host) = attach_mock_host(&engine, &game, 0x73, 1);
    let session = engine.sessions.entry(game.clone()).or_default();
    session.lamp = AccountLamp::Game;
    session.attached_hook = Some((HookLayer::Windower4, None));
    session.reattach_port = Some(12345);
    let games = engine.begin_game_quit().unwrap();
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::ForceTerminate);
    assert_eq!(engine.pending_quit_games(&games), Some(1));
    assert!(engine.sessions[&game].reattach_port.is_none());
    host.join().unwrap();
    let deadline = std::time::Instant::now() + TIMEOUT;
    while engine.pending_quit_games(&games) == Some(1) && std::time::Instant::now() < deadline {
        engine.poll_host_events(false);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(engine.pending_quit_games(&games), Some(0));
}

#[test]
fn one_reattached_failure_makes_one_recovery_decision() {
    use crystal_ipc::{accept_server_handshake, encode_token_hex, write_frame};
    use std::net::TcpListener;

    for (presign, reason, exit) in [
        (true, "Background sign-in failed", 1),
        (false, "FFXI-4001", 1),
        (false, "Game crash", 0),
    ] {
        let dir = TestDir::new("single-host-exit");
        let mut engine = new_seeded_for_test(&dir);
        engine.config.settings.auto_relaunch_crashes = true;
        engine.config.settings.offer_relaunch = true;
        let id = engine.config.accounts[0].id.clone();
        let live = engine.sessions.entry(id.clone()).or_default();
        live.pre_signing_in = presign;
        live.lamp = if presign {
            AccountLamp::Working
        } else {
            AccountLamp::Game
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = [0x66; 32];
        let host = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            accept_server_handshake(&mut stream, &token).unwrap();
            let failure = if exit == 0 {
                HostEvent::CrashNotice {
                    summary: reason.into(),
                    dump_path: None,
                }
            } else {
                HostEvent::FatalError {
                    message: reason.into(),
                }
            };
            write_frame(&mut stream, &failure).unwrap();
            write_frame(
                &mut stream,
                &HostEvent::Stage(RuntimeStage::Exited { code: exit }),
            )
            .unwrap();
        });
        reattach_mock(&engine, &id, "Main", port, &encode_token_hex(&token));
        host.join().unwrap();

        // Close the fixture's sender. Wait for the worker to finish so we also
        // catch a second terminal event arriving on a different UI tick.
        engine.supervisor = Supervisor::new(PathBuf::new(), LogRing::default()).0;
        let (tx, rx) = mpsc::channel();
        let events = std::mem::replace(&mut engine.evt_rx, rx);
        loop {
            match events.recv_timeout(TIMEOUT) {
                Ok(event) => tx.send(event).unwrap(),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("host did not finish"),
            }
        }
        engine.poll_host_events(false);
        assert!(engine.sessions[&id].status_text.contains(reason));
        if presign {
            assert!(engine.pending_crash_relaunches.is_empty());
            assert!(engine.crashed.is_empty());
        } else {
            assert_eq!(engine.crashed.len(), 1);
            assert!(engine.crashed[0].reason.contains(reason));
            assert_eq!(engine.crashed[0].relaunch_in_secs, Some(5));
            assert_eq!(
                engine.sessions[&id].disconnect_backoff_streak,
                u8::from(exit == 1)
            );
        }
    }
}

#[test]
fn bulk_shutdown_includes_attached_error_without_changing_running_games() {
    let dir = TestDir::new("bulk-shutdown");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.settings.close_games_instantly = false;
    let game = engine.config.accounts[0].id.clone();
    let error = engine.config.accounts[1].id.clone();
    let (game_rx, game_thread) = attach_mock_host(&engine, &game, 0x62, 2);
    let (error_rx, error_thread) = attach_mock_host(&engine, &error, 0x63, 2);
    engine.sessions.entry(game.clone()).or_default().lamp = AccountLamp::Game;
    engine.sessions.entry(error.clone()).or_default().lamp = AccountLamp::Error;
    let current = engine.sessions.get_mut(&game).unwrap();
    current.attached_hook = Some((HookLayer::Windower4, Some("Shared".into())));
    current.host_wrapper = GraphicsWrapper::XIris;
    engine.config.accounts[0].hook = HookLayer::Vanilla;
    assert_eq!(engine.running_account_indices(), [0]);
    let snap = engine.snapshot();
    assert_eq!(snap.running_count, 1);
    assert_eq!(snap.accounts[0].hook, HookLayer::Vanilla);
    assert_eq!(snap.accounts[0].launched_with, Some((HookLayer::Windower4, GraphicsWrapper::XIris)));
    assert_eq!(snap.accounts[1].launched_with, None);
    assert_eq!(snap.shutdown_all.count, 2);
    assert!(snap.accounts[1].can_shutdown);
    assert!(!snap.accounts[1].shutting_down);
    assert!(!snap.shutdown_all.all_pending);

    engine.dispatch(EngineAction::ShutdownRunning);
    assert_eq!(game_rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::Shutdown);
    assert_eq!(error_rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::Shutdown);
    let snap = engine.snapshot();
    assert!(snap.accounts[1].shutting_down);
    assert!(snap.shutdown_all.all_pending);
    assert_eq!(snap.shutdown_all.count, 2);
    assert_eq!(engine.running_account_indices(), [0]);
    engine.dispatch(EngineAction::ShutdownRunning);
    for rx in [game_rx, error_rx] {
        assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::ForceTerminate);
    }
    game_thread.join().unwrap();
    error_thread.join().unwrap();
    assert_eq!(engine.snapshot().shutdown_all.count, 0);
}

#[test]
fn mixed_shutdown_and_tray_never_force_pending_games() {
    let dir = TestDir::new("shutdown-picked");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.accounts[0].checked = true;
    engine.config.accounts[1].checked = false;
    let picked = engine.config.accounts[0].id.clone();
    let other = engine.config.accounts[1].id.clone();
    let (picked_rx, picked_thread) = attach_mock_host(&engine, &picked, 0x64, 2);
    let (other_rx, other_thread) = attach_mock_host(&engine, &other, 0x65, 2);
    for id in [&picked, &other] {
        engine.sessions.entry(id.clone()).or_default().lamp = AccountLamp::Error;
    }
    let snap = engine.snapshot();
    assert_eq!(snap.running_count, 0);
    assert_eq!(snap.shutdown_all.count, 2);
    assert_eq!(snap.shutdown_picked.count, 1);

    engine.dispatch(EngineAction::ShutdownPicked);
    assert_eq!(picked_rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::Shutdown);
    assert!(!engine.sessions[&other].shutdown_requested);
    let snap = engine.snapshot();
    assert!(snap.shutdown_picked.all_pending);
    assert!(!snap.shutdown_all.all_pending);
    engine.dispatch(EngineAction::ShutdownRunning);
    assert_eq!(other_rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::Shutdown);
    engine.dispatch(EngineAction::ShutdownFromTray);
    let snap = engine.snapshot();
    assert_eq!(snap.shutdown_all.count, 2);
    assert!(snap.shutdown_all.all_pending);
    assert_eq!(snap.shutdown_picked.count, 1);
    engine.dispatch(EngineAction::ShutdownPicked);
    assert_eq!(picked_rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::ForceTerminate);
    assert_eq!(engine.snapshot().shutdown_all.count, 1);
    engine.dispatch(EngineAction::ShutdownRunning);
    assert_eq!(other_rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::ForceTerminate);
    picked_thread.join().unwrap();
    other_thread.join().unwrap();
}

#[test]
fn instant_shutdown_reaches_eleven_mixed_hosts_on_first_click() {
    let dir = TestDir::new("shutdown-instant");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.settings.close_games_instantly = true;
    let mut hosts = Vec::new();
    for idx in 0..11 {
        if engine.config.accounts.len() <= idx {
            engine.add_starter_retail_account();
        }
        let id = engine.config.accounts[idx].id.clone();
        hosts.push(attach_mock_host(&engine, &id, 0x70 + idx as u8, 1));
        engine.sessions.entry(id).or_default().lamp = if idx % 2 == 0 {
            AccountLamp::Error
        } else {
            AccountLamp::Game
        };
    }
    assert_eq!(engine.snapshot().shutdown_all.count, 11);
    engine.dispatch(EngineAction::ShutdownRunning);
    for (rx, host) in hosts {
        assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::ForceTerminate);
        host.join().unwrap();
    }
    assert_eq!(engine.snapshot().shutdown_all.count, 0);
}

#[test]
fn changing_only_a_display_name_keeps_the_original_sign_in() {
    let dir = TestDir::new("rename-during-game");
    let mut engine = new_seeded_for_test(&dir);
    let acc = engine.config.accounts[0].clone();
    let (rx, host) = attach_mock_host(&engine, &acc.id, 0x75, 1);
    let session = engine.sessions.entry(acc.id.clone()).or_default();
    session.lamp = AccountLamp::Game;
    engine.update_account_identity(
        0,
        "Other name".into(),
        acc.pol_id,
        acc.install_id,
        acc.target,
    );
    assert!(!engine.sessions[&acc.id].sign_out_after_game);

    let (events, receiver) = mpsc::channel();
    engine.evt_rx = receiver;
    events
        .send(SessionEvent {
            account_id: acc.id.clone(),
            event: HostEvent::Stage(RuntimeStage::SignedIn),
        })
        .unwrap();
    engine.poll_host_events(false);
    assert!(engine.sessions[&acc.id].signed_in);
    assert_eq!(
        rx.recv_timeout(TIMEOUT).unwrap(),
        HostCommand::ReadFriendRoster
    );
    host.join().unwrap();
}

#[test]
fn changed_identity_discards_keep_signed_in_only_after_the_game_returns() {
    let dir = TestDir::new("identity-during-game");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.settings.keep_signed_in = true;
    let acc = engine.config.accounts[0].clone();
    let (rx, host) = attach_mock_host(&engine, &acc.id, 0x74, 2);
    let session = engine.sessions.entry(acc.id.clone()).or_default();
    session.lamp = AccountLamp::Game;
    session.reattach_port = Some(4567);
    session.attached_hook = Some((HookLayer::Windower4, None));
    engine.update_account_identity(0, acc.name, "TEST9999".into(), acc.install_id, acc.target);
    assert_eq!(engine.sessions[&acc.id].lamp, AccountLamp::Game);

    // Only the decision to retire the login, not an account identifier, is
    // needed alongside the existing reattachment metadata.
    let records: Vec<super::super::types::LiveSessionRecord> =
        serde_json::from_slice(&std::fs::read(engine.live_sessions_path()).unwrap()).unwrap();
    assert!(records[0].sign_out_after_game);
    assert!(!records[0].signed_in);

    // Changing a future login must not interrupt the player.
    let marker = HostCommand::SetMuteInBackground { enabled: true };
    engine.supervisor.send(&acc.id, marker.clone()).unwrap();
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), marker);

    let (events, receiver) = mpsc::channel();
    engine.evt_rx = receiver;
    events
        .send(SessionEvent {
            account_id: acc.id.clone(),
            event: HostEvent::Stage(RuntimeStage::SignedIn),
        })
        .unwrap();
    engine.poll_host_events(false);
    assert!(!engine.sessions[&acc.id].signed_in);
    assert_eq!(engine.sessions[&acc.id].lamp, AccountLamp::Ready);
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::SignOut);
    assert!(!engine.live_sessions_path().is_file());
    host.join().unwrap();
}

#[test]
fn reattached_disconnect_can_still_be_forced_while_signing_out() {
    let dir = TestDir::new("shutdown-disconnected");
    let mut engine = new_seeded_for_test(&dir);
    let id = engine.config.accounts[0].id.clone();
    let (rx, host) = attach_mock_host(&engine, &id, 0x68, 2);
    let session = engine.sessions.entry(id.clone()).or_default();
    session.reattached = true;
    session.lamp = AccountLamp::Game;
    let (events, receiver) = mpsc::channel();
    engine.evt_rx = receiver;
    let stage = |engine: &mut Engine, stage| {
        events.send(SessionEvent {
            account_id: id.clone(),
            event: HostEvent::Stage(stage),
        }).unwrap();
        engine.poll_host_events(false);
    };
    stage(&mut engine, RuntimeStage::Disconnected);
    assert_eq!(engine.sessions[&id].lamp, AccountLamp::Error);
    engine.dispatch(EngineAction::ShutdownRunning);
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::Shutdown);
    stage(&mut engine, RuntimeStage::SigningOut);
    let snap = engine.snapshot();
    assert_eq!(snap.running_count, 0);
    assert!(snap.shutdown_all.all_pending);
    assert!(snap.accounts[0].shutting_down);
    engine.dispatch(EngineAction::ShutdownRunning);
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::ForceTerminate);
    host.join().unwrap();
}

#[test]
fn bulk_shutdown_skips_idle_login_unrelated_and_detached_sessions() {
    let dir = TestDir::new("shutdown-idle");
    let mut engine = new_seeded_for_test(&dir);
    let id = engine.config.accounts[0].id.clone();
    let stale = engine.config.accounts[1].id.clone();
    let attached = attach_mock_host(&engine, &id, 0x69, 1);
    let unrelated = attach_mock_host(&engine, "unlisted", 0x6a, 1);
    engine.sessions.entry("unlisted".into()).or_default().lamp = AccountLamp::Error;
    let orphan = engine.sessions.entry(stale.clone()).or_default();
    orphan.lamp = AccountLamp::Error;
    orphan.reattached = true;
    orphan.telemetry.frame_count = 42;
    orphan.host_pid = u32::MAX;
    let missing = engine.config.accounts[2].id.clone();
    engine.sessions.entry(missing.clone()).or_default().lamp = AccountLamp::Game;

    let error = LiveSession { lamp: AccountLamp::Error, ..LiveSession::default() };
    for idle in [
        LiveSession::default(),
        LiveSession { lamp: AccountLamp::SignedIn, signed_in: true, ..LiveSession::default() },
        LiveSession { lamp: AccountLamp::Working, pre_signing_in: true, ..LiveSession::default() },
        LiveSession { lamp: AccountLamp::Code, needs_otp: true, ..LiveSession::default() },
        LiveSession { parked: true, ..error.clone() },
        LiveSession { signed_in: true, ..error.clone() },
        LiveSession { pre_signing_in: true, ..error.clone() },
        LiveSession { needs_otp: true, ..error.clone() },
        LiveSession { external_live: true, ..error },
    ] {
        engine.sessions.insert(id.clone(), idle);
        let snap = engine.snapshot();
        assert_eq!(snap.shutdown_all.count, 0);
        assert!(snap.accounts.iter().all(|a| !a.can_shutdown && !a.shutting_down));
        engine.dispatch(EngineAction::ShutdownRunning);
        assert!(!engine.sessions[&id].shutdown_requested);
        assert!(!engine.sessions[&stale].shutdown_requested);
        assert_eq!(engine.sessions[&missing].lamp, AccountLamp::Game);
    }
    // The explicit cleanup command must be first on both sockets.
    for (name, (rx, host)) in [(id.as_str(), attached), ("unlisted", unrelated)] {
        assert!(engine.supervisor.detach_and_sign_out(name));
        assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::SignOut);
        host.join().unwrap();
    }
}

#[test]
fn deleting_a_profile_cannot_stop_a_running_or_disconnected_game() {
    let dir = TestDir::new("delete-live-game");
    let mut engine = new_seeded_for_test(&dir);
    let id = engine.config.accounts[0].id.clone();
    let (rx, host) = attach_mock_host(&engine, &id, 0x78, 1);
    for state in [AccountLamp::Game, AccountLamp::Working, AccountLamp::Error] {
        let live = engine.sessions.entry(id.clone()).or_default();
        live.lamp = state;
        live.attached_hook = Some((HookLayer::Windower4, None));
        engine.dispatch(EngineAction::RemoveAccount(0));
        assert_eq!(engine.config.accounts[0].id, id);
        assert!(engine.supervisor.has_host(&id));
        assert_eq!(engine.sessions[&id].lamp, state);
    }

    // Once the game has returned to idle PlayOnline, normal removal signs it out.
    let live = engine.sessions.get_mut(&id).unwrap();
    live.lamp = AccountLamp::SignedIn;
    live.signed_in = true;
    engine.dispatch(EngineAction::RemoveAccount(0));
    assert!(engine.config.accounts.iter().all(|a| a.id != id));
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::SignOut);
    host.join().unwrap();
}

#[test]
fn login_only_sign_out_does_not_turn_into_a_force_shutdown_target() {
    let dir = TestDir::new("shutdown-login");
    let mut engine = new_seeded_for_test(&dir);
    let id = engine.config.accounts[0].id.clone();
    let (rx, host) = attach_mock_host(&engine, &id, 0x6d, 2);
    let session = engine.sessions.entry(id.clone()).or_default();
    session.lamp = AccountLamp::SignedIn;
    session.signed_in = true;
    engine.dispatch(EngineAction::SignOutOne(0));
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::SignOut);
    let (events, receiver) = mpsc::channel();
    engine.evt_rx = receiver;
    events.send(SessionEvent {
        account_id: id.clone(),
        event: HostEvent::Stage(RuntimeStage::SigningOut),
    }).unwrap();
    engine.poll_host_events(false);
    assert_eq!(engine.snapshot().shutdown_all.count, 0);
    engine.dispatch(EngineAction::ShutdownRunning);
    assert!(engine.supervisor.detach_and_sign_out(&id));
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::SignOut);
    host.join().unwrap();
}

#[test]
fn quit_with_games_closes_attached_error_but_idle_cleanup_leaves_it_alone() {
    let dir = TestDir::new("shutdown-quit");
    let mut engine = new_seeded_for_test(&dir);
    let error = engine.config.accounts[0].id.clone();
    let login = engine.config.accounts[1].id.clone();
    let (error_rx, error_thread) = attach_mock_host(&engine, &error, 0x6b, 1);
    let (login_rx, login_thread) = attach_mock_host(&engine, &login, 0x6c, 1);
    engine.sessions.entry(error.clone()).or_default().lamp = AccountLamp::Error;
    let standby = engine.sessions.entry(login.clone()).or_default();
    standby.lamp = AccountLamp::SignedIn;
    standby.signed_in = true;

    engine.shutdown_idle_hosts();
    assert_eq!(login_rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::SignOut);
    assert!(engine.supervisor.has_host(&error));
    assert!(!engine.sessions[&error].shutdown_requested);
    assert_eq!(engine.snapshot().shutdown_all.count, 1);
    engine.shutdown_running_hosts_and_wait();
    assert_eq!(error_rx.recv_timeout(TIMEOUT).unwrap(), HostCommand::Shutdown);
    assert_eq!(engine.snapshot().shutdown_all.count, 0);
    error_thread.join().unwrap();
    login_thread.join().unwrap();
}

#[test]
fn external_window_with_unique_sibling_name_does_not_block_a_prefix_profile() {
    use crate::discovery::external_probe;
    let dir = TestDir::new("external-prefix");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.accounts[0].name = "Main".into();
    engine.config.accounts[1].name = "Main-Alt".into();
    for acc in &mut engine.config.accounts {
        acc.pol_id.clear();
    }
    let probe =
        |engine: &Engine, idx: usize, windows: &[(u64, u32, &str)], started: Option<u64>| {
            let acc = &engine.config.accounts[idx];
            external_probe(
                windows,
                &acc.name,
                |_| started,
                |window, title| engine.external_sibling(acc, window, title),
            )
        };
    let alt = (42, u32::MAX, " MAIN-Alt ");
    let main = (43, u32::MAX - 1, "Main");
    assert!(!probe(&engine, 0, &[alt], Some(123)).detected);
    let pin = probe(&engine, 1, &[alt], Some(123)).window.unwrap();
    for (matches, start) in [
        (vec![alt], None),
        (vec![alt, main], Some(123)),
        (vec![alt, alt], Some(123)),
        (vec![(42, u32::MAX, "Main-Other")], Some(123)),
        (vec![(42, u32::MAX, "")], Some(123)),
    ] {
        let result = probe(&engine, 0, &matches, start);
        assert!(result.detected && result.window.is_none());
    }
    engine.config.accounts[2].name = "Main-ALT".into();
    assert!(probe(&engine, 0, &[alt], Some(123)).detected);
    engine.config.accounts[2].name = "Other".into();
    engine.config.accounts[0].pol_id = "SAME".into();
    engine.config.accounts[1].pol_id = "same".into();
    assert!(probe(&engine, 0, &[alt], Some(123)).detected);

    // Zoning must not transfer a known game to a newly matching profile.
    let id = engine.config.accounts[1].id.clone();
    let s = engine.sessions.entry(id).or_default();
    s.external_live = true;
    s.external_window = Some(pin);
    let renamed = probe(&engine, 0, &[(alt.0, alt.1, "Main")], Some(123));
    assert!(renamed.detected && renamed.window.is_none());
}

#[test]
fn external_window_unknown_or_duplicate_never_becomes_a_shutdown_target() {
    let dir = TestDir::new("external-window");
    let mut engine = new_seeded_for_test(&dir);
    let id = engine.config.accounts[0].id.clone();
    let window = crate::discovery::ExternalWindow {
        id: 19,
        pid: 20,
        started: 21,
    };
    engine.config.settings.close_games_instantly = false;
    engine.config.accounts[0].checked = true;
    let session = engine.sessions.entry(id.clone()).or_default();
    session.lamp = AccountLamp::Game;
    session.external_live = true;
    assert_eq!(engine.snapshot().shutdown_all.count, 0);
    engine.sessions.get_mut(&id).unwrap().external_window = Some(window);
    assert_eq!(engine.snapshot().shutdown_all.count, 1);
    engine.config.accounts[1].name = " mAIN ".into();
    for instant in [false, true] {
        engine.config.settings.close_games_instantly = instant;
        let snap = engine.snapshot();
        assert!(!snap.accounts[0].can_shutdown);
        assert!(snap.accounts[0].status_text.contains("/shutdown"));
        assert_eq!(snap.shutdown_all.count, 0);
        assert_eq!(snap.shutdown_picked.count, 0);
        engine.dispatch(EngineAction::ShutdownOne(0));
        let session = &engine.sessions[&id];
        assert!(session.external_live && session.external_manual);
        assert!(!session.shutdown_requested);
        assert_eq!(session.lamp, AccountLamp::Game);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn external_window_lost_before_dispatch_never_grants_force_or_reports_ready() {
    let dir = TestDir::new("external-window-missing");
    let mut engine = new_seeded_for_test(&dir);
    engine.linux_compositor = None;
    let id = engine.config.accounts[0].id.clone();
    let session = engine.sessions.entry(id.clone()).or_default();
    session.lamp = AccountLamp::Game;
    session.external_live = true;
    session.external_window = Some(crate::discovery::ExternalWindow {
        id: 7,
        pid: 8,
        started: 9,
    });
    engine.config.settings.close_games_instantly = true;
    assert_eq!(engine.snapshot().shutdown_all.count, 0);
    engine.config.settings.close_games_instantly = false;
    engine.sessions.get_mut(&id).unwrap().shutdown_requested = true;
    assert_eq!(engine.snapshot().shutdown_all.count, 0);
    engine.sessions.get_mut(&id).unwrap().shutdown_requested = false;
    assert_eq!(engine.snapshot().shutdown_all.count, 1);
    engine.dispatch(EngineAction::ShutdownOne(0));
    let s = &engine.sessions[&id];
    assert!(s.external_live && s.external_manual);
    assert!(!s.shutdown_requested);
    assert_eq!(s.lamp, AccountLamp::Game);
    assert_eq!(engine.snapshot().shutdown_all.count, 0);
}

#[cfg(target_os = "linux")]
#[test]
fn close_dialog_lost_external_window_disarms_autoquit() {
    let dir = TestDir::new("close-dialog-external");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.settings.close_games_instantly = false;
    // Detection was valid at render. No compositor remains to confirm the
    // original window when Close games & quit is pressed.
    engine.linux_compositor = None;
    let id = engine.config.accounts[0].id.clone();
    let live = engine.sessions.entry(id.clone()).or_default();
    live.lamp = AccountLamp::Game;
    live.external_live = true;
    live.external_window = Some(crate::discovery::ExternalWindow {
        id: 7,
        pid: 8,
        started: 9,
    });
    let snap = engine.snapshot();
    assert_eq!(snap.shutdown_all.count, 1);
    assert!(snap.accounts[0].can_shutdown);

    let games = engine.begin_game_quit();
    let live = &engine.sessions[&id];
    assert!(live.external_manual && !live.shutdown_requested);
    let games = games.expect("the close prompt must wait for verified external games");
    assert_eq!(games, [id]);
    assert_eq!(engine.pending_quit_games(&games), None);
    assert_eq!(engine.snapshot().shutdown_all.count, 0);
}

#[test]
fn close_dialog_scope_changes_for_another_game_or_a_reused_window() {
    let dir = TestDir::new("close-dialog-scope");
    let mut engine = new_seeded_for_test(&dir);
    engine.config.settings.close_games_instantly = false;
    let first = engine.config.accounts[0].id.clone();
    let second = engine.config.accounts[1].id.clone();
    let live = engine.sessions.entry(first.clone()).or_default();
    live.lamp = AccountLamp::Game;
    live.external_live = true;
    live.external_window = Some(crate::discovery::ExternalWindow {
        id: 7,
        pid: 8,
        started: 9,
    });
    let displayed = engine.game_quit_scope();
    engine.sessions.entry(second.clone()).or_default().lamp = AccountLamp::Working;
    assert_ne!(displayed, engine.game_quit_scope());
    engine.sessions.remove(&second);
    assert_eq!(displayed, engine.game_quit_scope());
    let live = engine.sessions.get_mut(&first).unwrap();
    live.external_window.as_mut().unwrap().started += 1;
    assert_ne!(displayed, engine.game_quit_scope());
    assert!(!engine.sessions[&first].shutdown_requested);
}
