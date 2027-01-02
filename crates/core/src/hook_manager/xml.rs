//! Comment-preserving XML helpers and bounded file I/O for Windower 4 & Ashita v4 configs.

use super::sanitize_meta_text;
use crate::util::{
    ScratchDir, is_real_file, move_new_file, reject_if_symlink, replace_verified,
    write_private_atomic,
};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use crystal_ipc::windower_xml::TagSpan;

const MAX_ORIG_BACKUP_BYTES: u64 = 4 * 1024 * 1024;

pub(super) fn ensure_one_time_orig_backup(target: &Path) -> Result<(), String> {
    let fname = target.file_name().and_then(|s| s.to_str()).unwrap_or("config");
    reject_if_symlink(target).map_err(|_| format!("Refused symbolic link for {fname}."))?;
    if !is_real_file(target) {
        return Ok(());
    }
    let orig_name = format!("{fname}.crystal-orig");
    let orig = target.with_file_name(&orig_name);
    reject_if_symlink(&orig).map_err(|_| format!("Refused symbolic link for {orig_name}."))?;
    if fs::symlink_metadata(&orig).is_err() {
        let mut bytes = Vec::new();
        File::open(target)
            .and_then(|f| f.take(MAX_ORIG_BACKUP_BYTES + 1).read_to_end(&mut bytes))
            .map_err(|e| format!("Read {fname} failed: {e}"))?;
        if bytes.len() as u64 > MAX_ORIG_BACKUP_BYTES {
            return Err(format!(
                "Refused backup for {fname}: file exceeds 4 MiB safety limit."
            ));
        }
        save_checked_config(&orig, None, &bytes)
            .map_err(|e| format!("Backup {orig_name} failed: {e}"))?;
    }
    Ok(())
}

/// The launcher lock does not cover the tool or an editor. Recheck the exact
/// bytes on every retry and never replace a newly created file or a backup.
pub(super) fn save_checked_config(
    path: &Path,
    before: Option<&[u8]>,
    after: &[u8],
) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing config directory"))?;
    let unchanged = || {
        let Some(expected) = before else {
            return Ok(false);
        };
        Ok(read_bounded_bytes(path, expected.len() as u64).as_deref() == Some(expected))
    };
    if before == Some(after) && unchanged()? {
        return Ok(());
    }
    let stage = ScratchDir::new_in(dir, ".crystal-settings")?;
    let staged = stage.path().join("new");
    write_private_atomic(&staged, after)?;
    if before.is_some() {
        replace_verified(dir, &staged, path, unchanged)
    } else {
        move_new_file(&staged, path)
    }
}

pub(super) fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Option<String> {
    String::from_utf8(read_bounded_bytes(path, max_bytes)?).ok()
}

pub(super) fn read_bounded_bytes(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    if !is_real_file(path) {
        return None;
    }
    let mut raw = Vec::new();
    File::open(path).ok()?.take(max_bytes + 1).read_to_end(&mut raw).ok()?;
    (raw.len() as u64 <= max_bytes && !raw.contains(&0)).then_some(raw)
}

/// Strip all `<!-- ... -->` XML comments from `xml`.
pub fn strip_xml_comments(xml: &str) -> String {
    let (mut out, mut rest) = (String::with_capacity(xml.len()), xml);
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        let Some(end) = after.find("-->") else { return out };
        rest = &after[end + 3..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn decode_xml_entities(raw: &str) -> String {
    sanitize_meta_text(&crate::news::decode_xml_entities(raw))
}

pub(super) fn escape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if !c.is_control() => out.push(c),
            _ => {}
        }
    }
    out
}

/// Locate the next uncommented `<tag ...>...</tag>` or `<tag ... />` span starting at `from`.
pub(super) fn find_uncommented_tag(xml: &str, from: usize, tag: &str) -> Option<TagSpan> {
    let (bytes, tb) = (xml.as_bytes(), tag.as_bytes());
    let mut i = from;
    while i < bytes.len() {
        if bytes.get(i..i + 4) == Some(b"<!--") {
            i += 7 + xml[i + 4..].find("-->")?;
            continue;
        }
        if bytes[i] == b'<'
            && bytes.get(i + 1..i + 1 + tb.len()).is_some_and(|s| s.eq_ignore_ascii_case(tb))
            && matches!(bytes.get(i + 1 + tb.len()), Some(b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n'))
        {
            let gt = i + xml[i..].find('>')?;
            let header_end = gt + 1;
            if xml[i..gt].trim_end().ends_with('/') {
                return Some(TagSpan {
                    open_start: i,
                    header_end,
                    inner_end: header_end,
                    close_end: header_end,
                    self_closing: true,
                });
            }
            let mut j = header_end;
            while j < bytes.len() {
                if bytes.get(j..j + 4) == Some(b"<!--") {
                    j += 7 + xml[j + 4..].find("-->")?;
                    continue;
                }
                if bytes.get(j..j + 2) == Some(b"</")
                    && bytes.get(j + 2..j + 2 + tb.len()).is_some_and(|s| s.eq_ignore_ascii_case(tb))
                {
                    let tail = j + 2 + tb.len();
                    let close_gt = xml[tail..].find('>')?;
                    if xml[tail..tail + close_gt].bytes().all(|b| b.is_ascii_whitespace()) {
                        return Some(TagSpan {
                            open_start: i,
                            header_end,
                            inner_end: j,
                            close_end: tail + close_gt + 1,
                            self_closing: false,
                        });
                    }
                }
                j += 1;
            }
            return None;
        }
        i += 1;
    }
    None
}

pub(super) fn extract_tag_value(xml: &str, tag: &str) -> Option<String> {
    let sp = find_uncommented_tag(xml, 0, tag)?;
    (!sp.self_closing).then(|| xml[sp.header_end..sp.inner_end].trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TestDir;

    #[test]
    fn ensure_one_time_orig_backup_caps_read_at_4_mib() {
        let tmp = TestDir::new("xml-backup-cap");
        let small = tmp.join("settings.xml");
        fs::write(&small, b"<settings />").unwrap();
        ensure_one_time_orig_backup(&small).unwrap();
        assert_eq!(
            fs::read(tmp.join("settings.xml.crystal-orig")).unwrap(),
            b"<settings />"
        );

        let huge = tmp.join("huge.xml");
        fs::write(&huge, vec![b'x'; (MAX_ORIG_BACKUP_BYTES as usize) + 1]).unwrap();
        let err = ensure_one_time_orig_backup(&huge).unwrap_err();
        assert!(err.contains("4 MiB"), "unexpected error: {err}");
        assert!(!tmp.join("huge.xml.crystal-orig").exists());
    }
}
