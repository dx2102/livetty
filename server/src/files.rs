//! File operations behind the browser's file sidebar and editor.
//!
//! They used to be plain HTTP endpoints. Now they are requests on the
//! encrypted WebSocket (see rpc.rs), so paths and contents stay hidden from
//! the tunnel. Each returns an HTTP-like status and a JSON body.

use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const READ_MAX: u64 = 2 * 1024 * 1024; // 2 MiB
/// Largest download piece one request may ask for.
const PIECE_MAX: u64 = 1024 * 1024;

pub type Reply = (u16, Value);

pub fn ok(v: Value) -> Reply {
    (200, v)
}

pub fn err(code: u16, msg: impl Into<String>) -> Reply {
    (code, json!({"error": msg.into()}))
}

pub fn require_abs(p: &str) -> Result<PathBuf, Reply> {
    let path = PathBuf::from(p);
    if !path.is_absolute() {
        return Err(err(400, "path must be absolute"));
    }
    Ok(path)
}

pub fn mtime_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn list_dir(path: &str) -> Reply {
    let path = match require_abs(path) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let rd = match std::fs::read_dir(&path) {
        Ok(rd) => rd,
        Err(e) => return err(404, format!("{e}")),
    };
    let mut entries: Vec<Value> = vec![];
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        let meta = ent.metadata().ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        entries.push(json!({
            "name": name,
            "is_dir": is_dir,
            "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
            "mtime_ms": meta.as_ref().map(mtime_ms).unwrap_or(0),
        }));
    }
    entries.sort_by(|a, b| {
        let (ad, bd) = (a["is_dir"].as_bool().unwrap(), b["is_dir"].as_bool().unwrap());
        bd.cmp(&ad)
            .then_with(|| a["name"].as_str().unwrap().cmp(b["name"].as_str().unwrap()))
    });
    ok(json!({"path": path, "entries": entries}))
}

pub fn read_file(path: &str) -> Reply {
    let path = match require_abs(path) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(e) => return err(404, format!("{e}")),
    };
    if !meta.is_file() {
        return err(400, "not a regular file");
    }
    if meta.len() > READ_MAX {
        return err(
            413,
            format!("file too large ({} bytes > {READ_MAX}), open it in the terminal instead", meta.len()),
        );
    }
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => return err(500, format!("{e}")),
    };
    let head = &bytes[..bytes.len().min(8192)];
    if head.contains(&0) {
        return err(415, "binary file, cannot edit");
    }
    let content = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => return err(415, "not valid UTF-8"),
    };
    ok(json!({"content": content, "mtime_ms": mtime_ms(&meta)}))
}

/// `expect_mtime_ms` is the mtime recorded when the file was opened; a
/// mismatch means someone else changed it, so refuse and send the disk copy.
pub fn write_file(path: &str, content: &str, expect_mtime_ms: Option<u64>) -> Reply {
    let path = match require_abs(path) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let (Some(expect), Ok(meta)) = (expect_mtime_ms, std::fs::metadata(&path)) {
        let cur = mtime_ms(&meta);
        if cur != expect {
            let disk = std::fs::read_to_string(&path).ok();
            return (
                409,
                json!({
                    "error": "file was modified externally",
                    "mtime_ms": cur,
                    "disk_content": disk,
                }),
            );
        }
    }
    // Atomic write: temp file in the same directory + rename
    let dir = path.parent().unwrap_or(Path::new("/"));
    let tmp = dir.join(format!(
        ".{}.remote-tmp-{}",
        path.file_name().map(|s| s.to_string_lossy()).unwrap_or_default(),
        std::process::id()
    ));
    if let Err(e) = std::fs::write(&tmp, content) {
        return err(500, format!("temp file write failed: {e}"));
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return err(500, format!("rename failed: {e}"));
    }
    let mtime = std::fs::metadata(&path).map(|m| mtime_ms(&m)).unwrap_or(0);
    ok(json!({"ok": true, "mtime_ms": mtime}))
}

/// One piece of a file download. The browser asks for consecutive pieces and
/// can pick up at any offset after a dropped connection. `size` lets it notice
/// when the file changes under it.
pub fn download(path: &str, offset: u64, len: u64) -> (Reply, Vec<u8>) {
    let path = match require_abs(path) {
        Ok(p) => p,
        Err(r) => return (r, vec![]),
    };
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(e) => return (err(404, format!("{e}")), vec![]),
    };
    if !meta.is_file() {
        return (err(400, "not a regular file"), vec![]);
    }
    let size = meta.len();
    let len = len.min(PIECE_MAX).min(size.saturating_sub(offset));
    let mut buf = Vec::with_capacity(len as usize);
    let read = std::fs::File::open(&path).and_then(|mut f| {
        f.seek(SeekFrom::Start(offset))?;
        // take + read_to_end stops early if the file shrank meanwhile
        f.take(len).read_to_end(&mut buf)
    });
    if let Err(e) = read {
        return (err(500, format!("{e}")), vec![]);
    }
    (ok(json!({"size": size})), buf)
}

pub fn mkdir(path: &str) -> Reply {
    done(require_abs(path).map(|p| std::fs::create_dir_all(p).map_err(|e| e.to_string())))
}

pub fn rename(path: &str, to: &str) -> Reply {
    done(require_abs(path).and_then(|a| {
        require_abs(to).map(|b| std::fs::rename(a, b).map_err(|e| e.to_string()))
    }))
}

pub fn delete(path: &str) -> Reply {
    done(require_abs(path).map(|p| {
        if p.is_dir() {
            // Only delete empty directories, to guard against accidents
            std::fs::remove_dir(p).map_err(|e| e.to_string())
        } else {
            std::fs::remove_file(p).map_err(|e| e.to_string())
        }
    }))
}

pub fn touch(path: &str) -> Reply {
    done(require_abs(path).map(|p| {
        if p.exists() {
            Err("file already exists".to_string())
        } else {
            std::fs::write(p, "").map_err(|e| e.to_string())
        }
    }))
}

fn done(r: Result<Result<(), String>, Reply>) -> Reply {
    match r {
        Err(reply) => reply,
        Ok(Err(e)) => err(500, e),
        Ok(Ok(())) => ok(json!({"ok": true})),
    }
}
