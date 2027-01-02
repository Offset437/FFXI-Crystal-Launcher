use super::*;
use crate::config::Installation;
use crate::lsb::{
    KnownServers, LSB_OP_CHANGE_PASSWORD, LSB_OP_CREATE_ACCOUNT, LSB_OP_LOGIN,
    LSB_RES_CHANGE_PASSWORD_SUCCESS, LSB_RES_CREATE_SUCCESS, LSB_RES_LOGIN_SUCCESS,
};
use crate::lsb_json::parse_auth_json;
use crystal_ipc::{GraphicsWrapper, HookLayer, Region};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn add_lsb_test_account(
    engine: &mut Engine,
    host: &str,
    auth_port: u16,
    data_port: u16,
    view_port: u16,
    tls: bool,
) -> String {
    if !engine.config.installations.iter().any(|i| i.id == "lsb-inst") {
        engine.config.installations.push(Installation {
            id: "lsb-inst".into(),
            name: "Private FFXI".into(),
            region: Region::Us,
            ffxi_dir: engine.data_dir.join("FFXI").to_string_lossy().into_owned(),
            pol_dir: engine.data_dir.join("POL").to_string_lossy().into_owned(),
            patch_locked: true,
            wrapper: GraphicsWrapper::Native,
            wine_prefix: None,
            proton_path: None,
        });
    }
    let inst_id = "lsb-inst".to_string();
    let acc_id = "lsb-acc-1".to_string();
    engine.dispatch(EngineAction::AddAccount(Box::new(AccountProfile {
        id: acc_id.clone(),
        name: "BahamutPriv".into(),
        pol_id: String::new(),
        install_id: inst_id,
        target: ServerTarget::LandSandBoat {
            name: "PrivateXI".into(),
            host: host.into(),
            auth_port,
            data_port,
            view_port,
            tls,
            hairpin: true,
            fingerprint_sha256: None,
        },
        hook: HookLayer::Vanilla,
        windower_profile: None,
        windower_path: None,
        ashita_ini: None,
        eco: EcoMode::Full,
        asset_pool: None,
        mute_in_background: false,
        auto_login_slot: Some(1),
        pre_sign_in: None,
        prevent_idle_priority: true,
        block_unfocused_pad: false,
        checked: true,
        portrait: None,
        virtual_config: VirtualGameConfig::default(),
        playtime_secs: 0,
        sessions_count: 0,
        last_played: None,
    })));
    acc_id
}

fn read_json_req(stream: &mut std::net::TcpStream) -> Vec<u8> {
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.contains(&b'}') {
            break;
        }
    }
    buf
}

#[test]
fn create_account_and_change_password_update_vault_and_fallback_in_privacy_mode() {
    check_account_updates(false);
}

#[test]
fn locked_vault_describes_session_only_account_updates() {
    check_account_updates(true);
}

fn check_account_updates(locked: bool) {
    let dir = TestDir::new("lsb-account-ops");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let auth_port = listener.local_addr().unwrap().port();

    let server = thread::spawn(move || {
        // 1. Expect JSON CreateAccount (0x20) — or legacy binary probe followed by JSON upgrade
        let (mut s1, _) = listener.accept().unwrap();
        let mut first = [0u8; 1];
        s1.read_exact(&mut first).unwrap();
        let req1 = if first[0] != b'{' {
            let mut rest = [0u8; 32];
            s1.read_exact(&mut rest).unwrap();
            assert_eq!(rest[31], LSB_OP_CREATE_ACCOUNT);
            s1.write_all(b"{\"result\":5}").unwrap();
            drop(s1);
            let (mut s1_json, _) = listener.accept().unwrap();
            let raw = read_json_req(&mut s1_json);
            s1_json
                .write_all(format!("{{\"result\":{LSB_RES_CREATE_SUCCESS}}}").as_bytes())
                .unwrap();
            raw
        } else {
            let mut raw = vec![b'{'];
            raw.extend_from_slice(&read_json_req(&mut s1));
            s1.write_all(format!("{{\"result\":{LSB_RES_CREATE_SUCCESS}}}").as_bytes())
                .unwrap();
            raw
        };
        let req1_str = String::from_utf8(req1).unwrap();
        assert!(req1_str.contains(&format!("\"command\":{LSB_OP_CREATE_ACCOUNT}")));
        assert!(req1_str.contains("\"username\":\"kupohero\""));
        assert!(req1_str.contains("\"password\":\"InitialPass!1\""));

        // 2. Expect JSON ChangePassword (0x30) using vault fallback username + current_password
        let (mut s2, _) = listener.accept().unwrap();
        let raw2 = String::from_utf8(read_json_req(&mut s2)).unwrap();
        assert!(raw2.contains(&format!("\"command\":{LSB_OP_CHANGE_PASSWORD}")));
        assert!(raw2.contains("\"username\":\"kupohero\""));
        assert!(raw2.contains("\"password\":\"InitialPass!1\""));
        assert!(raw2.contains("\"new_password\":\"RotatedPass!2\""));
        s2.write_all(format!("{{\"result\":{LSB_RES_CHANGE_PASSWORD_SUCCESS}}}").as_bytes())
            .unwrap();
    });

    let mut engine = Engine::new(dir.path().to_path_buf(), PathBuf::from("nonexistent-pol.exe"));
    let acc_id = add_lsb_test_account(&mut engine, "127.0.0.1", auth_port, 54230, 54001, false);
    if locked {
        engine.vault.access_error = Some("Test keyring locked".into());
    }

    engine.dispatch(EngineAction::CreateLsbAccount {
        account_id: acc_id.clone(),
        username: "kupohero".into(),
        password: "InitialPass!1".into(),
    });
    assert!(engine.any_working());
    assert!(engine.snapshot().lsb_op_status.as_ref().unwrap().busy);

    let deadline = Instant::now() + Duration::from_secs(3);
    while engine.snapshot().lsb_op_status.as_ref().unwrap().busy && Instant::now() < deadline {
        let _ = engine.poll_events();
        thread::sleep(Duration::from_millis(10));
    }
    let st1 = engine.snapshot().lsb_op_status.unwrap();
    assert!(st1.ok, "CreateLsbAccount failed: {}", st1.message);
    if locked {
        assert!(st1.message.contains("session only") && engine.vault.status(&acc_id).pending);
    }
    let saved1 = engine.vault.get(&acc_id).expect("credentials saved to vault");
    assert_eq!(saved1.lsb_username, "kupohero");
    assert_eq!(saved1.lsb_password, "InitialPass!1");

    // Turn Privacy Mode ON and dispatch ChangeLsbPassword with empty/masked fields -> must fall back to vault!
    engine.dispatch(EngineAction::TogglePrivacy);
    engine.dispatch(EngineAction::ChangeLsbPassword {
        account_id: acc_id.clone(),
        username: String::new(),
        current_password: "••••••••".into(),
        new_password: "RotatedPass!2".into(),
    });
    let deadline2 = Instant::now() + Duration::from_secs(3);
    while engine.snapshot().lsb_op_status.as_ref().unwrap().busy && Instant::now() < deadline2 {
        let _ = engine.poll_events();
        thread::sleep(Duration::from_millis(10));
    }
    let st2 = engine.snapshot().lsb_op_status.unwrap();
    assert!(st2.ok, "ChangeLsbPassword failed: {}", st2.message);
    if locked {
        assert!(st2.message.contains("session only") && engine.vault.status(&acc_id).pending);
    }
    let saved2 = engine.vault.get(&acc_id).unwrap();
    assert_eq!(saved2.lsb_username, "kupohero");
    assert_eq!(saved2.lsb_password, "RotatedPass!2");

    server.join().unwrap();
}

#[test]
fn tofu_fingerprint_populates_and_resets_cleanly_under_privacy_mode() {
    let dir = TestDir::new("lsb-tofu-privacy");
    let fp = "ab12c3d4e5f60718293a4b5c6d7e8f90ab12c3d4e5f60718293a4b5c6d7e8f90";
    let mut known = KnownServers::default();
    let _ = known.verify_tofu("play.private-xi.example", 54231, fp);
    known.save(dir.path()).unwrap();

    let mut engine = Engine::new(dir.path().to_path_buf(), PathBuf::from("nonexistent-pol.exe"));
    let acc_id = add_lsb_test_account(
        &mut engine,
        "play.private-xi.example",
        54231,
        54230,
        54001,
        true,
    );
    let unmasked_snap = engine.snapshot();
    assert!(!unmasked_snap.settings.privacy_mode);
    assert_eq!(unmasked_snap.accounts[0].lsb_cert_fingerprint.as_deref(), Some(fp));

    engine.logs.info(
        "lsb",
        format!(
            "Pinned PrivateXI cert {fp} ({}…{})",
            &fp[..6],
            &fp[fp.len() - 6..]
        ),
    );
    engine.dispatch(EngineAction::TogglePrivacy);

    let snap = engine.snapshot();
    assert!(snap.settings.privacy_mode);
    let view = &snap.accounts[0];
    assert_eq!(
        view.lsb_cert_fingerprint, None,
        "Privacy Mode must hide lsb_cert_fingerprint on AccountView"
    );
    assert!(
        !snap.logs.iter().any(|e| {
            e.message.contains(fp)
                || e.message.contains(&format!("{}…{}", &fp[..6], &fp[fp.len() - 6..]))
                || e.message.contains("PrivateXI")
        }),
        "Privacy Mode must scrub pinned cert fingerprints and LandSandBoat server names from logs"
    );
    if let ServerTarget::LandSandBoat { ref host, .. } = view.target {
        assert_eq!(host, "••••••••");
    } else {
        panic!("expected LandSandBoat target");
    }

    // Reset trust while Privacy Mode is ON -> resolves real host from config, removes pin, scrubs status!
    engine.dispatch(EngineAction::ResetLsbServerTrust {
        account_id: acc_id.clone(),
    });
    let after = engine.snapshot();
    assert_eq!(after.accounts[0].lsb_cert_fingerprint, None);
    let status = after.lsb_op_status.expect("reset trust sets op_status");
    assert!(status.ok && !status.busy);
    assert!(
        !status.message.contains("play.private-xi.example"),
        "Privacy Mode must scrub server hostname in lsb_op_status: {}",
        status.message
    );
    assert!(
        KnownServers::load_or_default(dir.path())
            .get_fingerprint("play.private-xi.example", 54231)
            .is_none()
    );
}

#[test]
fn nonblocking_private_launch_sends_totp_binds_proxy_and_supports_cancel() {
    let dir = TestDir::new("lsb-nonblocking-launch");

    // 1. Slow server to test non-blocking `"Authenticating…"` + immediate cancellation via ShutdownOne
    let slow_auth = TcpListener::bind("127.0.0.1:0").unwrap();
    let slow_port = slow_auth.local_addr().unwrap().port();
    let (hold_tx, hold_rx) = mpsc::channel::<()>();
    let slow_srv = thread::spawn(move || {
        if let Ok((_sock, _)) = slow_auth.accept() {
            let _ = hold_rx.recv_timeout(Duration::from_millis(400));
        }
    });

    let mut engine = Engine::new(dir.path().to_path_buf(), PathBuf::from("nonexistent-pol.exe"));
    let idx = {
        let acc_id = add_lsb_test_account(&mut engine, "127.0.0.1", slow_port, 54230, 54001, false);
        assert_eq!(acc_id, "lsb-acc-1");
        0usize
    };
    engine.dispatch(EngineAction::SaveAccountCredentials {
        idx,
        creds: AccountCredentials {
            se_id: String::new(),
            se_password: String::new(),
            pol_password: String::new(),
            totp_secret: None,
            lsb_totp_secret: Some("JBSWY3DPEHPK3PXP".into()),
            legacy_totp_secret: None,
            lsb_username: "taru1".into(),
            lsb_password: "Secret!123".into(),
        },
    });

    engine.dispatch(EngineAction::LaunchOne(idx));
    let snap_working = engine.snapshot();
    assert_eq!(snap_working.accounts[idx].lamp, AccountLamp::Working);
    assert_eq!(snap_working.accounts[idx].status_text, "Authenticating…");

    engine.dispatch(EngineAction::ShutdownOne(idx));
    let snap_cancelled = engine.snapshot();
    assert_eq!(snap_cancelled.accounts[idx].lamp, AccountLamp::Ready);
    assert_eq!(snap_cancelled.accounts[idx].status_text, "Ready");
    let _ = hold_tx.send(());
    slow_srv.join().unwrap();

    // 2. Full auth (with automatic 6-digit TOTP) + data_port 0xFE bind before host spawn attempt
    let auth_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let auth_port = auth_listener.local_addr().unwrap().port();
    let data_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let data_port = data_listener.local_addr().unwrap().port();
    let (fe_tx, fe_rx) = mpsc::channel::<[u8; 28]>();

    let mock_srv = thread::spawn(move || {
        let (mut sa, _) = auth_listener.accept().unwrap();
        let raw = read_json_req(&mut sa);
        let req_txt = String::from_utf8(raw.clone()).unwrap();
        assert!(req_txt.contains(&format!("\"command\":{LSB_OP_LOGIN}")));
        assert!(req_txt.contains("\"username\":\"taru1\""));
        let parsed = parse_auth_json(&raw);
        let _ = parsed;
        // Verify 6-digit numeric OTP was generated from vaulted totp_secret
        let otp_pos = req_txt.find("\"otp\":\"").expect("otp key present") + 7;
        let otp_val = &req_txt[otp_pos..otp_pos + 6];
        assert!(otp_val.chars().all(|c| c.is_ascii_digit()), "expected 6-digit OTP, got {otp_val}");

        sa.write_all(
            format!(
                "{{\"result\":{LSB_RES_LOGIN_SUCCESS},\"account_id\":4096,\"session_hash\":[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16]}}"
            )
            .as_bytes(),
        )
        .unwrap();

        let (mut sd, _) = data_listener.accept().unwrap();
        let mut fe = [0u8; 28];
        sd.read_exact(&mut fe).unwrap();
        fe_tx.send(fe).unwrap();
    });

    if let ServerTarget::LandSandBoat {
        auth_port: ref mut ap,
        data_port: ref mut dp,
        ..
    } = engine.config.accounts[idx].target
    {
        *ap = auth_port;
        *dp = data_port;
    }

    engine.dispatch(EngineAction::LaunchOne(idx));
    let deadline = Instant::now() + Duration::from_secs(3);
    while engine.snapshot().accounts[idx].status_text == "Authenticating…"
        && Instant::now() < deadline
    {
        let _ = engine.poll_events();
        thread::sleep(Duration::from_millis(10));
    }

    let fe = fe_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(fe[0], 0xFE);
    assert_eq!(&fe[12..28], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    // The missing host is reported separately from authentication and the proxy is dropped.
    assert_eq!(engine.snapshot().accounts[idx].lamp, AccountLamp::Error);
    assert_eq!(engine.snapshot().accounts[idx].status_text, "Crystal host unavailable · see Logs");
    mock_srv.join().unwrap();
}

#[test]
fn missing_private_fields_stop_before_starting_work() {
    let dir = TestDir::new("private-login-required");
    let mut engine = Engine::new(dir.path().to_path_buf(), PathBuf::from("nonexistent-pol.exe"));
    let id = add_lsb_test_account(&mut engine, "127.0.0.1", 1, 2, 3, false);
    let idx = engine.config.accounts.iter().position(|a| a.id == id).unwrap();
    for (user, pass) in [("", ""), ("local", ""), ("", "fixture")] {
        let mut cred = make_creds("official", "fixture", "viewer", Some("JBSWY3DPEHPK3PXP"));
        cred.lsb_username = user.into();
        cred.lsb_password = pass.into();
        engine.vault.set(id.clone(), cred);
        let view = engine.snapshot().accounts[idx].clone();
        assert!(!view.has_saved_credentials && !view.has_totp);
        assert!(view.credentials.has_login(false) && view.credentials.totp);
        engine.start_lsb_private_launch(idx);
        assert_eq!(engine.sessions[&id].status_text, "Save server login first");
        assert!(!engine.cancel_pending_lsb_launch(&id));
        engine.create_lsb_account_action(id.clone(), String::new(), String::new());
        let status = engine.lsb_state.op_status.as_ref().unwrap();
        assert!(!status.busy && !status.ok);
        engine.change_lsb_password_action(id.clone(), "••••••••".into(), "••••••••".into(), "new fixture".into());
        let status = engine.lsb_state.op_status.as_ref().unwrap();
        assert!(!status.busy && !status.ok);
    }
}

#[test]
fn editor_saves_and_clears_only_the_selected_login() {
    let dir = TestDir::new("login-target-scope");
    let mut engine = new_seeded_for_test(&dir);
    let id = engine.config.accounts[0].id.clone();
    let retail = engine.config.accounts[0].target.clone();
    engine.config.accounts[0].pol_id = "TEST0001".into();
    let install = engine.config.accounts[0].install_id.clone();
    let mut original = make_creds("official", "fixture", "viewer", Some("JBSWY3DPEHPK3PXP"));
    original.legacy_totp_secret = Some("JBSWY3DPEHPK3PXP".into());
    engine.vault.set(id.clone(), original);
    let other = add_lsb_test_account(&mut engine, "127.0.0.1", 1, 2, 3, false);
    let private = engine.config.accounts.iter().find(|a| a.id == other).unwrap().target.clone();
    engine.update_account_identity(0, "Main".into(), String::new(), install.clone(), private);
    assert_eq!(engine.config.accounts[0].pol_id, "TEST0001");
    let mut edit = make_creds("ignored", "ignored", "ignored", Some("ignored"));
    edit.lsb_username = " private ".into();
    edit.lsb_password = "server fixture".into();
    edit.lsb_totp_secret = Some("GEZDGNBVGY3TQOJQ".into());
    engine.save_account_credentials(0, edit);
    let saved = engine.vault.get(&id).unwrap();
    assert!(saved.lsb_username == "private" && saved.lsb_password == "server fixture");
    assert!(saved.se_id == "official" && saved.se_password == "fixture" && saved.pol_password == "viewer");
    assert!(saved.totp_secret.as_deref() == Some("JBSWY3DPEHPK3PXP"));
    assert!(saved.lsb_totp_secret.as_deref() == Some("GEZDGNBVGY3TQOJQ"));
    assert!(engine.snapshot().accounts[0].has_totp);

    let mut clear_code = make_creds("", "", "", None);
    clear_code.lsb_totp_secret = Some(String::new());
    engine.save_account_credentials(0, clear_code);
    let status = engine.vault.status(&id);
    assert!(!status.lsb_totp && status.totp);
    assert!(status.has_login(true) && status.has_login(false));
    engine.update_account_identity(0, "Main".into(), "TEST0001".into(), install, retail);
    let mut edit = make_creds("", "retail edit", "", None);
    edit.lsb_password = "ignored".into();
    edit.lsb_totp_secret = Some("JBSWY3DPEHPK3PXP".into());
    engine.save_account_credentials(0, edit);
    let saved = engine.vault.get(&id).unwrap();
    assert!(saved.lsb_password == "server fixture" && saved.lsb_totp_secret.is_none());
    assert!(saved.se_password == "retail edit" && saved.totp_secret.is_some());

    engine.dispatch(EngineAction::ClearAccountCredentialsFor { idx: 0, private: true });
    assert!(engine.vault.status(&id).has_login(false));
    assert!(!engine.vault.status(&id).has_login(true));
    engine.dispatch(EngineAction::ClearAccountCredentials(0));
    let fields = engine.vault.status(&id);
    assert!(fields.legacy_totp && !fields.totp && !fields.lsb_totp);
    assert!(!fields.has_login(false) && !fields.has_login(true));
    engine.dispatch(EngineAction::RemoveAccount(0));
    assert!(engine.vault.get(&id).is_none());
    assert!(CredentialVault::load_or_default(&dir).unwrap().get(&id).is_none());
}

#[test]
fn private_login_is_not_a_retail_saved_login_or_presign() {
    let dir = TestDir::new("private-login-presign");
    let mut engine = new_seeded_for_test(&dir);
    let acc = &mut engine.config.accounts[0];
    acc.pol_id = "TEST0001".into();
    acc.pre_sign_in = Some(true);
    let id = acc.id.clone();
    let mut private = make_creds("", "", "", None);
    private.lsb_username = "test".into();
    private.lsb_password = "fixture".into();
    private.lsb_totp_secret = Some("GEZDGNBVGY3TQOJQ".into());
    engine.vault.set(id, private);
    let view = engine.snapshot().accounts[0].clone();
    assert!(!view.has_saved_credentials && !view.has_totp);
    assert!(view.credentials.has_login(true) && view.credentials.lsb_totp);
    assert!(!engine.account_has_eligible_auto_presign(&engine.config.accounts[0]));
}

#[test]
fn deleting_a_profile_cannot_transfer_its_login_to_a_new_profile() {
    let dir = TestDir::new("delete-account");
    let mut engine = new_seeded_for_test(&dir);
    let stored = make_creds("saved", "retail fixture", "viewer", None);
    engine.vault.set("acct-1", stored.clone());
    engine.vault.save(&dir).unwrap();
    engine.add_starter_retail_account();
    let idx = engine.selected_account;
    let id = engine.config.accounts[idx].id.clone();
    assert_ne!(id, "acct-1");
    assert!(engine.vault.get(&id).is_none());
    engine.save_account_credentials(idx, stored.clone());

    engine.vault.access_error = Some("locked".into());
    engine.dispatch(EngineAction::RemoveAccount(idx));
    assert_eq!(engine.config.accounts[idx].id, id);
    assert_eq!(engine.vault.get(&id), Some(&stored));
    engine.unlock_vault();
    engine.dispatch(EngineAction::RemoveAccount(idx));
    assert!(engine.config.accounts.iter().all(|a| a.id != id));
    let saved = CredentialVault::load_or_default(&dir).unwrap();
    assert!(saved.get(&id).is_none());
    assert_eq!(saved.get("acct-1"), Some(&stored));
    engine.add_starter_retail_account();
    assert!(!engine.snapshot().accounts[engine.selected_account].has_saved_credentials);
}

#[test]
fn discard_partial_login_edits_while_locked_preserves_unseen_and_independent_fields() {
    for private in [false, true] {
        for other in [false, true] {
            let dir = TestDir::new("discard-offline");
            let mut engine = new_seeded_for_test(&dir);
            let mut expected = make_creds("original", "retail", "pol", None);
            expected.lsb_username = "server".into();
            expected.lsb_password = "private".into();
            expected.legacy_totp_secret = Some("inactive fixture".into());
            let mut saved = CredentialVault::default();
            saved.set("main", expected.clone());
            saved.save(&dir).unwrap();
            engine.vault.access_error = Some("locked".into());
            for role in [private, !private]
                .into_iter()
                .take(if other { 2 } else { 1 })
            {
                engine.config.accounts[0].target = if role {
                    engine.config.accounts[2].target.clone()
                } else {
                    ServerTarget::Retail { region: Region::Us }
                };
                let mut edit = AccountCredentials::default();
                if role {
                    edit.lsb_username = "edited".into();
                    if role != private {
                        expected.lsb_username = edit.lsb_username.clone();
                    }
                } else {
                    edit.se_id = "modified".into();
                    if role != private {
                        expected.se_id = edit.se_id.clone();
                    }
                }
                engine.dispatch(EngineAction::SaveAccountCredentials {
                    idx: 0,
                    creds: edit,
                });
            }
            assert!(engine.snapshot().accounts[0].credentials.discard_only);
            engine.dispatch(EngineAction::DiscardLoginEdits { idx: 0, private });
            let status = engine.snapshot().accounts[0].credentials;
            assert_eq!(status.discard_only, other);
            assert_eq!(status.pending, other);
            assert_eq!(status.lsb_username, other && !private);
            assert_eq!(status.se_id, other && private);
            engine.dispatch(EngineAction::UnlockVault);
            assert!(!engine.snapshot().has_pending_sign_ins());
            // A stale discard action must never become a destructive clear after Retry.
            engine.dispatch(EngineAction::DiscardLoginEdits { idx: 0, private });
            assert_eq!(engine.vault.get("main"), Some(&expected));
            assert_eq!(
                CredentialVault::load_or_default(&dir).unwrap().get("main"),
                Some(&expected)
            );
        }
    }
}
