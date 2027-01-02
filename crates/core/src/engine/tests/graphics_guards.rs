use super::*;
use std::fs;

#[test]
fn private_authentication_reserves_only_the_selected_wrapper() {
    let data = TestDir::new("wrapper-private-auth");
    let mut engine = new_seeded_for_test(&data);
    for (wrapper, other) in [
        (GraphicsWrapper::DgVoodoo2, GraphicsWrapper::XIris),
        (GraphicsWrapper::XIris, GraphicsWrapper::DgVoodoo2),
    ] {
        let session = engine.sessions.entry("private".into()).or_default();
        session.begin_private_launch(wrapper);
        assert!(engine.stop_and_wait_idle_hosts_for_wrapper(other, "other"));
        assert!(!engine.stop_and_wait_idle_hosts_for_wrapper(wrapper, "selected"));
        assert_eq!(engine.sessions["private"].lamp, AccountLamp::Working);
        assert_eq!(engine.sessions["private"].host_wrapper, wrapper);
    }
}

#[test]
fn changing_a_wrapper_waits_for_play_and_stops_only_matching_idle_hosts() {
    let data = TestDir::new("wrapper-pending-start");
    let mut engine = new_seeded_for_test(&data);
    let dg = GraphicsWrapper::DgVoodoo2;
    let idle = engine.sessions.entry("idle".into()).or_default();
    idle.host_wrapper = dg;
    idle.parked = true;
    let other = engine.sessions.entry("other".into()).or_default();
    other.host_wrapper = GraphicsWrapper::XIris;
    other.parked = true;
    let pending = engine.sessions.entry("main".into()).or_default();
    pending.host_wrapper = dg;
    pending.lamp = AccountLamp::Code;
    pending.pending_start_after_signin = true;
    assert!(!engine.stop_and_wait_idle_hosts_for_wrapper(dg, "dgVoodoo2"));
    assert!(engine.sessions["idle"].parked);
    let session = engine.sessions.get_mut("main").unwrap();
    session.pending_start_after_signin = false;
    session.lamp = AccountLamp::Game;
    assert!(!engine.stop_and_wait_idle_hosts_for_wrapper(dg, "dgVoodoo2"));
    assert!(engine.sessions["idle"].parked);
    engine.sessions.remove("main");
    let error = engine.sessions.entry("previous".into()).or_default();
    error.lamp = AccountLamp::Error;
    error.host_wrapper = dg;
    error.status_text = "No connection".into();
    assert!(engine.stop_and_wait_idle_hosts_for_wrapper(dg, "dgVoodoo2"));
    assert!(!engine.sessions["idle"].parked);
    assert!(engine.sessions["other"].parked);
    assert_eq!(engine.sessions["previous"].status_text, "No connection");
    assert_eq!(engine.sessions["previous"].lamp, AccountLamp::Error);
}

#[test]
fn wrapper_changes_leave_attached_error_windows_alone() {
    let data = TestDir::new("wrapper-attached-error");
    let mut engine = new_seeded_for_test(&data);
    let id = engine.config.accounts[0].id.clone();
    let (commands, host) = super::b5_fixes::attach_mock_host(&engine, &id, 0x57, 1);
    let game = engine.sessions.entry(id.clone()).or_default();
    game.host_wrapper = GraphicsWrapper::DgVoodoo2;
    game.lamp = AccountLamp::Error;
    assert!(engine.reshade_in_use(GraphicsWrapper::DgVoodoo2));
    assert!(!engine.reshade_in_use(GraphicsWrapper::XIris));
    assert!(!engine.stop_and_wait_idle_hosts_for_wrapper(GraphicsWrapper::DgVoodoo2, "dgVoodoo2"));
    engine
        .supervisor
        .send(&id, HostCommand::FocusWindow)
        .unwrap();
    assert_eq!(
        commands.recv_timeout(Duration::from_secs(2)).unwrap(),
        HostCommand::FocusWindow
    );
    host.join().unwrap();
}

#[test]
fn dgvoodoo_setup_blocks_late_picker_reset_and_remove_until_finished() {
    let data = TestDir::new("wrapper-busy");
    let dir = graphics::dgvoodoo_dir(&data);
    fs::create_dir_all(&dir).unwrap();
    let conf = dir.join("dgVoodoo.conf");
    let custom = data.join("chosen.conf");
    fs::write(&conf, "; player settings").unwrap();
    fs::write(&custom, "; import").unwrap();
    fs::write(dir.join("dgVoodoo.default.conf"), "; baseline").unwrap();
    fs::write(dir.join("D3D8.dll"), "renderer").unwrap();
    let mut engine = new_seeded_for_test(&data);
    engine.dg_job = Some(DgVoodooProgress {
        active: true,
        step: String::new(),
        percent: 50,
        error: None,
    });
    engine.dispatch(EngineAction::SetDgVoodooConfig(Some(custom.clone())));
    assert_eq!(fs::read(&conf).unwrap(), b"; player settings");
    engine.dispatch(EngineAction::SetDgVoodooConfig(None));
    assert_eq!(fs::read(&conf).unwrap(), b"; player settings");
    engine.dispatch(EngineAction::RemoveDgVoodoo);
    assert_eq!(fs::read(dir.join("D3D8.dll")).unwrap(), b"renderer");
    assert!(engine.dg_job.as_ref().unwrap().active);
    engine.dg_job.as_mut().unwrap().active = false;
    engine.dispatch(EngineAction::SetDgVoodooConfig(Some(custom)));
    assert_eq!(fs::read(&conf).unwrap(), b"; import");
    engine.dispatch(EngineAction::SetDgVoodooConfig(None));
    assert_eq!(fs::read(&conf).unwrap(), b"; baseline");
}
