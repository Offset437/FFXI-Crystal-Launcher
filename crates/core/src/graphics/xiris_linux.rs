//! Linux/Proton uses a 32-bit shim next to d3d8.dll and a 64-bit shim next to
//! the helper. Preflight the pair together. A filename alone never proves ownership.

use super::{
    XIRIS_LINUX_D3D12_SHIM32, XIRIS_LINUX_D3D12_SHIM64, XIrisManifest, find_xiris_helper,
    is_allowed_xiris_staged_file, rescue_subdir_logs,
    set_host_exec_permissions, wrapper_path,
};
use crate::graphics::managed::{Action, plan, write};
use crate::util::{
    case_conflict, is_real_dir, is_real_file, sha256_file_hex, sha256_hex,
};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

type Hashes = BTreeMap<String, String>;

// Beta 6 shipped this pair before the manifest recorded helper hashes. MinGW output
// varies by build, so preserve any untracked pair we can't identify exactly.
const BETA6_32: &str = "27e3e129b89487b87a6f3535f1e0baf8e97be568a4c90b8805b3ca2b5f37adb4";
const BETA6_64: &str = "7648f1ca012f2dd5e8c79560cc541b12d73285ea2a5dbcdbe8853d3d9f9fb1dc";
const ROOT: &str = "d3d12.dll";
const NESTED: &str = "xiris/d3d12.dll";
const LEGACY: &str = "linux-helper/d3d12.dll";

fn companion(name: &str) -> bool {
    !name.contains(['/', '\\'])
        && (name == "xiris-helper.exe"
            || (name.ends_with(".dll") && name != "d3d8.dll" && is_allowed_xiris_staged_file(name)))
}

// Only legacy XIris (before 1.0.9) needs copies of the helper and its companion
// DLLs. Avoid rereading large upscaler libraries at every client launch.
fn mirror(dir: &Path, old: &mut Hashes, next: &mut Hashes, installing: bool) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let src = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
            continue;
        };
        if !companion(&name) || !is_real_file(&src) {
            continue;
        }
        let key = format!("linux-helper/{name}");
        let dst = wrapper_path(dir, &key)?;
        if !installing && dst.try_exists()? {
            continue;
        }
        let hash = sha256_file_hex(&src)?;
        let prior = old.remove(&key);
        let Some(action) = plan(&dst, &hash, prior.as_ref(), None) else {
            // Keep the old baseline so a read-only file can be retried after unlock.
            if let Some(digest) = prior {
                next.insert(key, digest);
            }
            continue;
        };
        let exe = name == "xiris-helper.exe";
        match action {
            // A pre-existing untracked copy belongs to the player, even if the
            // same library also appeared at the root of this manual install.
            Action::Current if prior.as_ref() != Some(&hash) => continue,
            Action::Current => {}
            change => {
                // The root DLL stays live. Stage an independent copy so an in-place
                // change to either file cannot modify the other one through a hard link.
                write(&dst, change, &fs::read(&src)?)?;
                if exe {
                    set_host_exec_permissions(&dst);
                }
            }
        }
        next.insert(key, hash);
    }
    Ok(())
}

fn remove_known(dir: &Path, key: &str, known: impl FnOnce(&str) -> bool) {
    if let Ok(path) = wrapper_path(dir, key)
        && fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && !m.permissions().readonly())
        && matches!(case_conflict(&path), Ok(false))
        && sha256_file_hex(&path).is_ok_and(|hash| known(&hash))
    {
        let _ = fs::remove_file(path);
    }
}

fn prune(dir: &Path, old: &Hashes) {
    for (key, digest) in old {
        if !matches!(key.as_str(), ROOT | NESTED | LEGACY)
            && !key.strip_prefix("linux-helper/").is_some_and(companion)
        {
            continue;
        }
        remove_known(dir, key, |hash| hash == digest);
    }
}

/// Ordinary launches fill gaps. Only an explicit install updates the recorded
/// copies or prunes stale companions.
pub(super) fn sync(dir: &Path, previous: Option<Hashes>) -> io::Result<Hashes> {
    let installing = previous.is_some();
    let mut old = previous.unwrap_or_default();
    let Some(helper) = find_xiris_helper(dir) else {
        return Ok(old);
    };
    if XIRIS_LINUX_D3D12_SHIM32.is_empty() || XIRIS_LINUX_D3D12_SHIM64.is_empty() {
        return Ok(old);
    }
    let legacy = helper.parent() == Some(dir);
    let peer = if legacy { LEGACY } else { NESTED };
    let mut pair = Vec::with_capacity(2);
    for (key, bytes, stock) in [
        (peer, XIRIS_LINUX_D3D12_SHIM64, BETA6_64),
        (ROOT, XIRIS_LINUX_D3D12_SHIM32, BETA6_32),
    ] {
        let Ok(dst) = wrapper_path(dir, key) else {
            return Ok(old);
        };
        let hash = sha256_hex(bytes);
        let Some(action) = plan(&dst, &hash, old.get(key), Some(stock)) else {
            return Ok(old);
        };
        pair.push((key, dst, bytes, hash, action));
    }
    let mut next = Hashes::new();
    if legacy {
        let folder = wrapper_path(dir, "linux-helper")?;
        crate::util::create_dirs_confined(dir, &folder)?;
        mirror(dir, &mut old, &mut next, installing)?;
    }
    for (key, dst, bytes, hash, action) in pair {
        write(&dst, action, bytes)?;
        old.remove(key);
        next.insert(key.to_owned(), hash);
    }
    if installing {
        prune(dir, &old);
        if !legacy && is_real_dir(&dir.join("linux-helper")) {
            rescue_subdir_logs(dir, "linux-helper");
            let _ = fs::remove_dir(dir.join("linux-helper"));
        }
    }
    Ok(next)
}

pub(super) fn remove(dir: &Path, manifest: Option<&XIrisManifest>) {
    if let Some(manifest) = manifest {
        prune(dir, &manifest.linux_sha256);
    }
    // Manual installations and older releases can have no manifest.
    for (key, bytes, stock) in [
        (ROOT, XIRIS_LINUX_D3D12_SHIM32, BETA6_32),
        (NESTED, XIRIS_LINUX_D3D12_SHIM64, BETA6_64),
        (LEGACY, XIRIS_LINUX_D3D12_SHIM64, BETA6_64),
    ] {
        remove_known(dir, key, |hash| {
            hash == stock || (!bytes.is_empty() && hash == sha256_hex(bytes))
        });
    }
}

#[cfg(test)]
mod preservation_checks {
    use super::*;
    use crate::util::TestDir;

    #[test]
    fn legacy_companion_creates_independent_copies() {
        let root = TestDir::new("xiris-copy");
        let src = root.join("dxil.dll");
        let dst = root.join("linux-helper/dxil.dll");
        fs::create_dir(dst.parent().unwrap()).unwrap();
        fs::write(&src, b"stock").unwrap();
        let mut next = Hashes::new();
        mirror(&root, &mut Hashes::new(), &mut next, true).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"stock");
        assert_eq!(next["linux-helper/dxil.dll"], sha256_hex(b"stock"));
        fs::write(&dst, b"player edit").unwrap();
        assert_eq!(fs::read(&src).unwrap(), b"stock");
        fs::write(&src, b"upgrade").unwrap();
        mirror(&root, &mut next, &mut Hashes::new(), true).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"player edit");
    }
}
