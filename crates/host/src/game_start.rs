//! Reject an unreadable stock startup resource before handing off to FFXI.
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const ROOT_DAT: &str = "ROM/0/0.DAT";

fn prefix<const N: usize>(path: &Path) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    File::open(path)?.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn preflight(root: &Path, cancelled: &AtomicBool) -> Result<usize, String> {
    // Do not impose the stock path on modded or virtual resource tables. Never pin
    // the DAT, hash its contents, or make other clients wait for this one.
    if !matches!(prefix(&root.join("VTABLE.DAT")), Ok([1]))
        || !matches!(prefix(&root.join("FTABLE.DAT")), Ok([0, 0]))
    {
        return Ok(0);
    }
    let path = root.join(ROOT_DAT);
    probe(
        || prefix::<16>(&path).map(drop),
        std::thread::sleep,
        cancelled,
    )
}

fn probe(
    mut read: impl FnMut() -> io::Result<()>,
    mut wait: impl FnMut(Duration),
    cancelled: &AtomicBool,
) -> Result<usize, String> {
    // Win32 sharing and byte-range lock violations. Access denied, missing and
    // short files need attention instead of another account sign-in.
    const BACKOFF_MS: [u64; 7] = [25, 50, 100, 200, 300, 400, 500];
    let mut retries = 0;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err("FFXI launch cancelled".into());
        }
        let Err(err) = read() else { return Ok(retries) };
        let reason = match err.raw_os_error() {
            Some(code @ (32 | 33)) => {
                if let Some(&ms) = BACKOFF_MS.get(retries) {
                    wait(Duration::from_millis(ms));
                    retries += 1;
                    continue;
                }
                format!(
                    "is busy (Win32 {code}). Close any tools updating the game, then press Play again."
                )
            }
            _ if err.kind() == io::ErrorKind::UnexpectedEof => {
                "is too short. Check the game files before trying again.".to_string()
            }
            Some(code) => {
                format!("could not be read (Win32 {code}). Check the game files and permissions.")
            }
            None => "could not be read. Check the game files and permissions.".to_string(),
        };
        return Err(format!(
            "{} {ROOT_DAT} {reason}",
            crystal_ipc::GAME_DATA_ERROR
        ));
    }
}

/// A failed GameStart may leave the POL status unchanged. Prefer the more
/// specific POL explanation whenever one exists.
pub(crate) fn failure(rc: i32, code: i32, message: &str) -> Option<String> {
    if !message.is_empty() {
        return Some(if code == 0 {
            format!("FFXI disconnected: {message}")
        } else {
            format!("FFXI exited ({code}): {message}")
        });
    }
    if !matches!(code, 0 | -14 | -15) {
        return Some(format!(
            "FFXI exited ({code}): {}",
            crate::polcore_bridge::describe_pol_error(code)
        ));
    }
    (rc < 0).then(|| format!("FFXI GameStart failed (0x{rc:08X})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn a_failed_com_start_cannot_be_reported_as_a_clean_logout() {
        assert!(failure(-1, 0, "").unwrap().contains("GameStart"));
        for rc in [0, 1] {
            for code in [0, -14, -15] {
                assert_eq!(failure(rc, code, ""), None);
            }
        }
        assert!(failure(-1, -202, "").unwrap().contains("POL-0202"));
        assert_eq!(
            failure(0, 0, "FFXI-4001").as_deref(),
            Some("FFXI disconnected: FFXI-4001")
        );
        assert_eq!(
            failure(-1, -515, "Busy").as_deref(),
            Some("FFXI exited (-515): Busy")
        );
    }

    #[test]
    fn retry_waits_only_after_a_transient_open_or_read_error() {
        let mut delays = Vec::new();
        let mut results = [32, 33, 0].into_iter();
        let tries = probe(
            || match results.next().unwrap() {
                0 => Ok(()),
                e => Err(io::Error::from_raw_os_error(e)),
            },
            |d| delays.push(d),
            &AtomicBool::new(false),
        );
        assert_eq!(tries, Ok(2));
        assert_eq!(
            delays,
            [Duration::from_millis(25), Duration::from_millis(50)]
        );
        let cause = probe(
            || Err(io::Error::from_raw_os_error(5)),
            |_| panic!("a permanent error must not delay Play"),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(cause.contains("ROM/0/0.DAT") && cause.contains("5"));
        assert!(!cause.contains("busy"));
    }

    #[test]
    fn persistent_lock_is_bounded_and_cancellation_stops_retries() {
        let mut waited = Duration::ZERO;
        let mut opens = 0;
        let err = probe(
            || {
                opens += 1;
                Err(io::Error::from_raw_os_error(32))
            },
            |d| waited += d,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(err.contains("busy") && err.contains("32"));
        assert!(opens > 1 && waited <= Duration::from_secs(2));
        let cancelled = AtomicBool::new(false);
        let calls = std::cell::Cell::new(0);
        let rc = probe(
            || {
                calls.set(calls.get() + 1);
                Err(io::Error::from_raw_os_error(33))
            },
            |_| cancelled.store(true, Ordering::Release),
            &cancelled,
        );
        assert!(rc.is_err());
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn only_check_the_default_resource_when_the_client_points_at_it() {
        let mut id = [0; 8];
        crystal_ipc::fill_os_random(&mut id).unwrap();
        let root = std::env::temp_dir().join(format!(
            "crystal-data-check-{:016x}",
            u64::from_le_bytes(id)
        ));
        let dat = root.join("ROM/0/0.DAT");
        std::fs::create_dir_all(dat.parent().unwrap()).unwrap();
        let check = || preflight(&root, &AtomicBool::new(false));
        let put = |name: &str, bytes: &[u8]| std::fs::write(root.join(name), bytes).unwrap();
        assert_eq!(check(), Ok(0));
        put("VTABLE.DAT", &[1]);
        put("FTABLE.DAT", &[0, 0]);
        assert!(check().unwrap_err().contains("ROM/0/0.DAT"));
        put("ROM/0/0.DAT", &[]);
        let err = check().unwrap_err();
        assert!(err.contains("too short"));
        assert!(!err.contains("crystal-data-check"));
        let custom = b"custom-content-ok";
        put("ROM/0/0.DAT", custom);
        assert_eq!(check(), Ok(0));
        assert_eq!(std::fs::read(&dat).unwrap(), custom);
        std::fs::remove_file(&dat).unwrap();
        put("FTABLE.DAT", &[1, 0]);
        assert_eq!(check(), Ok(0));
        put("VTABLE.DAT", &[2]);
        put("FTABLE.DAT", &[0, 0]);
        assert_eq!(check(), Ok(0));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
