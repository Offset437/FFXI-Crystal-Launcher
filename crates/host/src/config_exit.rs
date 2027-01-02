//! Let Config finish a deferred settings save while Windower is still available.
//! At FFXI mode 160 (exiting) the game can still run the worker. Waiting during
//! WM_DESTROY is already too late. Never pause a normal frame or an ordinary zone.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
#[cfg(all(windows, target_arch = "x86"))]
use std::{sync::atomic::AtomicU32, time::Instant};

// Config 2.0.1.16 defers a settings update for two seconds. Use one budget across
// all eligible workers, allowing for scheduler delay. Never wait on an old worker.
const MAX_MS: u32 = 2250;
const TICKS_PER_MS: u64 = 10_000;

// One pass per game, including when no worker was pending. A host can play
// again without exiting if Keep Signed In is enabled.
#[derive(Default)]
struct ExitCheck(AtomicBool);

impl ExitCheck {
    fn claim(&self, mode: Option<u32>) -> bool {
        mode == Some(160) && !self.0.swap(true, Ordering::AcqRel)
    }

    fn reset(&self) {
        self.0.store(false, Ordering::Release);
    }
}

fn remaining(created: u64, captured: u64, elapsed: Duration) -> Option<u32> {
    // System time can lag thread creation by one Windows clock tick. Skip
    // a larger clock change and always enforce the independent monotonic cap.
    if created == 0 || created.saturating_sub(captured) > 16 * TICKS_PER_MS {
        return None;
    }
    let age = captured.saturating_sub(created) / TICKS_PER_MS;
    let used = age.checked_add(elapsed.as_millis().try_into().ok()?)?;
    MAX_MS
        .checked_sub(u32::try_from(used).ok()?)
        .filter(|&ms| ms != 0)
}

#[cfg(all(windows, target_arch = "x86"))]
mod win {
    use super::*;
    use crate::win32_util::win::{is_running_under_wine, module_from_address, resolve_system_proc};
    use std::{ffi::c_void, mem, ptr};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME, WAIT_OBJECT_0},
        System::{
            Diagnostics::ProcessSnapshotting::{
                HPSS, HPSSWALK, PSS_ALLOCATOR, PSS_CAPTURE_FLAGS, PSS_CAPTURE_THREADS,
                PSS_THREAD_ENTRY, PSS_THREAD_FLAGS_TERMINATED, PSS_WALK_INFORMATION_CLASS,
                PSS_WALK_THREADS,
            },
            LibraryLoader::GetModuleHandleA,
            Threading::{
                GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, GetProcessIdOfThread,
                GetThreadTimes, OpenThread, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SYNCHRONIZE,
                WaitForSingleObject,
            },
        },
    };

    static CHECK: ExitCheck = ExitCheck(AtomicBool::new(false));
    static WAITED: AtomicU32 = AtomicU32::new(0);
    static TIMED_OUT: AtomicU32 = AtomicU32::new(0);

    pub(crate) fn reset() {
        WAITED.store(0, Ordering::Release);
        TIMED_OUT.store(0, Ordering::Release);
        CHECK.reset();
    }

    pub(crate) fn take_result() -> Option<(u32, u32)> {
        let ms = WAITED.swap(0, Ordering::AcqRel);
        let timeouts = TIMED_OUT.swap(0, Ordering::AcqRel);
        (ms != 0).then_some((ms, timeouts))
    }

    fn ticks(time: FILETIME) -> u64 {
        (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
    }

    // This API isn't available in every supported runtime. Resolve it at use so
    // older KERNEL32 builds and Wine can still load the game host.
    unsafe fn for_each_thread(mut visit: impl FnMut(&PSS_THREAD_ENTRY)) -> Option<()> {
        type Ptr = *mut c_void;
        macro_rules! proc {
            ($name:literal, $($arg:ty),+) => {{
                let f = resolve_system_proc(c"kernel32.dll", $name)?;
                mem::transmute::<unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn($($arg),+) -> u32>(f)
            }};
        }
        unsafe {
            let capture = proc!(
                c"PssCaptureSnapshot",
                Ptr,
                PSS_CAPTURE_FLAGS,
                u32,
                *mut HPSS
            );
            let free = proc!(c"PssFreeSnapshot", Ptr, HPSS);
            let create = proc!(c"PssWalkMarkerCreate", *const PSS_ALLOCATOR, *mut HPSSWALK);
            let close = proc!(c"PssWalkMarkerFree", HPSSWALK);
            let walk = proc!(
                c"PssWalkSnapshot",
                HPSS,
                PSS_WALK_INFORMATION_CLASS,
                HPSSWALK,
                Ptr,
                u32
            );
            let process = GetCurrentProcess();
            let mut snapshot = ptr::null_mut();
            let mut marker = ptr::null_mut();
            // Thread metadata in this process only. No memory, handles, stacks or register contexts.
            if capture(process, PSS_CAPTURE_THREADS, 0, &mut snapshot) != 0 {
                return None;
            }
            if create(ptr::null(), &mut marker) == 0 {
                let mut entry: PSS_THREAD_ENTRY = mem::zeroed();
                while walk(
                    snapshot,
                    PSS_WALK_THREADS,
                    marker,
                    ptr::from_mut(&mut entry).cast(),
                    size_of::<PSS_THREAD_ENTRY>() as u32,
                ) == 0
                {
                    visit(&entry);
                }
                close(marker);
            }
            free(process, snapshot);
        }
        Some(())
    }

    fn start_time() -> (Instant, u64) {
        let start = Instant::now();
        unsafe {
            let mut wall = mem::zeroed();
            windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime(&mut wall);
            (start, ticks(wall))
        }
    }

    unsafe fn wait(id: u32, created: u64, clock: (Instant, u64)) -> Option<bool> {
        let (started, captured) = clock;
        remaining(created, captured, started.elapsed())?;
        unsafe {
            let thread = OpenThread(THREAD_QUERY_LIMITED_INFORMATION | THREAD_SYNCHRONIZE, 0, id);
            if thread.is_null() {
                return None;
            }
            let mut birth: FILETIME = mem::zeroed();
            let (mut exit, mut kernel, mut user) = (birth, birth, birth);
            // The worker can finish and its ID can be reused after the snapshot.
            let result = (GetProcessIdOfThread(thread) == GetCurrentProcessId()
                && GetThreadTimes(thread, &mut birth, &mut exit, &mut kernel, &mut user) != 0
                && ticks(birth) == created)
                .then(|| remaining(created, captured, started.elapsed()))
                .flatten()
                .map(|ms| WaitForSingleObject(thread, ms) == WAIT_OBJECT_0);
            CloseHandle(thread);
            result
        }
    }

    #[test]
    fn native_metadata_finds_only_our_live_test_worker() {
        if is_running_under_wine() {
            return;
        }
        use std::sync::mpsc::channel;
        let (ready, identity) = channel();
        let (finish, signaled) = channel();
        let job = std::thread::spawn(move || {
            ready.send(unsafe { GetCurrentThreadId() }).unwrap();
            let _ = signaled.recv_timeout(Duration::from_secs(4));
        });
        let expected = identity.recv().unwrap();
        let mut found = None;
        let started = start_time();
        unsafe {
            for_each_thread(|entry| {
                if entry.ThreadId == expected {
                    found = Some(*entry);
                }
            })
            .expect("thread metadata available on native Windows");
            let entry = found.expect("worker found in this host");
            assert_eq!(entry.ProcessId, GetCurrentProcessId());
            assert!(!module_from_address(entry.Win32StartAddress as usize).is_null());
            let created = ticks(entry.CreateTime);
            assert_eq!(wait(expected, created ^ 1, started), None);
            let permit = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                let _ = finish.send(());
            });
            assert_eq!(wait(expected, created, started), Some(true));
            permit.join().unwrap();
        }
        job.join().unwrap();
    }

    pub(crate) fn on_world_mode(mode: Option<u32>) {
        if !CHECK.claim(mode) || is_running_under_wine() {
            return;
        }
        unsafe {
            let config = GetModuleHandleA(c"Config.dll".as_ptr().cast());
            if config.is_null() || GetModuleHandleA(c"Hook.dll".as_ptr().cast()).is_null() {
                return;
            }
            let started = start_time();
            let caller = GetCurrentThreadId();
            let mut pending = Vec::new();
            let _ = for_each_thread(|entry| {
                if entry.ThreadId == caller
                    || entry.Flags & PSS_THREAD_FLAGS_TERMINATED != 0
                    || entry.ProcessId != GetCurrentProcessId()
                    || module_from_address(entry.Win32StartAddress as usize) != config
                {
                    return;
                }
                pending.push((entry.ThreadId, ticks(entry.CreateTime)));
            });
            // Release snapshot resources before waiting. Never suspend, change
            // or terminate a thread. Neither a missing API nor a slow worker
            // should prevent the normal exit path from continuing.
            for (id, created) in pending {
                if let Some(done) = wait(id, created, started) {
                    if !done {
                        TIMED_OUT.fetch_add(1, Ordering::Relaxed);
                    }
                    WAITED.store(
                        (started.0.elapsed().as_millis() as u32).max(1),
                        Ordering::Release,
                    );
                }
            }
        }
    }
}

#[cfg(all(windows, target_arch = "x86"))]
pub(crate) use win::{on_world_mode, reset, take_result};

#[cfg(test)]
mod tests {
    use super::{Duration, ExitCheck, MAX_MS, TICKS_PER_MS, remaining};

    #[test]
    fn check_only_on_first_exit_frame_in_each_game() {
        let check = ExitCheck::default();
        for mode in [None, Some(64), Some(112), Some(96), Some(144), Some(96)] {
            assert!(!check.claim(mode));
        }
        assert!(check.claim(Some(160)));
        assert!(!check.claim(Some(160)));
        assert!(!check.claim(Some(96)));
        assert!(!check.claim(Some(160)));
        check.reset();
        assert!(check.claim(Some(160)));
    }

    #[test]
    fn wait_budget_counts_worker_age_and_time_spent_on_other_workers() {
        let budget =
            |age: u64, spent| remaining(1, 1 + age * TICKS_PER_MS, Duration::from_millis(spent));
        assert_eq!(budget(0, 0), Some(MAX_MS));
        assert_eq!(budget(1113, 0), Some(1137));
        assert_eq!(budget(1113, 886), Some(251));
        assert_eq!(budget(0, MAX_MS as u64), None);
        assert_eq!(budget(4_000, 0), None);
        assert_eq!(remaining(2, 1, Duration::ZERO), Some(MAX_MS));
        assert_eq!(remaining(17 * TICKS_PER_MS, 1, Duration::ZERO), None);
        assert_eq!(remaining(0, 1, Duration::ZERO), None);
        assert_eq!(remaining(1, u64::MAX, Duration::ZERO), None);
    }
}
