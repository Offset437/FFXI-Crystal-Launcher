//! Preflight a set of graphics binaries. Recheck each destination at commit time.

use super::{publish_graphics_file, replace_graphics_file};
use crate::util::{case_conflict, sha256_file_hex};
use std::fs;
use std::io;
use std::path::Path;

pub(super) enum Action {
    Current,
    Create,
    Update(String),
}

pub(super) fn plan(
    path: &Path,
    wanted: &str,
    recorded: Option<&String>,
    stock: Option<&str>,
) -> Option<Action> {
    plan_if(path, wanted, |actual| {
        Some(actual) == stock || recorded.map(String::as_str) == Some(actual)
    })
}

pub(super) fn plan_if(
    path: &Path,
    wanted: &str,
    can_replace: impl FnOnce(&str) -> bool,
) -> Option<Action> {
    if case_conflict(path).ok()? {
        return None;
    }
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(Action::Create),
        Ok(meta) if meta.is_file() => {
            let actual = sha256_file_hex(path).ok()?;
            if actual == wanted {
                Some(Action::Current)
            } else if !meta.permissions().readonly() && can_replace(&actual) {
                Some(Action::Update(actual))
            } else {
                None
            }
        }
        _ => None,
    }
}

pub(super) fn write(path: &Path, action: Action, bytes: &[u8]) -> io::Result<()> {
    match action {
        Action::Current => Ok(()),
        Action::Create => publish_graphics_file(path, bytes),
        Action::Update(digest) => {
            replace_graphics_file(path, bytes, || Ok(sha256_file_hex(path)? == digest))
        }
    }
}
