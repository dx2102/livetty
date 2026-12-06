//! Requests the browser sends over the WebSocket besides terminal traffic:
//! the file sidebar, the editor, downloads and uploads. They ride the same
//! encrypted connection, so the tunnel sees neither paths nor contents.
//!
//! Request and reply payloads share one layout:
//!   [json length: u32 LE][json][binary data]
//! The reply JSON always has a `status` (HTTP-like, 200 = ok); errors also
//! carry `error`. Binary data is an upload piece or a download piece.

use crate::files::{self, err, Reply};
use crate::upload;

#[derive(serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Req {
    List { path: String },
    Read { path: String },
    Write { path: String, content: String, expect_mtime_ms: Option<u64> },
    Mkdir { path: String },
    Rename { path: String, to: String },
    Delete { path: String },
    Touch { path: String },
    Download { path: String, offset: u64, len: u64 },
    UploadOpen { path: String, size: u64, key: String },
    UploadWrite { path: String, key: String, offset: u64 },
}

fn parse(payload: &[u8]) -> Option<(Req, &[u8])> {
    let n = u32::from_le_bytes(payload.get(..4)?.try_into().ok()?) as usize;
    let json = payload.get(4..4 + n)?;
    Some((serde_json::from_slice(json).ok()?, &payload[4 + n..]))
}

fn encode((status, mut body): Reply, data: &[u8]) -> Vec<u8> {
    body["status"] = status.into();
    let json = body.to_string();
    let mut out = Vec::with_capacity(4 + json.len() + data.len());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(json.as_bytes());
    out.extend_from_slice(data);
    out
}

/// Runs on a blocking thread: everything here is plain std::fs.
pub fn handle(payload: &[u8]) -> Vec<u8> {
    let Some((req, data)) = parse(payload) else {
        return encode(err(400, "bad request"), &[]);
    };
    let reply = match req {
        Req::List { path } => files::list_dir(&path),
        Req::Read { path } => files::read_file(&path),
        Req::Write { path, content, expect_mtime_ms } => {
            files::write_file(&path, &content, expect_mtime_ms)
        }
        Req::Mkdir { path } => files::mkdir(&path),
        Req::Rename { path, to } => files::rename(&path, &to),
        Req::Delete { path } => files::delete(&path),
        Req::Touch { path } => files::touch(&path),
        Req::Download { path, offset, len } => {
            let (reply, piece) = files::download(&path, offset, len);
            return encode(reply, &piece);
        }
        Req::UploadOpen { path, size, key } => upload::open(&path, size, &key),
        Req::UploadWrite { path, key, offset } => upload::write(&path, &key, offset, data),
    };
    encode(reply, &[])
}
