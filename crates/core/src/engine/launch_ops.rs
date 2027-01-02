use super::types::{AccountLamp, LiveSessionRecord};
use super::Engine;
use crate::config::{AccountProfile, Installation};
use crate::discovery::{probe_external_game, ExternalWindow, MonitorInfo};
#[cfg(not(target_os = "windows"))]
use crate::runner;
use crate::supervisor::{ReattachTarget, SupervisorError};
use crystal_ipc::{HookLayer, HostCommand, LaunchSpec};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Instant;

const PRESIGN_SYN_SPACING_MS: u64 = 75;

impl super::LiveSession {
    pub(super) fn managed_windower_game(&self) -> bool {
        !self.external_live
            && (self.is_live_game() || self.is_game_error())
            && matches!(self.attached_hook, Some((HookLayer::Windower4, _)))
    }
}

impl Engine {
    /// Send `HostCommand::Launch` to a live warm-standby host, or cleanly detach and fall back to
    /// a cold `Supervisor::launch_with_host` spawn if the standby host exited (`NotRunning`).
    /// Returns `Ok((used_ashita_cli, reused_warm_standby))`.
    pub(super) fn send_warm_or_cold_launch(
        &mut self,
        acc: &AccountProfile,
        inst: &Installation,
        wrapper_host: Option<&Path>,
        spec: LaunchSpec,
        detached_prior: bool,
        is_presign: bool,
    ) -> Result<(bool, bool), SupervisorError> {
        let wire_spec = prepare_wire_spec(spec.clone(), inst, &self.monitors);
        self.logs.info(
            "engine",
            if is_presign {
                format!("Pre-signing in '{}' on warm standby host", acc.name)
            } else {
                format!(
                    "Launching '{}' on warm standby host (0ms process spawn)",
                    acc.name
                )
            },
        );
        match self
            .supervisor
            .send(&acc.id, HostCommand::Launch(Box::new(wire_spec)))
        {
            Ok(()) => Ok((false, true)),
            Err(SupervisorError::NotRunning(_)) => {
                self.logs.info(
                    "engine",
                    format!(
                        "Warm standby host for '{}' exited — falling back to cold {}",
                        acc.name,
                        if is_presign { "pre-sign-in" } else { "launch" }
                    ),
                );
                let detached_dead = self.supervisor.detach_and_sign_out(&acc.id);
                self.supervisor
                    .launch_with_host(wrapper_host, spec, inst, detached_prior || detached_dead)
                    .map(|used_ashita| (used_ashita, false))
            }
            Err(err) => Err(err),
        }
    }

    /// Broadcast a `HostCommand` to every live host that supports modern eco policy commands
    /// (skipping older reattached hosts until `Hello { supports_eco_policy: true }`).
    /// Returns the number of active hosts that accepted the command.
    pub(super) fn broadcast_eco_command(
        &self,
        mut make_cmd: impl FnMut(&AccountProfile) -> HostCommand,
    ) -> usize {
        let mut sent = 0usize;
        for acc in &self.config.accounts {
            if self.supervisor.has_host(&acc.id)
                && self
                    .sessions
                    .get(&acc.id)
                    .is_none_or(|s| s.supports_eco_policy)
                && self.supervisor.send(&acc.id, make_cmd(acc)).is_ok()
            {
                sent += 1;
            }
        }
        sent
    }

    // A renamed/duplicate account or a managed sibling must never be closed
    // through a title. Wine host PIDs cannot be compared with Linux PIDs.
    fn external_target(
        &self,
        acc: &AccountProfile,
        s: &super::LiveSession,
    ) -> Option<ExternalWindow> {
        let window = s.external_window?;
        if !s.external_live
            || s.external_manual
            || (!cfg!(windows)
                && (s.shutdown_requested || self.config.settings.close_games_instantly))
            || self.config.accounts.iter().any(|other| {
                other.id != acc.id && other.name.trim().eq_ignore_ascii_case(acc.name.trim())
            })
        {
            return None;
        }
        let hosts = self.supervisor.active_count();
        if hosts > 0
            && (!cfg!(windows)
                || self
                    .sessions
                    .iter()
                    .filter(|(id, other)| {
                        other.host_pid != 0
                            && other.host_pid != window.pid
                            && self.supervisor.has_host(id)
                    })
                    .count()
                    != hosts)
        {
            return None;
        }
        Some(window)
    }

    pub(super) fn external_game_probe(
        &self,
        acc: &AccountProfile,
    ) -> crate::discovery::ExternalProbe {
        probe_external_game(self.linux_compositor, &acc.name, |window, title| {
            self.external_sibling(acc, window, title)
        })
    }

    pub(super) fn external_sibling(
        &self,
        acc: &AccountProfile,
        window: ExternalWindow,
        title: &str,
    ) -> bool {
        let title = title.trim();
        let exact = title.eq_ignore_ascii_case(acc.name.trim());
        if self.sessions.iter().any(|(id, other)| {
            id != &acc.id
                && ((exact && other.external_live && other.external_window == Some(window))
                    || (cfg!(windows)
                        && other.host_pid == window.pid
                        && other.host_start_time == window.started
                        && self.supervisor.has_host(id)))
        }) {
            return true;
        }
        // Only a single verified process reaches this point. A complete, unique
        // sibling label can rule out a prefix match. Never infer a new close target.
        if title.is_empty() || exact {
            return false;
        }
        let mut others =
            self.config.accounts.iter().filter(|other| {
                other.id != acc.id && other.name.trim().eq_ignore_ascii_case(title)
            });
        let Some(other) = others.next() else {
            return false;
        };
        others.next().is_none()
            && !self.supervisor.has_host(&other.id)
            && self
                .sessions
                .get(&other.id)
                .is_none_or(|s| !s.external_live || s.external_window == Some(window))
            && (acc.pol_id.trim().is_empty()
                || !acc.pol_id.trim().eq_ignore_ascii_case(other.pol_id.trim()))
    }

    pub(super) fn detect_external_game(&mut self, acc: &AccountProfile) -> bool {
        if self.supervisor.has_host(&acc.id) {
            return false;
        }
        let probe = self.external_game_probe(acc);
        if !probe.detected {
            return false;
        }
        let sess = self.sessions.entry(acc.id.clone()).or_default();
        sess.lamp = AccountLamp::Game;
        sess.external_live = true;
        sess.external_window = probe.window;
        sess.external_manual = false;
        sess.shutdown_requested = false;
        sess.status_text = "In game (detected)".into();
        sess.started_at = Some(Instant::now());
        sess.started_unix = Some(crate::util::unix_now_secs());
        sess.started_clock = Some(chrono::Local::now().format("%H:%M").to_string());
        self.logs.info(
            "engine",
            format!("Detected live FFXI window for '{}' — skipping pre-sign-in to protect active session", acc.name),
        );
        true
    }

    // A disconnected game may still have a host waiting at a dialog. Keep it
    // reachable for shutdown without treating it as running for layout or play.
    pub(super) fn shutdown_targets(&self) -> impl Iterator<Item = (usize, &super::LiveSession)> {
        self.config
            .accounts
            .iter()
            .enumerate()
            .filter_map(|(idx, acc)| {
                let session = self.sessions.get(&acc.id)?;
                let eligible = match session.lamp {
                    // Queued game launches can still be cancelled before a host exists.
                    AccountLamp::Working => {
                        !session.pre_signing_in
                            && (!session.shutdown_requested
                                || (session.managed_windower_game()
                                    && self.supervisor.has_host(&acc.id)))
                    }
                    AccountLamp::Game if session.external_live => {
                        self.external_target(acc, session).is_some()
                    }
                    AccountLamp::Game => self.supervisor.has_host(&acc.id),
                    _ => session.is_game_error() && self.supervisor.has_host(&acc.id),
                };
                eligible.then_some((idx, session))
            })
    }

    pub fn game_quit_scope(&self) -> super::GameQuitScope {
        super::GameQuitScope(
            self.shutdown_targets()
                .map(|(idx, s)| {
                    let id = &self.config.accounts[idx].id;
                    let host = self
                        .supervisor
                        .lock_hosts()
                        .ok()
                        .and_then(|hosts| hosts.get(id).map(|host| host.session_id));
                    (
                        id.clone(),
                        host,
                        s.external_window.filter(|_| s.external_live),
                    )
                })
                .collect(),
        )
    }

    /// Wait for Windower's logout countdown or a verified external window.
    /// A pending close must never be upgraded to Force stop by the quit dialog.
    pub fn begin_game_quit(&mut self) -> Option<Vec<String>> {
        if !self.shutdown_targets().any(|(idx, s)| {
            s.external_live
                || (s.managed_windower_game()
                    && self.supervisor.has_host(&self.config.accounts[idx].id))
        }) {
            return None;
        }
        // The engine keeps polling during logout. A crashed sibling has no live
        // host to close, but its retry must not open a new game while quitting.
        self.cancel_all_scheduled_relaunches();
        let targets: Vec<_> = self
            .shutdown_targets()
            .map(|(idx, s)| (idx, s.external_live, s.shutdown_requested))
            .collect();
        let mut games = Vec::with_capacity(targets.len());
        for (idx, external, pending) in targets {
            let id = &self.config.accounts[idx].id;
            if external || self.supervisor.has_host(id) {
                games.push(id.clone());
            }
            if !pending {
                self.request_shutdown(idx, false);
            }
        }
        Some(games)
    }

    /// Wait for host events, including the final Exited or SignedIn state. A target
    /// still in game after its request was cleared has cancelled or refused shutdown.
    pub fn pending_quit_games(&self, games: &[String]) -> Option<usize> {
        let mut pending = 0;
        for id in games {
            let Some(s) = self.sessions.get(id) else { continue };
            if s.shutdown_requested {
                pending += 1;
            } else if s.is_live_game() || s.is_game_error() {
                return None;
            }
        }
        Some(pending)
    }

    fn cancel_launch_waits(&mut self, idx: usize, id: &str) -> bool {
        let mut removed_deferred_launch = self.cancel_scheduled_relaunch(id);
        removed_deferred_launch |= self.cancel_pending_lsb_launch(id);
        self.pending_launch_after_check.retain(|_, (queued, _)| {
            let before = queued.len();
            queued.retain(|&i| i != idx);
            if queued.len() < before {
                removed_deferred_launch = true;
            }
            !queued.is_empty()
        });
        self.pending_launch_after_update.retain(|_, queued| {
            let before = queued.len();
            queued.retain(|&i| i != idx);
            if queued.len() < before {
                removed_deferred_launch = true;
            }
            !queued.is_empty()
        });
        let before_hooks = self.pending_hook_update_launches.len();
        self.pending_hook_update_launches.retain(|&i| i != idx);
        if self.pending_hook_update_launches.len() < before_hooks {
            removed_deferred_launch = true;
        }
        let before_cold = self.pending_cold_launches.len();
        self.pending_cold_launches
            .retain(|p| p.account_id != id);
        if self.pending_cold_launches.len() < before_cold {
            removed_deferred_launch = true;
        }
        removed_deferred_launch
    }

    /// A different target invalidates a prepared launch. Only cancel queued work:
    /// never send a stop command or disturb an already running game.
    pub(super) fn cancel_queued_launch_on_edit(&mut self, idx: usize) {
        let Some(id) = self.config.accounts.get(idx).map(|a| a.id.clone()) else {
            return;
        };
        if self.cancel_launch_waits(idx, &id)
            && let Some(session) = self.sessions.get_mut(&id)
            && session.lamp == AccountLamp::Working
            && !session.external_live
            && !session.pre_signing_in
        {
            if session.signed_in {
                session.lamp = AccountLamp::SignedIn;
                session.status_text = "Signed in".into();
            } else {
                session.lamp = AccountLamp::Ready;
                session.status_text = "Ready".into();
            }
            self.logs
                .info("engine", "Cancelled queued launch after an account change");
        }
    }

    pub(super) fn shutdown_index(&mut self, idx: usize) {
        self.request_shutdown(idx, true);
    }

    fn request_shutdown(&mut self, idx: usize, allow_external_force: bool) {
        let Some(acc) = self.config.accounts.get(idx).cloned() else {
            return;
        };
        let mut was_queued = self.cancel_pending_totp_queues(idx, &acc.id);
        was_queued |= self.cancel_launch_waits(idx, &acc.id);
        let (freed_bucket, was_in_flight) = self
            .sessions
            .get(&acc.id)
            .map(|s| (s.deferred_sqex_otp_bucket_key.clone(), s.totp_auth_in_flight))
            .unwrap_or((None, false));
        let is_live = self.supervisor.has_host(&acc.id)
            || self.sessions.get(&acc.id).is_some_and(|s| {
                matches!(
                    s.lamp,
                    AccountLamp::Game | AccountLamp::Working | AccountLamp::Code
                ) || s.external_live
            });
        if !is_live && !was_queued {
            return;
        }
        if !self.supervisor.has_host(&acc.id)
            && !self.sessions.get(&acc.id).is_some_and(|s| s.external_live)
        {
            if let Some(s) = self.sessions.get_mut(&acc.id) {
                s.reset_to_ready();
                s.shutdown_requested = false;
            }
            let now = Instant::now();
            if let Some(bucket) = freed_bucket {
                self.wake_next_deferred_totp_for_bucket(&bucket, now);
            }
            if was_in_flight {
                self.wake_in_flight_totp_waiters(&acc.id, now);
            }
            self.logs.info(
                "engine",
                format!("Cancelled queued launch for '{}'", acc.name),
            );
            return;
        }
        let already_shutting_down = self
            .sessions
            .get(&acc.id)
            .is_some_and(|s| s.shutdown_requested);
        let force_now = self.config.settings.close_games_instantly || already_shutting_down;

        if !self.supervisor.has_host(&acc.id)
            && self.sessions.get(&acc.id).is_some_and(|s| s.external_live)
        {
            let closed = self
                .sessions
                .get(&acc.id)
                .and_then(|s| self.external_target(&acc, s))
                .is_some_and(|w| {
                    w.close(
                        self.linux_compositor,
                        &acc.name,
                        allow_external_force && force_now,
                    )
                });
            if let Some(s) = self.sessions.get_mut(&acc.id) {
                // Only the poller may declare the game gone. A failed operation
                // never arms a later Force stop or binds a replacement window.
                s.shutdown_requested = closed;
                s.external_manual = !closed;
                s.status_text = if closed {
                    "Shutting down…"
                } else {
                    "Use /shutdown in FFXI"
                }
                .into();
            }
            if !closed {
                self.logs.warn(
                    "engine",
                    "Could not confirm the detected window. Use /shutdown in FFXI.",
                );
            }
            self.sync_live_sessions_file();
            return;
        }

        let cmd = if force_now {
            HostCommand::ForceTerminate
        } else {
            HostCommand::Shutdown
        };
        let sent_ok = self.supervisor.send(&acc.id, cmd).is_ok();
        // A failed host command grants no authority over another game with
        // a similar title. Leave the session attached until its exit event.
        if !sent_ok
            && let Some(s) = self.sessions.get_mut(&acc.id)
            && (s.lamp == AccountLamp::Game || s.is_game_error())
        {
            s.shutdown_requested = false;
            s.status_text = "Use /shutdown in FFXI".into();
            self.logs.warn(
                "engine",
                "Could not reach the game host. Use /shutdown in FFXI.",
            );
            return;
        }
        if let Some(s) = self.sessions.get_mut(&acc.id) {
            s.shutdown_requested = true;
            // The host can ask for manual shutdown even during character selection.
            let countdown = !force_now && sent_ok && s.managed_windower_game();
            if !countdown {
                s.reattach_port = None;
                s.reattach_token = None;
            }
            s.deferred_sqex_otp_bucket_key = None;
            s.waiting_sqex_auth = false;
            s.totp_auth_in_flight = false;
            if force_now || !sent_ok || (!countdown && s.lamp != AccountLamp::Game && !s.is_game_error()) {
                s.parked = false;
                s.signed_in = false;
                s.pre_signing_in = false;
                s.pending_start_after_signin = false;
                s.needs_otp = false;
                s.lamp = AccountLamp::Ready;
                s.status_text = "Ready".into();
            } else {
                s.status_text = "Shutting down…".into();
            }
        }
        let now = Instant::now();
        if let Some(bucket) = freed_bucket {
            self.wake_next_deferred_totp_for_bucket(&bucket, now);
        }
        if was_in_flight {
            self.wake_in_flight_totp_waiters(&acc.id, now);
        }
        self.sync_live_sessions_file();
    }

    pub(super) fn live_sessions_path(&self) -> PathBuf {
        self.data_dir.join("live_sessions.json")
    }

    pub(super) fn sync_live_sessions_file(&self) {
        let records: Vec<LiveSessionRecord> = self
            .sessions
            .iter()
            .filter_map(|(acc_id, s)| {
                let is_signed_in = s.signed_in || s.lamp == AccountLamp::SignedIn;
                let keep_countdown = s.shutdown_requested && s.managed_windower_game();
                if !keep_countdown && ((!s.is_live_game() && !is_signed_in) || s.shutdown_requested) {
                    return None;
                }
                let port = s.reattach_port?;
                let (reattach_token, fallback_token) = if let Some(ref rtok) = s.reattach_token {
                    (Some(rtok.clone()), String::new())
                } else {
                    (None, self.supervisor.session_token_hex(acc_id)?)
                };
                Some(LiveSessionRecord {
                    account_id: acc_id.clone(),
                    reattach_port: port,
                    token_hex: fallback_token,
                    reattach_token,
                    pid: s.host_pid,
                    start_time: s.host_start_time,
                    bootstrapped_with_ashita: s.bootstrapped_with_ashita,
                    attached_hook: s.attached_hook.clone(),
                    attached_windower_path: s.attached_windower_path.clone(),
                    host_wrapper: s.host_wrapper,
                    started_clock: s.started_clock.clone(),
                    started_unix: s.started_unix,
                    signed_in: is_signed_in && !s.is_live_game() && !s.sign_out_after_game,
                    sign_out_after_game: s.sign_out_after_game,
                })
            })
            .collect();
        let path = self.live_sessions_path();
        if records.is_empty() {
            let _ = std::fs::remove_file(&path);
            return;
        }
        if let Ok(json) = serde_json::to_vec_pretty(&records) {
            let _ = crate::util::write_private_atomic(&path, &json);
        }
    }

    /// Reattach to any live `pol.exe` hosts left running from a previous Crystal Launcher session,
    /// and detect unmanaged live FFXI windows so background pre-sign-in never kicks an active player.
    pub(super) fn reattach_live_sessions(&mut self) {
        let path = self.live_sessions_path();
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(records) = serde_json::from_slice::<Vec<LiveSessionRecord>>(&bytes)
        {
            for rec in records {
                let Some(acc) = self
                    .config
                    .accounts
                    .iter()
                    .find(|a| a.id == rec.account_id)
                    .cloned()
                else {
                    continue;
                };
                let auth_token = rec
                    .reattach_token
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&rec.token_hex);
                if auth_token.is_empty() {
                    continue;
                }
                let inst = self
                    .config
                    .installations
                    .iter()
                    .find(|i| i.id == acc.install_id);
                let target = ReattachTarget {
                    account_id: rec.account_id.clone(),
                    display_name: &acc.name,
                    reattach_port: rec.reattach_port,
                    token_hex: auth_token,
                    expected_pid: rec.pid,
                    expected_start_time: rec.start_time,
                    install: inst,
                    bootstrapped_with_ashita: rec.bootstrapped_with_ashita,
                    host_wrapper: rec.host_wrapper,
                };
                if self.supervisor.reattach(target).is_ok() {
                    let sess = self.sessions.entry(rec.account_id).or_default();
                    sess.bootstrapped_with_ashita = rec.bootstrapped_with_ashita;
                    sess.attached_hook = rec.attached_hook;
                    sess.attached_windower_path = rec.attached_windower_path;
                    sess.host_wrapper = rec.host_wrapper;
                    sess.reattach_port = Some(rec.reattach_port);
                    sess.reattach_token = Some(auth_token.to_string());
                    sess.host_pid = rec.pid;
                    sess.host_start_time = rec.start_time;
                    sess.reattached = true;
                    sess.sign_out_after_game = rec.sign_out_after_game;
                    // Wait for `HostEvent::Hello { supports_eco_policy, .. }` before pushing newer
                    // `SetEcoPolicy` / `SetMuteInBackground` frames so older live `pol.exe` hosts
                    // don't disconnect on unrecognized JSON command variants.
                    sess.supports_eco_policy = false;
                    sess.external_live = false;
                    sess.last_pushed_focus = None;
                    if rec.signed_in && !rec.sign_out_after_game {
                        sess.lamp = AccountLamp::SignedIn;
                        sess.signed_in = true;
                        sess.status_text = "Signed in".into();
                        sess.started_at = None;
                        sess.started_clock = None;
                    } else {
                        sess.lamp = AccountLamp::Game;
                        sess.status_text = "In game".into();
                        let (stamp, started) = restored_game_start(
                            rec.started_unix,
                            rec.start_time,
                            crate::util::unix_now_secs(),
                        );
                        sess.started_unix = Some(stamp);
                        sess.started_at = Some(started);
                        sess.started_clock = rec
                            .started_clock
                            .or_else(|| Some(chrono::Local::now().format("%H:%M").to_string()));
                        let _ = self.supervisor.send(&acc.id, HostCommand::SetEcoMode(acc.eco));
                        self.suspend_social_for_account(&acc.id);
                    }
                }
            }
            self.sync_live_sessions_file();
        }

        // Layer 2 safety net: detect any already-open FFXI window matching a configured account
        // name (e.g. launched externally or by a pre-reattach host) so auto pre-sign-in won't
        // log in a second time and disconnect the live character.
        for acc in self.config.accounts.clone() {
            self.detect_external_game(&acc);
        }
    }

}


#[cfg(not(target_os = "windows"))]
pub(super) fn prepare_wire_spec(
    mut spec: LaunchSpec,
    inst: &Installation,
    monitors: &[MonitorInfo],
) -> LaunchSpec {
    runner::prepare_spec_for_wine_with_monitors(&mut spec, inst, Some(monitors));
    spec
}

#[cfg(target_os = "windows")]
pub(super) fn prepare_wire_spec(
    spec: LaunchSpec,
    _inst: &Installation,
    _monitors: &[MonitorInfo],
) -> LaunchSpec {
    spec
}

/// Instant cannot be serialized. Recover the original game clock once on
/// reattachment, then keep using monotonic elapsed time until the host exits.
pub(super) fn restored_game_start(
    saved: Option<u64>,
    host_filetime: u64,
    now_secs: u64,
) -> (u64, Instant) {
    // pol.exe reports creation time as a Windows FILETIME, including under Wine.
    // An older record may have no process timestamp or no game timestamp.
    let earliest = (host_filetime / 10_000_000).saturating_sub(11_644_473_600);
    let now = Instant::now();
    if let Some(stamp) = saved
        && stamp > 0
        && stamp >= earliest
        && stamp <= now_secs
        && let Some(started) = now.checked_sub(std::time::Duration::from_secs(now_secs - stamp))
    {
        return (stamp, started);
    }
    (now_secs, now)
}

pub(super) fn resolve_hook_dll_path(raw: Option<&str>, dll_name: &str) -> Option<PathBuf> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = Path::new(trimmed);
    if p.is_file()
        && p.file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(dll_name))
    {
        return Some(p.to_path_buf());
    }
    let dir = crate::discovery::configured_tool_dir(trimmed, dll_name)?;
    let found = crate::util::join_case_insensitive(&dir, std::ffi::OsStr::new(dll_name));
    found.is_file().then_some(found)
}

pub(super) fn extract_pol_error_codes(text: &str) -> Vec<u32> {
    let bytes = text.as_bytes();
    let mut codes = Vec::new();
    let mut i = 0usize;
    while i + 4 < bytes.len() {
        if bytes[i].eq_ignore_ascii_case(&b'p')
            && bytes[i + 1].eq_ignore_ascii_case(&b'o')
            && bytes[i + 2].eq_ignore_ascii_case(&b'l')
            && bytes[i + 3] == b'-'
            && bytes[i + 4].is_ascii_digit()
        {
            let mut j = i + 4;
            let mut val = 0u32;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                val = val
                    .saturating_mul(10)
                    .saturating_add(u32::from(bytes[j] - b'0'));
                j += 1;
            }
            codes.push(val);
            i = j;
        } else {
            i += 1;
        }
    }
    codes
}

pub(super) fn reason_indicates_maintenance(reason: &str) -> bool {
    if reason.to_ascii_lowercase().contains("maintenance") {
        return true;
    }
    extract_pol_error_codes(reason)
        .into_iter()
        .any(|c| c == 1037 || (1152..=1186).contains(&c))
}

/// Returns `Some(block_reason)` when automatic crash relaunch must be suppressed to honor
/// "Never during maintenance" and prevent Square Enix authentication lockouts.
pub(super) fn auto_relaunch_block_reason(
    reason: &str,
    maintenance_active: bool,
) -> Option<&'static str> {
    if maintenance_active || reason_indicates_maintenance(reason) {
        return Some("PlayOnline maintenance detected");
    }
    for code in extract_pol_error_codes(reason) {
        if matches!(
            code,
            202..=205 | 221..=252 | 1039 | 5311..=5365
        ) {
            return Some("authentication or account lockout error detected");
        }
    }
    None
}

/// True when `reason` reports a PlayOnline / Square Enix password or OTP refusal that counts
/// toward Square Enix's temporary account lockout threshold.
pub(super) fn reason_indicates_auth_refusal(reason: &str) -> bool {
    extract_pol_error_codes(reason)
        .into_iter()
        .any(|c| matches!(c, 202..=204 | 221..=252 | 5311 | 5312))
}

/// True when `reason` indicates an in-game or PlayOnline network disconnect (`FFXI-4001`,
/// `FFXI-3001`, `POL-0011`, R0 drop, connection timeout) that should reconnect with backoff.
pub(super) fn reason_indicates_network_disconnect(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    // Older hosts reported local Windower startup failures as "Timed out".
    // They should use the ordinary failure policy, not network retries.
    if lower.starts_with("timed out waiting for windower hook.dll (windower.signal-injection)")
        || lower.starts_with(r"timed out acquiring local\crystalwindowermmflock (rc=")
    {
        return false;
    }
    if [
        "ffxi-4001",
        "ffxi-3001",
        "ffxi-3305",
        "ffxi-3322",
        "disconnected",
        "connection lost",
        "session ended during gameplay",
        "timed out",
        "unreachable",
        "failed to connect",
        "connection reset",
        "network error",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return true;
    }
    extract_pol_error_codes(reason)
        .into_iter()
        .any(|c| matches!(c, 11 | 19 | 33 | 1160 | 1161 | 3001 | 3305 | 3322 | 4001))
}

/// Escalating reconnect delay (`5s -> 1m -> 2m -> 5m`) for in-game network disconnects.
pub(super) const fn network_disconnect_backoff_secs(streak: u8) -> u64 {
    match streak {
        0 => 5,
        1 => 60,
        2 => 120,
        _ => 300,
    }
}

/// Order pre-sign-in candidates in `75ms` SYN-spaced waves grouped by canonical OTP pacing
/// bucket (`totp:<sha256>` / `se:...` / `acc:...`) so every distinct bucket claims wave 0 first.
pub(super) fn plan_presign_order(candidates: &[(usize, String)]) -> Vec<(usize, u64)> {
    let mut group_order: Vec<&str> = Vec::new();
    let mut buckets: HashMap<&str, VecDeque<usize>> = HashMap::new();
    for (idx, se_key) in candidates {
        let key = se_key.as_str();
        if !buckets.contains_key(key) {
            group_order.push(key);
        }
        buckets.entry(key).or_default().push_back(*idx);
    }
    let mut ordered: Vec<(usize, u64)> = Vec::with_capacity(candidates.len());
    let mut slot = 0u64;
    loop {
        let mut progressed = false;
        for &key in &group_order {
            if let Some(q) = buckets.get_mut(key)
                && let Some(idx) = q.pop_front()
            {
                ordered.push((idx, slot * PRESIGN_SYN_SPACING_MS));
                slot += 1;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    ordered
}
