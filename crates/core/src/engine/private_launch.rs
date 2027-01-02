use super::types::{AccountLamp, LsbOpStatus};
use super::Engine;
use crate::companion;
use crate::config::{AccountProfile, Installation};
use crate::lsb::{
    authenticate_lsb, change_lsb_password, create_lsb_account, KnownServers, LsbAccountOpOutcome,
    LsbAuthOutcome, LsbEndpoint, LsbError,
};
use crate::lsb_proxy::{LsbLobbyProxy, LsbProxyConfig};
use crate::util::{unix_now_secs, zeroize_string};
use crystal_ipc::{LaunchSpec, PrivateSessionSpec, ServerTarget};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

struct SecretString(String);
impl SecretString {
    fn new(s: String) -> Self { Self(s) }
    fn as_str(&self) -> &str { &self.0 }
}
impl Drop for SecretString {
    fn drop(&mut self) { zeroize_string(&mut self.0); }
}

struct PreparedLsbLaunch {
    outcome: LsbAuthOutcome,
    proxy: LsbLobbyProxy,
}

#[derive(Clone, Copy)]
enum LsbAccountOpKind { CreateAccount, ChangePassword }

enum LsbWorkerMsg {
    LaunchReady { account_id: String, gen_id: u64, result: Result<PreparedLsbLaunch, LsbError> },
    AccountOpDone { account_id: String, kind: LsbAccountOpKind, saved_username: SecretString, saved_password: SecretString, result: Result<LsbAccountOpOutcome, LsbError> },
}

struct PendingLsbLaunch {
    gen_id: u64, cancel: Arc<AtomicBool>, acc: AccountProfile, inst: Installation,
    spec: LaunchSpec, wrapper_host: Option<PathBuf>, hairpin: bool,
}

struct DeferredLsbSpawn {
    account_id: String,
    pending: PendingLsbLaunch,
    prepared: PreparedLsbLaunch,
    waiting_since: Instant,
}

pub(super) struct LsbEngineState {
    pub(super) known_servers: KnownServers, pub(super) op_status: Option<LsbOpStatus>,
    keep_newer_login: bool,
    pending_launches: HashMap<String, PendingLsbLaunch>,
    deferred_spawns: Vec<DeferredLsbSpawn>,
    next_gen: u64,
    tx: Sender<LsbWorkerMsg>, rx: Receiver<LsbWorkerMsg>,
}

impl LsbEngineState {
    pub(super) fn new(data_dir: &Path) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            known_servers: KnownServers::load_or_default(data_dir),
            op_status: None,
            keep_newer_login: false,
            pending_launches: HashMap::new(),
            deferred_spawns: Vec::new(),
            next_gen: 1,
            tx,
            rx,
        }
    }

    pub(super) fn is_op_busy(&self) -> bool {
        self.op_status.as_ref().is_some_and(|s| s.busy)
    }

    /// Only one account operation can be active. Its result may still be queued
    /// when the player edits a login, clears it or switches servers.
    pub(super) fn keep_login_on_reply(&mut self, id: &str) {
        if self
            .op_status
            .as_ref()
            .is_some_and(|op| op.busy && op.account_id == id)
        {
            self.keep_newer_login = true;
        }
    }

    pub(super) fn check_login_after_retry(
        &mut self,
        previous: &crate::vault::CredentialVault,
        loaded: &crate::vault::CredentialVault,
    ) {
        if let Some(op) = self.op_status.as_ref().filter(|op| op.busy) {
            let before = previous.get(&op.account_id);
            let after = loaded.get(&op.account_id);
            if before.map_or("", |c| c.lsb_username.as_str())
                != after.map_or("", |c| c.lsb_username.as_str())
                || before.map_or("", |c| c.lsb_password.as_str())
                    != after.map_or("", |c| c.lsb_password.as_str())
            {
                self.keep_newer_login = true;
            }
        }
    }

    fn set_status(&mut self, account_id: String, busy: bool, ok: bool, msg: impl Into<String>) {
        if busy {
            self.keep_newer_login = false;
        }
        self.op_status = Some(LsbOpStatus { account_id, busy, ok, message: msg.into() });
    }

    pub(super) fn fingerprint_for_target(&self, target: &ServerTarget) -> Option<String> {
        let ServerTarget::LandSandBoat { host, auth_port, fingerprint_sha256, .. } = target else {
            return None;
        };
        let (clean_host, eff_port) = normalize_host_and_port(host, *auth_port);
        self.known_servers.get_fingerprint(&clean_host, eff_port).map(str::to_string).or_else(|| {
            fingerprint_sha256.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
        })
    }
}

#[cfg(test)]
fn queue_private_login(engine: &mut Engine) -> Arc<AtomicBool> {
    let (acc, inst, spec) = engine.build_launch_spec(2, true, false).unwrap();
    let id = acc.id.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    engine
        .sessions
        .entry(id.clone())
        .or_default()
        .begin_private_launch(inst.wrapper);
    engine.lsb_state.pending_launches.insert(
        id.clone(),
        PendingLsbLaunch {
            gen_id: 1,
            cancel: Arc::clone(&cancel),
            acc,
            inst,
            spec,
            wrapper_host: None,
            hairpin: false,
        },
    );
    cancel
}

fn normalize_host_and_port(raw_host: &str, fallback_port: u16) -> (String, u16) {
    let trimmed = raw_host.trim();
    if let Some((h, p_str)) = trimmed.rsplit_once(':')
        && !h.is_empty()
        && !h.contains(':')
        && let Ok(port) = p_str.parse::<u16>()
        && port > 0
    {
        return (h.trim().to_string(), port);
    }
    (trimmed.to_string(), fallback_port)
}

fn concise_lsb_status(err: &LsbError) -> String {
    match err {
        LsbError::EmptyCredentials => "Save server login first".into(),
        LsbError::CredentialTooLong | LsbError::InvalidCredentialChars => "Invalid login format".into(),
        LsbError::FingerprintMismatch { .. } => "TLS cert mismatch".into(),
        LsbError::Rejected(_) => "Login rejected".into(),
        LsbError::VersionMismatch => "Server version mismatch".into(),
        LsbError::InsecurePlaintextEndpoint(_) => "Enable TLS for remote host".into(),
        LsbError::InvalidEndpoint(_) => "Cannot resolve server".into(),
        LsbError::Tls(_) => "TLS handshake failed".into(),
        LsbError::ServerMessage(_) => "Auth rejected".into(),
        LsbError::Io(_) => "Server unreachable".into(),
    }
}

impl Engine {
    fn resolve_lsb_credentials_with_vault(
        &self,
        account_id: &str,
        in_username: &str,
        in_password: &str,
    ) -> (SecretString, SecretString) {
        let saved = self.vault.get(account_id);
        // Only values explicitly assigned to the private login can fill an empty field.
        let username = match in_username.trim() {
            "" | "••••••••" => saved.map(|c| c.lsb_username.trim()).unwrap_or_default(),
            user => user,
        }.to_owned();
        let password = match in_password {
            "" | "••••••••" => saved.map(|c| c.lsb_password.as_str()).unwrap_or_default(),
            password => password,
        }.to_owned();
        (SecretString::new(username), SecretString::new(password))
    }

    fn extract_lsb_endpoint(&self, account_id: &str) -> Result<LsbEndpoint, String> {
        let Some(acc) = self.config.accounts.iter().find(|a| a.id == account_id) else {
            return Err("Account profile not found.".into());
        };
        let ServerTarget::LandSandBoat { host, auth_port, tls, fingerprint_sha256, .. } = &acc.target else {
            return Err("Select a LandSandBoat private server target first.".into());
        };
        let (clean_host, eff_auth_port) = normalize_host_and_port(host, *auth_port);
        if clean_host.is_empty() || clean_host == "••••••••" {
            return Err("Enter a private server host or IP first.".into());
        }
        Ok(LsbEndpoint {
            host: clean_host,
            auth_port: eff_auth_port,
            tls: *tls,
            pinned_fingerprint_sha256: fingerprint_sha256.clone(),
        })
    }

    pub(super) fn cancel_pending_lsb_launch(&mut self, account_id: &str) -> bool {
        let mut cancelled = false;
        if let Some(pending) = self.lsb_state.pending_launches.remove(account_id) {
            pending.cancel.store(true, Ordering::Release);
            cancelled = true;
        }
        let before = self.lsb_state.deferred_spawns.len();
        self.lsb_state.deferred_spawns.retain(|d| {
            if d.account_id == account_id {
                d.pending.cancel.store(true, Ordering::Release);
                false
            } else {
                true
            }
        });
        cancelled || self.lsb_state.deferred_spawns.len() < before
    }

    pub(super) fn start_lsb_private_launch(&mut self, idx: usize) {
        let Some(acc_probe) = self.config.accounts.get(idx).cloned() else { return };
        let ServerTarget::LandSandBoat {
            host: raw_host, auth_port: raw_auth_port, data_port, view_port, tls, hairpin, fingerprint_sha256, ..
        } = &acc_probe.target else {
            return;
        };
        let (host, auth_port) = normalize_host_and_port(raw_host, *raw_auth_port);
        if host.is_empty() || host == "••••••••" {
            let sess = self.sessions.entry(acc_probe.id.clone()).or_default();
            sess.lamp = AccountLamp::Error;
            sess.status_text = "Enter server host first".into();
            self.logs.warn("lsb", format!("Configure a server host for '{}' first", acc_probe.name));
            return;
        }
        let (data_port, view_port, tls, hairpin, pinned_fp) =
            (*data_port, *view_port, *tls, *hairpin, fingerprint_sha256.clone());

        let (username, password) = self.resolve_lsb_credentials_with_vault(&acc_probe.id, "", "");
        if username.as_str().is_empty() || password.as_str().trim().is_empty() {
            let sess = self.sessions.entry(acc_probe.id.clone()).or_default();
            sess.lamp = AccountLamp::Error;
            sess.status_text = "Save server login first".into();
            self.logs.warn("lsb", format!("Save server login for '{}' before launching", acc_probe.name));
            return;
        }

        let otp = self.vault.get(&acc_probe.id)
            .and_then(|c| c.private_otp(unix_now_secs()))
            .map(SecretString::new);

        let Some((acc, inst, spec)) = self.build_launch_spec(idx, true, false) else { return };
        let Some(wrapper_host) = self.resolve_wrapper_host_or_fail(&acc, &inst, "launch") else { return };

        self.crashed.retain(|c| c.account_id != acc.id);
        let _ = self.cancel_pending_lsb_launch(&acc.id);

        let gen_id = self.lsb_state.next_gen;
        self.lsb_state.next_gen = self.lsb_state.next_gen.wrapping_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let account_id = acc.id.clone();

        self.sessions
            .entry(account_id.clone())
            .or_default()
            .begin_private_launch(inst.wrapper);
        self.lsb_state.pending_launches.insert(
            account_id.clone(),
            PendingLsbLaunch { gen_id, cancel: Arc::clone(&cancel), acc, inst, spec, wrapper_host, hairpin },
        );

        let (data_dir, tx) = (self.data_dir.clone(), self.lsb_state.tx.clone());
        let endpoint = LsbEndpoint { host: host.clone(), auth_port, tls, pinned_fingerprint_sha256: pinned_fp };

        let _ = thread::Builder::new().name("crystal-lsb-launch".into()).spawn(move || {
            let auth_res = authenticate_lsb(
                &data_dir, &endpoint, username.as_str(), password.as_str(), otp.as_ref().map(SecretString::as_str),
            );
            drop((username, password, otp));
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let result = auth_res.and_then(|outcome| {
                let expected_cert_sha256 = outcome.fingerprint_sha256.clone()
                    .or_else(|| endpoint.pinned_fingerprint_sha256.clone());
                let proxy = LsbLobbyProxy::start(LsbProxyConfig {
                    host, resolved_ipv4: outcome.resolved_ipv4, data_port, view_port, tls, hairpin,
                    account_id: outcome.session.account_id, session_hash: outcome.session.session_hash,
                    expected_cert_sha256,
                })?;
                Ok(PreparedLsbLaunch { outcome, proxy })
            });
            if !cancel.load(Ordering::Acquire) {
                let _ = tx.send(LsbWorkerMsg::LaunchReady { account_id, gen_id, result });
            }
        });
    }

    pub(super) fn create_lsb_account_action(&mut self, account_id: String, mut raw_username: String, mut raw_password: String) {
        let (username, password) = self.resolve_lsb_credentials_with_vault(&account_id, &raw_username, &raw_password);
        zeroize_string(&mut raw_username);
        zeroize_string(&mut raw_password);
        self.spawn_lsb_account_op(account_id, LsbAccountOpKind::CreateAccount, username, None, password);
    }

    pub(super) fn change_lsb_password_action(&mut self, account_id: String, mut raw_username: String, mut raw_current_password: String, mut raw_new_password: String) {
        let (username, current_password) = self.resolve_lsb_credentials_with_vault(&account_id, &raw_username, &raw_current_password);
        let new_password = SecretString::new(std::mem::take(&mut raw_new_password));
        zeroize_string(&mut raw_username);
        zeroize_string(&mut raw_current_password);
        self.spawn_lsb_account_op(account_id, LsbAccountOpKind::ChangePassword, username, Some(current_password), new_password);
    }

    fn spawn_lsb_account_op(&mut self, account_id: String, kind: LsbAccountOpKind, username: SecretString, current_password: Option<SecretString>, target_password: SecretString) {
        if self.lsb_state.is_op_busy() {
            return;
        }
        let endpoint = match self.extract_lsb_endpoint(&account_id) {
            Ok(ep) => ep,
            Err(msg) => return self.lsb_state.set_status(account_id, false, false, msg),
        };
        let missing = username.as_str().is_empty()
            || target_password.as_str().trim().is_empty()
            || current_password.as_ref().is_some_and(|p| p.as_str().trim().is_empty());
        if missing {
            let prompt = match kind {
                LsbAccountOpKind::CreateAccount => "Enter a server username and password first.",
                LsbAccountOpKind::ChangePassword => "Enter username, current password, and new password first.",
            };
            return self.lsb_state.set_status(account_id, false, false, prompt);
        }
        let busy_msg = match kind {
            LsbAccountOpKind::CreateAccount => "Creating account on private server…",
            LsbAccountOpKind::ChangePassword => "Updating password on private server…",
        };
        self.lsb_state.set_status(account_id.clone(), true, false, busy_msg);
        let (data_dir, tx) = (self.data_dir.clone(), self.lsb_state.tx.clone());
        let _ = thread::Builder::new().name("crystal-lsb-op".into()).spawn(move || {
            let result = match current_password {
                None => create_lsb_account(&data_dir, &endpoint, username.as_str(), target_password.as_str()),
                Some(cur) => {
                    change_lsb_password(&data_dir, &endpoint, username.as_str(), cur.as_str(), target_password.as_str())
                }
            };
            let _ = tx.send(LsbWorkerMsg::AccountOpDone {
                account_id, kind, saved_username: username, saved_password: target_password, result,
            });
        });
    }

    pub(super) fn reset_lsb_server_trust_action(&mut self, account_id: String) {
        if self.lsb_state.is_op_busy() {
            return;
        }
        let mut target_info: Option<(String, u16, bool)> = None;
        if let Some(acc) = self.config.accounts.iter_mut().find(|a| a.id == account_id)
            && let ServerTarget::LandSandBoat { host, auth_port, fingerprint_sha256, .. } = &mut acc.target
        {
            let (clean_host, eff_port) = normalize_host_and_port(host, *auth_port);
            target_info = Some((clean_host, eff_port, fingerprint_sha256.take().is_some()));
        }
        let Some((clean_host, eff_port, cleared_inline)) = target_info else {
            return self.lsb_state.set_status(
                account_id, false, false, "Account does not use a LandSandBoat server target.",
            );
        };
        if cleared_inline {
            self.save_config();
        }
        let removed_tofu = self.lsb_state.known_servers.remove_fingerprint(&clean_host, eff_port).is_some();
        match self.lsb_state.known_servers.save(&self.data_dir) {
            Ok(()) => {
                let msg = if removed_tofu || cleared_inline {
                    format!("Reset pinned TLS certificate trust for {clean_host}:{eff_port}.")
                } else {
                    format!("No pinned TLS certificate was stored for {clean_host}:{eff_port}.")
                };
                self.logs.info("lsb", &msg);
                self.lsb_state.set_status(account_id, false, true, msg);
            }
            Err(err) => {
                let msg = format!("Failed to update known_servers.toml: {err}");
                self.logs.error("lsb", &msg);
                self.lsb_state.set_status(account_id, false, false, msg);
            }
        }
    }

    fn persist_lsb_vault_credentials(&mut self, account_id: &str, account_name: &str, user: &str, pass: &str) {
        let mut merged = self.vault.get(account_id).cloned().unwrap_or_default();
        if !user.trim().is_empty() {
            zeroize_string(&mut merged.lsb_username);
            merged.lsb_username = user.trim().to_string();
        }
        if !pass.is_empty() {
            zeroize_string(&mut merged.lsb_password);
            merged.lsb_password = pass.to_string();
        }
        let changed = self
            .vault
            .get(account_id)
            .is_none_or(|old| !old.same_login(&merged, true));
        if let Err(err) = self.vault.save_login(&self.data_dir, account_id, merged) {
            self.logs.warn("vault", format!("Could not save login for '{account_name}': {err}. Kept in session memory only."));
        }
        if changed && let Some(idx) = self.config.accounts.iter().position(|a| a.id == account_id) {
            self.cancel_queued_launch_on_edit(idx);
        }
    }

    pub(super) fn poll_private_lsb_events(&mut self) -> bool {
        let mut msgs = Vec::new();
        while let Ok(msg) = self.lsb_state.rx.try_recv() {
            msgs.push(msg);
        }
        if msgs.is_empty() {
            return false;
        }
        self.lsb_state.known_servers = KnownServers::load_or_default(&self.data_dir);
        for msg in msgs {
            match msg {
                LsbWorkerMsg::LaunchReady { account_id, gen_id, result } => {
                    self.finish_lsb_launch_ready(account_id, gen_id, result);
                }
                LsbWorkerMsg::AccountOpDone { account_id, kind, saved_username, saved_password, result } => {
                    self.finish_lsb_account_op(account_id, kind, saved_username, saved_password, result);
                }
            }
        }
        true
    }

    fn spawn_prepared_lsb_launch(
        &mut self,
        account_id: String,
        mut pending: PendingLsbLaunch,
        prepared: PreparedLsbLaunch,
    ) {
        pending.spec.private_session = Some(PrivateSessionSpec {
            account_id: prepared.outcome.session.account_id,
            session_hash: prepared.outcome.session.session_hash,
            resolved_server_ip: prepared.outcome.resolved_ipv4.octets(),
            local_view_port: prepared.proxy.local_view_port(),
            hairpin: pending.hairpin,
            view_proxy_token: Some(prepared.proxy.view_proxy_token()),
        });
        if self.config.settings.launch_companions && !self.config.settings.companion_programs.is_empty() {
            companion::start_companions(&self.config.settings.companion_programs, &self.logs);
        }
        let detached_old = self.supervisor.detach_and_sign_out(&account_id);
        let launched_with = (pending.spec.hook, pending.spec.windower_profile.clone());
        let spawn_res = self.supervisor.launch_with_host_and_proxy(
            pending.wrapper_host.as_deref(),
            pending.spec,
            &pending.inst,
            detached_old,
            Some(prepared.proxy),
        );
        let session = self.sessions.entry(account_id.clone()).or_default();
        match spawn_res {
            Ok(used_ashita_cli) => {
                session.bootstrapped_with_ashita = used_ashita_cli;
                session.attached_hook = Some(launched_with);
                session.host_wrapper = pending.inst.wrapper;
                session.lamp = AccountLamp::Working;
                session.status_text = "Starting".into();
                self.suspend_social_for_account(&account_id);
            }
            Err(err) => {
                session.bootstrapped_with_ashita = false;
                session.attached_hook = None;
                session.report_spawn_error(&self.logs, "Launch", &pending.acc.name, &err);
            }
        }
    }

    pub(super) fn flush_deferred_lsb_spawns(&mut self, now: Instant) -> bool {
        if self.lsb_state.deferred_spawns.is_empty() {
            return false;
        }
        let mut changed = false;
        let mut still_waiting = Vec::new();
        let queued = std::mem::take(&mut self.lsb_state.deferred_spawns);
        for item in queued {
            if item.pending.cancel.load(Ordering::Acquire)
                || !self.config.accounts.iter().any(|a| a.id == item.account_id)
            {
                continue;
            }
            if self.should_wait_for_cold_prefix_anchor(
                &item.account_id,
                &item.pending.inst,
                Some(item.waiting_since),
                now,
            ) {
                still_waiting.push(item);
            } else {
                self.spawn_prepared_lsb_launch(item.account_id, item.pending, item.prepared);
                changed = true;
            }
        }
        still_waiting.append(&mut self.lsb_state.deferred_spawns);
        self.lsb_state.deferred_spawns = still_waiting;
        changed
    }

    fn finish_lsb_launch_ready(&mut self, account_id: String, gen_id: u64, result: Result<PreparedLsbLaunch, LsbError>) {
        if !self.lsb_state.pending_launches.get(&account_id).is_some_and(|p| p.gen_id == gen_id) {
            return;
        }
        let Some(pending) = self.lsb_state.pending_launches.remove(&account_id) else { return };
        if pending.cancel.load(Ordering::Acquire) || !self.config.accounts.iter().any(|a| a.id == account_id) {
            return;
        }
        match result {
            Ok(prepared) => {
                if prepared.outcome.first_seen_tofu
                    && let Some(ref fp) = prepared.outcome.fingerprint_sha256
                    && fp.len() >= 12
                {
                    self.logs.info(
                        "lsb",
                        format!("Pinned first-seen TLS certificate for '{}' ({}…{})", pending.acc.name, &fp[..6], &fp[fp.len() - 6..]),
                    );
                }
                let now = Instant::now();
                if self.should_wait_for_cold_prefix_anchor(&account_id, &pending.inst, None, now) {
                    self.lsb_state.deferred_spawns.retain(|d| d.account_id != account_id);
                    self.lsb_state.deferred_spawns.push(DeferredLsbSpawn {
                        account_id: account_id.clone(),
                        pending,
                        prepared,
                        waiting_since: now,
                    });
                    let session = self.sessions.entry(account_id).or_default();
                    session.lamp = AccountLamp::Working;
                    session.status_text = "Starting".into();
                    return;
                }
                self.spawn_prepared_lsb_launch(account_id, pending, prepared);
            }
            Err(err) => {
                let (short, full) = (concise_lsb_status(&err), err.to_string());
                self.logs.error("lsb", format!("Private-server login failed for '{}': {full}", pending.acc.name));
                if matches!(err, LsbError::FingerprintMismatch { .. }) && !self.lsb_state.is_op_busy() {
                    self.lsb_state.set_status(account_id.clone(), false, false, full);
                }
                let session = self.sessions.entry(account_id).or_default();
                session.lamp = AccountLamp::Error;
                session.status_text = short;
            }
        }
    }

    fn finish_lsb_account_op(&mut self, account_id: String, kind: LsbAccountOpKind, saved_username: SecretString, saved_password: SecretString, result: Result<LsbAccountOpOutcome, LsbError>) {
        let acc_name = self.config.accounts.iter().find(|a| a.id == account_id)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| account_id.clone());
        match result {
            Ok(_) if self.lsb_state.keep_newer_login => {
                let message = "Server operation succeeded. Newer local changes were kept. Check the saved login.";
                self.logs.warn("lsb", message);
                self.lsb_state.set_status(account_id, false, false, message);
            }
            Ok(outcome) => {
                self.persist_lsb_vault_credentials(&account_id, &acc_name, saved_username.as_str(), saved_password.as_str());
                let base_msg = match (kind, self.vault.status(&account_id).pending) {
                    (LsbAccountOpKind::CreateAccount, true) => "Server account created. Login kept for this session only.",
                    (LsbAccountOpKind::ChangePassword, true) => "Server password updated. Login kept for this session only.",
                    (LsbAccountOpKind::CreateAccount, false) => "Server account created and credentials saved to vault.",
                    (LsbAccountOpKind::ChangePassword, false) => "Server password updated and saved to vault.",
                };
                let msg = if outcome.first_seen_tofu {
                    format!("{base_msg} Pinned server TLS certificate (TOFU).")
                } else {
                    base_msg.into()
                };
                self.logs.info("lsb", format!("'{acc_name}': {msg}"));
                self.lsb_state.set_status(account_id, false, true, msg);
            }
            Err(err) => {
                let msg = err.to_string();
                self.logs.warn("lsb", format!("'{acc_name}' account action failed: {msg}"));
                self.lsb_state.set_status(account_id, false, false, msg);
            }
        }
    }
}

#[cfg(test)]
mod account_op_tests {
    use super::*;
    use crate::engine::EngineAction;
    use crate::vault::{AccountCredentials, CredentialVault};

    #[test]
    fn queued_login_honors_only_active_identity_changes_before_launch() {
        for action in [
            "install", "edit", "clear", "discard", "retry", "same", "retail",
        ] {
            let dir = crate::util::TestDir::new("private-queue");
            let mut engine = crate::engine::tests::new_seeded_for_test(&dir);
            let id = engine.config.accounts[2].id.clone();
            let mut login = AccountCredentials::default();
            login.lsb_username = "local".into();
            login.lsb_password = "initial".into();
            login.se_password = "other".into();
            if action == "discard" {
                engine.vault.set_temporary(&id, login.clone());
            } else {
                engine.vault.set(&id, login.clone());
                engine.vault.save(&dir).unwrap();
            }
            let cancel = queue_private_login(&mut engine);
            let account = &engine.config.accounts[2];
            let edit = match action {
                "install" => EngineAction::UpdateAccountIdentity {
                    idx: 2,
                    name: account.name.clone(),
                    pol_id: account.pol_id.clone(),
                    install_id: engine.config.installations[0].id.clone(),
                    target: account.target.clone(),
                },
                "edit" | "same" => {
                    if action == "edit" {
                        login.lsb_username = "changed".into();
                    }
                    EngineAction::SaveAccountCredentials {
                        idx: 2,
                        creds: login,
                    }
                }
                "discard" => EngineAction::DiscardLoginEdits {
                    idx: 2,
                    private: true,
                },
                "retry" => {
                    let mut other = CredentialVault::load_or_default(&dir).unwrap();
                    login.lsb_password = "changed".into();
                    other.save_login(&dir, &id, login).unwrap();
                    EngineAction::UnlockVault
                }
                _ => EngineAction::ClearAccountCredentialsFor {
                    idx: 2,
                    private: action == "clear",
                },
            };
            engine.dispatch(edit);
            let keep = matches!(action, "same" | "retail");
            assert_eq!(cancel.load(Ordering::Acquire), !keep, "{action}");
            assert_eq!(
                engine.lsb_state.pending_launches.contains_key(&id),
                keep,
                "{action}"
            );
            assert_eq!(
                engine.sessions[&id].lamp,
                if keep {
                    AccountLamp::Working
                } else {
                    AccountLamp::Ready
                }
            );
        }
    }

    #[test]
    fn delayed_server_success_respects_later_edits_and_clears() {
        for action in [
            "untouched",
            "edit",
            "clear",
            "switch",
            "other account",
            "server",
            "retail",
            "retry",
        ] {
            let dir = crate::util::TestDir::new("private-account-reply");
            let mut engine = crate::engine::tests::new_seeded_for_test(&dir);
            let id = engine.config.accounts[2].id.clone();
            let mut saved = AccountCredentials::default();
            saved.lsb_username = "local".into();
            saved.lsb_password = "old".into();
            saved.se_password = "retail".into();
            engine.vault.set(&id, saved);
            engine.vault.save(&dir).unwrap();
            // A completed worker can already be waiting in the UI event queue.
            // No server, external process, or login is involved.
            engine.lsb_state.set_status(
                id.clone(),
                true,
                false,
                "Updating password on private server…",
            );
            let reply = LsbWorkerMsg::AccountOpDone {
                account_id: id.clone(),
                kind: LsbAccountOpKind::ChangePassword,
                saved_username: SecretString::new("local".into()),
                saved_password: SecretString::new("server change".into()),
                result: Ok(LsbAccountOpOutcome {
                    resolved_ipv4: std::net::Ipv4Addr::LOCALHOST,
                    fingerprint_sha256: None,
                    first_seen_tofu: false,
                }),
            };
            assert!(engine.lsb_state.tx.send(reply).is_ok());
            match action {
                "edit" => {
                    let mut creds = AccountCredentials::default();
                    creds.lsb_password = "local edit".into();
                    engine.dispatch(EngineAction::SaveAccountCredentials { idx: 2, creds });
                }
                "clear" => engine.dispatch(EngineAction::ClearAccountCredentialsFor {
                    idx: 2,
                    private: true,
                }),
                "other account" => engine.dispatch(EngineAction::ClearAccountCredentials(0)),
                "retail" => engine.dispatch(EngineAction::ClearAccountCredentialsFor {
                    idx: 2,
                    private: false,
                }),
                "retry" => {
                    let mut other = CredentialVault::load_or_default(&dir).unwrap();
                    let mut login = other.get(&id).unwrap().clone();
                    login.lsb_password = "updated".into();
                    other.save_login(&dir, &id, login).unwrap();
                    engine.dispatch(EngineAction::UnlockVault);
                }
                "switch" | "server" => {
                    let acc = &engine.config.accounts[2];
                    let mut target = acc.target.clone();
                    if action == "switch" {
                        target = ServerTarget::Retail {
                            region: crystal_ipc::Region::Us,
                        };
                    } else if let ServerTarget::LandSandBoat { host, .. } = &mut target {
                        *host = "second.invalid".into();
                    }
                    engine.dispatch(EngineAction::UpdateAccountIdentity {
                        idx: 2,
                        name: acc.name.clone(),
                        pol_id: String::new(),
                        install_id: acc.install_id.clone(),
                        target,
                    });
                }
                _ => {}
            }
            assert!(engine.poll_private_lsb_events());
            assert!(!engine.lsb_state.is_op_busy());
            let fresh = CredentialVault::load_or_default(&dir).unwrap();
            let stored = fresh.get(&id).unwrap();
            assert!(
                stored.se_password == if action == "retail" { "" } else { "retail" },
                "Retail login changed: {action}"
            );
            let expected = match action {
                "edit" => "local edit",
                "clear" => "",
                "switch" | "server" => "old",
                "retry" => "updated",
                _ => "server change",
            };
            assert_eq!(
                engine.lsb_state.op_status.as_ref().unwrap().ok,
                expected == "server change"
            );
            assert!(
                stored.lsb_password == expected,
                "Late reply replaced a newer decision: {action}"
            );
        }
    }

    #[test]
    fn queued_update_handoff_preserves_pending_login_edits() {
        use crate::release::{ReleaseUpdateState, UpdateReady};
        for event in ["ready", "editor", "save", "busy", "reply", "expired"] {
            let dir = crate::util::TestDir::new("update-handoff");
            let mut engine = crate::engine::tests::new_seeded_for_test(&dir);
            let ready_path = dir.join("helper-ready-test");
            let downloaded = ReleaseUpdateState::Downloaded {
                version: "test".into(),
                path: dir.join("missing.zip"),
                sha256: [0; 32],
            };
            engine.release_update = ReleaseUpdateState::Applying {
                version: "test".into(),
            };
            if event != "expired" {
                std::fs::write(&ready_path, "123").unwrap();
            }
            let ready = UpdateReady {
                ready_path: ready_path.clone(),
                expected_pid: "123".into(),
            };
            engine
                .release_apply_tx
                .send(Ok((ready, downloaded.clone())))
                .unwrap();
            if event == "save" || event == "reply" {
                engine.vault.access_error = Some("storage unavailable".into());
            }
            if event == "save" {
                let creds = crate::engine::tests::make_creds("synthetic", "edited", "viewer", None);
                engine.dispatch(EngineAction::SaveAccountCredentials { idx: 0, creds });
            }
            if event == "busy" || event == "reply" {
                let id = engine.config.accounts[2].id.clone();
                engine
                    .lsb_state
                    .set_status(id.clone(), true, false, "Working");
                if event == "reply" {
                    assert!(
                        engine
                            .lsb_state
                            .tx
                            .send(LsbWorkerMsg::AccountOpDone {
                                account_id: id,
                                kind: LsbAccountOpKind::ChangePassword,
                                saved_username: SecretString::new("synthetic".into()),
                                saved_password: SecretString::new("new".into()),
                                result: Ok(LsbAccountOpOutcome {
                                    resolved_ipv4: std::net::Ipv4Addr::LOCALHOST,
                                    fingerprint_sha256: None,
                                    first_seen_tofu: false,
                                }),
                            })
                            .is_ok()
                    );
                }
            }
            engine.poll_with_account_editor(true, event == "editor");
            assert_eq!(engine.restart_requested(), event == "ready", "{event}");
            if event == "ready" {
                assert_eq!(std::fs::read_to_string(ready_path).unwrap(), "123:restart");
            } else if event == "expired" {
                assert!(matches!(
                    engine.release_update,
                    ReleaseUpdateState::Failed(_)
                ));
            } else {
                assert_eq!(engine.release_update, downloaded);
                assert!(dir.join("helper-cancel-test").is_file());
                assert_eq!(
                    engine.vault.has_pending_sign_ins(),
                    matches!(event, "save" | "reply")
                );
                engine.dispatch(EngineAction::UnlockVault);
                engine.poll_events();
                assert!(
                    !engine.restart_requested(),
                    "Retry must not restart the launcher"
                );
            }
        }
    }
}
