use super::process::terminate_spawned_child;
#[cfg(not(target_os = "windows"))]
use super::{PendingSiblingsMap, SiblingSpawnOutcome};
use super::{ActiveHost, SessionEvent};
use crate::logging::LogRing;
use crystal_ipc::{
    accept_server_handshake, read_frame, write_frame, HostCommand, HostEvent, LogLevel,
    RuntimeStage, WireError,
};
use std::collections::HashMap;
use std::net::{TcpListener, TcpStream};
#[cfg(not(target_os = "windows"))]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(super) struct SessionDriveCtx<'a> {
    pub account_id: &'a str,
    pub session_id: u64,
    pub detached: &'a AtomicBool,
    pub connected: &'a Arc<AtomicBool>,
    pub supports_sibling_spawn: &'a Arc<AtomicBool>,
    pub hosts: &'a Arc<Mutex<HashMap<String, ActiveHost>>>,
    #[cfg(not(target_os = "windows"))]
    pub prefix_key: Option<&'a PathBuf>,
    #[cfg(not(target_os = "windows"))]
    pub pending_siblings: &'a PendingSiblingsMap,
    pub evt_tx: &'a Sender<SessionEvent>,
    pub logs: &'a LogRing,
}

impl SessionDriveCtx<'_> {
    // Both startup and reattachment publish one terminal stage. An explicit
    // host result need not wait for a wrapper process to exit.
    pub(super) fn finish(
        &self,
        clean: bool,
        reported: Option<i32>,
        reap: impl FnOnce() -> Option<i32>,
    ) -> i32 {
        let publish = |code| {
            if !self.detached.load(Ordering::Acquire) {
                let _ = self.evt_tx.send(SessionEvent {
                    account_id: self.account_id.to_string(),
                    event: HostEvent::Stage(RuntimeStage::Exited { code }),
                });
            }
        };
        if let Some(code) = reported {
            publish(code);
            reap();
            return code;
        }
        let code = reap()
            .filter(|&code| code != 0)
            .unwrap_or(if clean { 0 } else { -1 });
        publish(code);
        code
    }
}

fn can_terminate_spawned_child(ctx: &SessionDriveCtx<'_>) -> bool {
    #[cfg(target_os = "windows")]
    {
        let _ = ctx;
        true
    }
    #[cfg(not(target_os = "windows"))]
    {
        ctx.hosts.lock().ok().is_some_and(|guard| {
            !super::has_remaining_prefix_sibling(&guard, ctx.prefix_key, Some(ctx.account_id))
        })
    }
}

#[cfg(any(target_os = "windows", test))]
pub(super) fn update_host_child_pid_from_hello(
    hosts: &Arc<Mutex<HashMap<String, ActiveHost>>>,
    account_id: &str,
    session_id: u64,
    pid: u32,
) {
    if pid == 0 {
        return;
    }
    if let Ok(mut guard) = hosts.lock()
        && let Some(host) = guard.get_mut(account_id)
        && host.session_id == session_id
    {
        host.child_pid = Some(pid);
    }
}

pub(super) fn accept_and_drive(
    listener: TcpListener,
    token: [u8; 32],
    mut child: Option<&mut std::process::Child>,
    used_ashita_cli: bool,
    cmd_rx: Receiver<Option<HostCommand>>,
    writer_close_tx: Sender<Option<HostCommand>>,
    ctx: &SessionDriveCtx<'_>,
) -> Result<(bool, Option<i32>), WireError> {
    listener.set_nonblocking(true)?;
    let connect_budget_secs = if cfg!(target_os = "linux") { 90 } else { 30 };
    let connect_started = Instant::now();
    let connect_deadline = connect_started + Duration::from_secs(connect_budget_secs);
    let mut child_exit_at: Option<(Instant, i32)> = None;
    let stream = loop {
        if ctx.detached.load(Ordering::Acquire) {
            if can_terminate_spawned_child(ctx)
                && let Some(proc_child) = child.as_deref_mut()
            {
                terminate_spawned_child(proc_child);
            }
            return Ok((true, Some(0)));
        }
        match listener.accept() {
            Ok((mut s, peer_addr)) => {
                if let Err(err) = s.set_nonblocking(false) {
                    ctx.logs.warn(
                        format!("host::{}", ctx.account_id),
                        format!("Bootstrap socket configuration failed from {peer_addr}: {err}"),
                    );
                    continue;
                }
                let _ = s.set_nodelay(true);
                let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
                match accept_server_handshake(&mut s, &token) {
                    Ok(()) => {
                        let _ = s.set_read_timeout(None);
                        let _ = s.set_write_timeout(None);
                        break s;
                    }
                    Err(err) => {
                        ctx.logs.warn(
                            format!("host::{}", ctx.account_id),
                            format!(
                                "Ignored unauthenticated connection on bootstrap listener from {peer_addr}: {err}"
                            ),
                        );
                        continue;
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if child_exit_at.is_none()
                    && let Some(proc_child) = child.as_deref_mut()
                    && let Ok(Some(status)) = proc_child.try_wait()
                {
                    child_exit_at = Some((Instant::now(), status.code().unwrap_or(-1)));
                }
                if let Some((exited_at, code)) = child_exit_at {
                    // `Ashita-cli.exe` exits with code 0 right after resuming `pol.exe`, so allow
                    // a generous window for the spawned `pol.exe` to connect (45s on cold Linux
                    // Wine/umu-run boots, 15s on Windows).
                    let grace = if used_ashita_cli && code == 0 {
                        Duration::from_secs(if cfg!(target_os = "linux") { 45 } else { 15 })
                    } else {
                        Duration::from_secs(3)
                    };
                    if exited_at.elapsed() >= grace {
                        return Err(WireError::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            if used_ashita_cli {
                                format!(
                                    "Ashita-cli.exe exited ({code}) before pol.exe connected over IPC (on Linux ensure vcrun2022/dotnet48 are installed)"
                                )
                            } else {
                                format!("host process exited ({code}) before connecting over IPC")
                            },
                        )));
                    }
                }
                if Instant::now() >= connect_deadline {
                    if can_terminate_spawned_child(ctx)
                        && let Some(proc_child) = child.as_deref_mut()
                    {
                        terminate_spawned_child(proc_child);
                    }
                    return Err(WireError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "timed out waiting for pol.exe IPC connection",
                    )));
                }
                let poll_sleep = if connect_started.elapsed() < Duration::from_millis(200) {
                    Duration::from_millis(5)
                } else {
                    Duration::from_millis(25)
                };
                thread::sleep(poll_sleep);
            }
            Err(err) => {
                if can_terminate_spawned_child(ctx)
                    && let Some(proc_child) = child.as_deref_mut()
                {
                    terminate_spawned_child(proc_child);
                }
                return Err(WireError::Io(err));
            }
        }
    };

    drive_connected_stream(stream, cmd_rx, writer_close_tx, ctx)
}

pub(super) fn drive_connected_stream(
    mut stream: TcpStream,
    cmd_rx: Receiver<Option<HostCommand>>,
    writer_close_tx: Sender<Option<HostCommand>>,
    ctx: &SessionDriveCtx<'_>,
) -> Result<(bool, Option<i32>), WireError> {
    let mut writer: TcpStream = stream.try_clone()?;
    let acct_for_writer = ctx.account_id.to_string();
    let logs_for_writer = ctx.logs.clone();
    const RUNNING: u8 = 0;
    const SHUTDOWN: u8 = 1;
    const FINAL_STOP: u8 = 2;
    let stop = Arc::new(AtomicU8::new(RUNNING));
    let stop_for_writer = Arc::clone(&stop);
    let explicit_shutdown_sent = || stop.load(Ordering::Acquire) != RUNNING;

    let writer_thread = thread::spawn(move || {
        while let Ok(Some(mut cmd)) = cmd_rx.recv() {
            let is_force_terminate = matches!(cmd, HostCommand::ForceTerminate);
            match cmd {
                HostCommand::Shutdown => stop_for_writer.store(SHUTDOWN, Ordering::Release),
                HostCommand::SignOut | HostCommand::ForceTerminate => {
                    stop_for_writer.store(FINAL_STOP, Ordering::Release);
                }
                _ => {}
            }
            let write_res = write_frame(&mut writer, &cmd);
            cmd.zeroize_secrets();
            if let Err(err) = write_res {
                logs_for_writer.warn(
                    format!("host::{acct_for_writer}"),
                    format!("Command write failed: {err}"),
                );
                if matches!(err, WireError::Io(_)) {
                    break;
                }
            }
            if is_force_terminate {
                break;
            }
        }
    });

    let mut clean_exit_seen = false;
    let mut saw_crash_or_fatal = false;
    let mut in_countdown = false;
    let mut countdown_failed = false;
    let mut reported_exit_code: Option<i32> = None;
    let mut read_err: Option<WireError> = None;
    loop {
        let event = match read_frame::<_, HostEvent>(&mut stream) {
            Ok(Some(ev)) => ev,
            Ok(None) => break,
            Err(WireError::Io(ref io_err))
                if (clean_exit_seen || explicit_shutdown_sent())
                    && matches!(
                        io_err.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::UnexpectedEof
                    ) =>
            {
                break;
            }
            Err(err) => {
                read_err = Some(err);
                break;
            }
        };

        if let HostEvent::Hello {
            supports_eco_policy,
            pid,
            ..
        } = event
        {
            ctx.connected.store(true, Ordering::Release);
            ctx.supports_sibling_spawn
                .store(supports_eco_policy, Ordering::Release);
            #[cfg(target_os = "windows")]
            update_host_child_pid_from_hello(ctx.hosts, ctx.account_id, ctx.session_id, pid);
            #[cfg(not(target_os = "windows"))]
            let _ = pid;
        } else if let HostEvent::SiblingSpawnResult {
            request_id,
            ok,
            pid,
            ref error,
        } = event
        {
            #[cfg(not(target_os = "windows"))]
            if let Ok(mut pending) = ctx.pending_siblings.lock()
                && let Some(req) = pending.remove(&request_id)
            {
                let _ = req.reply_tx.send(SiblingSpawnOutcome {
                    ok,
                    pid,
                    error: error.clone(),
                });
            }
            #[cfg(target_os = "windows")]
            let _ = (request_id, ok, pid, error);
        } else if let HostEvent::Telemetry(t) = &event {
            use crystal_ipc::GameShutdown;
            // Immediate focus/mute/eco frames omit the countdown field.
            if let Some(state) = t.game_shutdown {
                in_countdown = matches!(state, GameShutdown::Requested | GameShutdown::Manual);
            }
            if t.game_shutdown == Some(GameShutdown::Cancelled) {
                // A cancellation in transit must never undo an explicit Force stop.
                let _ = stop.compare_exchange(SHUTDOWN, RUNNING, Ordering::AcqRel, Ordering::Acquire);
            }
        } else if matches!(event, HostEvent::Stage(RuntimeStage::SigningOut | RuntimeStage::SignedIn)) {
            in_countdown = false;
        } else if let HostEvent::Stage(RuntimeStage::Exited { code }) = event {
            // The host closes its writer with this frame. Resolve the result here,
            // then let finish publish it once, even if the socket resets afterwards.
            if code != 0 || (!countdown_failed && (!saw_crash_or_fatal || explicit_shutdown_sent()))
            {
                reported_exit_code = Some(code);
                clean_exit_seen |= code == 0;
            }
            break;
        } else if matches!(
            event,
            HostEvent::CrashNotice { .. } | HostEvent::FatalError { .. }
        ) {
            saw_crash_or_fatal = true;
            countdown_failed |= in_countdown && stop.load(Ordering::Acquire) != FINAL_STOP;
            reported_exit_code.get_or_insert(-1);
        }
        if matches!(
            event,
            HostEvent::Stage(RuntimeStage::SigningOut | RuntimeStage::Disconnected)
        ) && (!saw_crash_or_fatal || explicit_shutdown_sent())
        {
            clean_exit_seen = true;
        }
        if !ctx.detached.load(Ordering::Acquire) {
            if let HostEvent::Log {
                level,
                ref target,
                ref message,
            } = event
            {
                ctx.logs
                    .push(level, format!("{}::{target}", ctx.account_id), message.clone());
            } else if let HostEvent::FatalError { ref message } = event {
                ctx.logs.push(
                    LogLevel::Error,
                    format!("host::{}", ctx.account_id),
                    message.clone(),
                );
            } else if let HostEvent::CrashNotice { ref summary, .. } = event {
                ctx.logs.push(
                    LogLevel::Error,
                    format!("crash::{}", ctx.account_id),
                    summary.clone(),
                );
            }
            let _ = ctx.evt_tx.send(SessionEvent {
                account_id: ctx.account_id.to_string(),
                event,
            });
        }
    }

    ctx.connected.store(false, Ordering::Release);
    #[cfg(not(target_os = "windows"))]
    if let Ok(mut pending) = ctx.pending_siblings.lock() {
        let orphaned: Vec<u64> = pending
            .iter()
            .filter(|(_, req)| req.anchor_session_id == ctx.session_id)
            .map(|(&id, _)| id)
            .collect();
        for id in orphaned {
            if let Some(req) = pending.remove(&id) {
                let _ = req.reply_tx.send(SiblingSpawnOutcome {
                    ok: false,
                    pid: None,
                    error: Some("anchor host disconnected".into()),
                });
            }
        }
    }

    // Drop `cmd_tx` (and any attached `LsbLobbyProxy`) from the active map BEFORE joining
    // `writer_thread` so an in-game `/shutdown` immediately unblocks `cmd_rx.recv()`.
    if let Ok(mut guard) = ctx.hosts.lock()
        && guard
            .get(ctx.account_id)
            .is_some_and(|h| h.session_id == ctx.session_id)
    {
        guard.remove(ctx.account_id);
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = writer_close_tx.send(None);
    drop(writer_close_tx);
    let _ = writer_thread.join();

    if let Some(err) = read_err {
        return Err(err);
    }
    let clean_exit = !countdown_failed && (clean_exit_seen || explicit_shutdown_sent());
    Ok((clean_exit, reported_exit_code))
}
