//! Uploads from the browser, sent in pieces over the encrypted WebSocket.
//!
//! The partial file is "<dest>.part", next to the destination and not hidden.
//! Extended attributes on it record which upload it belongs to: a key the
//! browser makes from the file (size and modification time), and the total
//! length. The current offset is simply the size of the .part, since pieces
//! are only appended in order. So dropping the same file into the same folder
//! again resumes where it stopped, even after either side restarted.
//!
//! On the last byte the .part is hard-linked to the destination and removed.
//! Unlike rename(), link() fails when the destination exists, so an existing
//! file is never overwritten.

use crate::files::{err, ok, require_abs, Reply};
use serde_json::json;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const XATTR_ID: &str = "user.livetty.upload_id";
const XATTR_LEN: &str = "user.livetty.upload_length";

fn part_of(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

fn stored_len(part: &Path) -> Option<u64> {
    let v = xattr::get(part, XATTR_LEN).ok()??;
    String::from_utf8(v).ok()?.parse().ok()
}

/// An error the browser should answer by asking for the offset again.
fn retry(code: u16, msg: impl Into<String>) -> Reply {
    (code, json!({"error": msg.into(), "retry": true}))
}

/// Start an upload, or find the one already started for the same file.
/// Replies with the offset to continue from.
pub fn open(path: &str, size: u64, key: &str) -> Reply {
    let dest = match require_abs(path) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if dest.exists() {
        return err(409, format!("file already exists: {}", dest.display()));
    }
    if !dest.parent().is_some_and(|d| d.is_dir()) {
        return err(404, format!("target directory does not exist: {}", dest.display()));
    }
    let part = part_of(&dest);
    let file = match OpenOptions::new().write(true).create_new(true).open(&part) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let Ok(Some(id)) = xattr::get(&part, XATTR_ID) else {
                return err(409, format!("{} exists and was not created by livetty", part.display()));
            };
            if id == key.as_bytes() && stored_len(&part) == Some(size) {
                let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(u64::MAX);
                if have == size {
                    return finish(&dest, &part, size);
                }
                if have < size {
                    return ok(json!({"offset": have}));
                }
            }
            // A leftover from an earlier upload to the same place is ours to
            // start over.
            match OpenOptions::new().write(true).open(&part) {
                Ok(f) => f,
                Err(e) => return err(500, format!("cannot open {}: {e}", part.display())),
            }
        }
        Err(e) => return err(500, format!("cannot create {}: {e}", part.display())),
    };
    if file.try_lock().is_err() {
        return retry(423, "another upload to this file is in progress");
    }
    let setup = file
        .set_len(0)
        .and_then(|_| xattr::set(&part, XATTR_ID, key.as_bytes()))
        .and_then(|_| xattr::set(&part, XATTR_LEN, size.to_string().as_bytes()));
    if let Err(e) = setup {
        let _ = std::fs::remove_file(&part);
        return err(500, format!("cannot set up {}: {e}", part.display()));
    }
    if size == 0 {
        return finish(&dest, &part, 0);
    }
    ok(json!({"offset": 0}))
}

/// Append one piece at `offset`, which must be where the .part ends.
pub fn write(path: &str, key: &str, offset: u64, data: &[u8]) -> Reply {
    let dest = match require_abs(path) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let part = part_of(&dest);
    match xattr::get(&part, XATTR_ID) {
        Ok(Some(v)) if v == key.as_bytes() => {}
        _ => return err(404, "upload not found"),
    }
    let Some(total) = stored_len(&part) else {
        return err(404, "upload not found");
    };
    let mut file = match OpenOptions::new().write(true).open(&part) {
        Ok(f) => f,
        Err(_) => return err(404, "upload not found"),
    };
    // Held until this function returns, including the final link.
    if file.try_lock().is_err() {
        return retry(423, "another request is writing this upload");
    }
    let len = match file.metadata() {
        Ok(m) => m.len(),
        Err(e) => return err(500, e.to_string()),
    };
    if offset != len {
        return retry(409, format!("offset mismatch, server has {len} bytes"));
    }
    if len + data.len() as u64 > total {
        return err(400, "more data than the declared size");
    }
    let written = file
        .seek(SeekFrom::Start(len))
        .and_then(|_| file.write_all(data))
        .and_then(|_| file.flush());
    if let Err(e) = written {
        return err(500, format!("write failed: {e}"));
    }
    let end = len + data.len() as u64;
    if end == total {
        return finish(&dest, &part, total);
    }
    ok(json!({"offset": end}))
}

fn finish(dest: &Path, part: &Path, total: u64) -> Reply {
    if let Err(e) = std::fs::hard_link(part, dest) {
        if e.kind() != ErrorKind::AlreadyExists {
            return err(500, format!("cannot create {}: {e}", dest.display()));
        }
        // Someone created the destination during the upload. Drop the .part
        // so a retry starts over and reports the clash.
        let _ = std::fs::remove_file(part);
        return err(409, format!("file already exists: {}", dest.display()));
    }
    // dest shares the inode, so this also clears them from the result.
    let _ = xattr::remove(dest, XATTR_ID);
    let _ = xattr::remove(dest, XATTR_LEN);
    let _ = std::fs::remove_file(part);
    ok(json!({"offset": total, "done": true}))
}
