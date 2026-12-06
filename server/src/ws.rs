use crate::crypto;
use crate::term::{Event, SubMsg};
use crate::App;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Frame format (bidirectional, always binary): [type: u8][term_id: u32 LE][payload]
/// type 0: raw terminal bytes (S→C output / C→S input)
/// type 1: JSON (control/events; term_id set to 0)
/// type 2: file request / reply (see rpc.rs); the id field is a request id
///
/// Browser connections wrap every frame in AES-GCM after a nonce exchange
/// (see crypto.rs). The local UNIX socket carries frames as they are.
const FT_BYTES: u8 = 0;
const FT_JSON: u8 = 1;
const FT_RPC: u8 = 2;

/// Outbound slice size: prevents any single frame from hogging the connection (app-level muxing fairness).
const SLICE: usize = 32 * 1024;
/// Outbound queue per connection.
const OUT_QUEUE: usize = 256;

fn frame(ft: u8, id: u64, payload: &[u8]) -> Message {
    let mut v = Vec::with_capacity(5 + payload.len());
    v.push(ft);
    v.extend_from_slice(&(id as u32).to_le_bytes());
    v.extend_from_slice(payload);
    Message::Binary(Bytes::from(v))
}

fn json_frame(value: &serde_json::Value) -> Message {
    frame(FT_JSON, 0, value.to_string().as_bytes())
}

fn event_frame(ev: &Event) -> Message {
    json_frame(&serde_json::to_value(ev).unwrap())
}

/// Origin check: defend against cross-site WebSocket hijacking.
/// Allowed if: Origin host matches the request Host, or is in the configured allowlist.
fn origin_ok(headers: &HeaderMap, app: &App) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return false; // browsers always send Origin; reject anything without it
    };
    if app.cfg.allowed_origins.iter().any(|o| o == origin) {
        return true;
    }
    let origin_host = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .unwrap_or("");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    !origin_host.is_empty() && origin_host == host
}

/// `?quiet` marks the browser's second connection, used only for file
/// transfers, so it is not sent terminal events it would ignore anyway.
pub async fn ws_handler(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
    trusted: Option<axum::Extension<crate::TrustedLocal>>,
) -> Response {
    // Local UNIX-socket clients are pre-trusted (no browser Origin header exists).
    if trusted.is_none() && !origin_ok(&headers, &app) {
        return (StatusCode::FORBIDDEN, "bad origin").into_response();
    }
    let encrypt = trusted.is_none();
    let quiet = q.contains_key("quiet");
    ws.on_upgrade(move |sock| conn(sock, app, encrypt, quiet))
}

async fn conn(mut sock: WebSocket, app: Arc<App>, encrypt: bool, quiet: bool) {
    // Nonce exchange: ours first, then the browser's. Both in plain text.
    let (mut seal, mut open) = (None, None);
    if encrypt {
        let server_nonce: [u8; crypto::NONCE_LEN] = rand::random();
        if sock.send(Message::Binary(Bytes::copy_from_slice(&server_nonce))).await.is_err() {
            return;
        }
        let client_nonce = match tokio::time::timeout(Duration::from_secs(10), sock.recv()).await {
            Ok(Some(Ok(Message::Binary(b)))) if b.len() == crypto::NONCE_LEN => b,
            _ => return,
        };
        let (s2c, c2s) = crypto::session(&app.key, &client_nonce, &server_nonce);
        (seal, open) = (Some(s2c), Some(c2s));
    }

    let (mut ws_tx, mut ws_rx) = sock.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(OUT_QUEUE);

    // Writer task: outbound queue → WS. The only place that encrypts, so the
    // nonce counter follows the order messages actually go out in.
    let writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            let m = match (&mut seal, m) {
                (Some(ch), Message::Binary(b)) => Message::Binary(ch.seal(&b).into()),
                (_, m) => m,
            };
            if ws_tx.send(m).await.is_err() {
                break;
            }
        }
    });

    // Heartbeat: 30s ping to stop Cloudflare from closing idle connections
    let ping_tx = out_tx.clone();
    let pinger = tokio::spawn(async move {
        let mut iv = tokio::time::interval(std::time::Duration::from_secs(30));
        loop {
            iv.tick().await;
            if ping_tx.send(Message::Ping(Bytes::new())).await.is_err() {
                break;
            }
        }
    });

    // Global event forwarder
    let mut brx = app.events.subscribe();
    let btx = out_tx.clone();
    let bcaster = tokio::spawn(async move {
        while !quiet {
            match brx.recv().await {
                Ok(ev) => {
                    if btx.send(event_frame(&ev)).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });

    // hello: current terminal list
    let _ = out_tx
        .send(json_frame(&serde_json::json!({
            "ev": "hello",
            "terminals": app.terms.list(),
            "home": crate::auth::home(),
        })))
        .await;

    // Main loop: receive client frames
    while let Some(Ok(msg)) = ws_rx.next().await {
        match msg {
            Message::Binary(b) => {
                let b = match &mut open {
                    Some(ch) => match ch.open(&b) {
                        Some(plain) => Bytes::from(plain),
                        // Wrong key, or someone in between altered, dropped
                        // or replayed a message. Nothing after it can be
                        // trusted, and the counters are out of step anyway.
                        None => {
                            tracing::warn!("undecryptable WS message, closing the connection");
                            break;
                        }
                    },
                    None => b,
                };
                if b.len() < 5 {
                    continue;
                }
                let ft = b[0];
                let id = u32::from_le_bytes([b[1], b[2], b[3], b[4]]) as u64;
                let payload = b.slice(5..);
                match ft {
                    FT_BYTES => {
                        app.terms.input(id, payload).await;
                    }
                    FT_JSON => {
                        if let Ok(op) = serde_json::from_slice::<Op>(&payload) {
                            handle_op(&app, &out_tx, op).await;
                        }
                    }
                    // Handled one at a time, in order: upload pieces must
                    // land in the order they were sent. Transfers use their
                    // own connection, so they never hold up terminal input.
                    FT_RPC => {
                        let reply = tokio::task::spawn_blocking(move || crate::rpc::handle(&payload))
                            .await
                            .unwrap_or_default();
                        if out_tx.send(frame(FT_RPC, id, &reply)).await.is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    // Cleanup: kill writer task → all forward tasks' sends fail and exit → each detaches itself
    pinger.abort();
    bcaster.abort();
    writer.abort();
}

#[derive(serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    Create {
        cwd: Option<String>,
        rows: u16,
        cols: u16,
        /// Subscribe the creator right away, saving the browser a round trip
        /// (create_ok, then attach). The CLI leaves this off.
        #[serde(default)]
        attach: bool,
    },
    Attach {
        id: u64,
    },
    Snap {
        id: u64,
    },
    Detach {
        id: u64,
        sub: u64,
    },
    Kill {
        id: u64,
    },
    Resize {
        id: u64,
        rows: u16,
        cols: u16,
    },
    List,
}

async fn handle_op(app: &Arc<App>, out_tx: &mpsc::Sender<Message>, op: Op) {
    match op {
        Op::Create { cwd, rows, cols, attach } => match app.terms.create(cwd, rows, cols) {
            Ok(info) => {
                let id = info.id;
                // The Created event is broadcast to all connections; here we also
                // send a targeted copy back to the requester so it knows "this is the one I just opened".
                let _ = out_tx
                    .send(json_frame(&serde_json::json!({
                        "ev": "create_ok",
                        "term": info,
                    })))
                    .await;
                if attach {
                    attach_and_stream(app, out_tx, id).await;
                }
            }
            Err(e) => {
                let _ = out_tx
                    .send(json_frame(&serde_json::json!({"ev": "error", "msg": e})))
                    .await;
            }
        },
        // One-shot screen dump, for `livetty snap`. Deliberately does not
        // subscribe: the reply is the snapshot and nothing else, terminated by
        // snap_end, so the client is told where it ends instead of having to
        // guess from timing.
        Op::Snap { id } => {
            let Some(snap) = app.terms.snapshot(id) else {
                let _ = out_tx
                    .send(json_frame(
                        &serde_json::json!({"ev": "error", "msg": format!("terminal {id} not found")}),
                    ))
                    .await;
                return;
            };
            for chunk in snap.chunks(SLICE) {
                if out_tx.send(frame(FT_BYTES, id, chunk)).await.is_err() {
                    return;
                }
            }
            let _ = out_tx
                .send(json_frame(&serde_json::json!({"ev": "snap_end", "id": id})))
                .await;
        }
        Op::Attach { id } => attach_and_stream(app, out_tx, id).await,
        Op::Detach { id, sub } => {
            app.terms.detach(id, sub);
        }
        Op::Kill { id } => {
            if !app.terms.kill(id) {
                let _ = out_tx
                    .send(json_frame(
                        &serde_json::json!({"ev": "error", "msg": format!("terminal {id} not found")}),
                    ))
                    .await;
            }
        }
        Op::Resize { id, rows, cols } => {
            app.terms.resize(id, rows.max(2), cols.max(2));
        }
        Op::List => {
            let _ = out_tx
                .send(json_frame(&serde_json::json!({
                    "ev": "hello",
                    "terminals": app.terms.list(),
                })))
                .await;
        }
    }
}

/// Subscribe this connection to terminal `id`: send `attached`, replay the
/// snapshot, then stream live output. Used by both attach and create.
async fn attach_and_stream(app: &Arc<App>, out_tx: &mpsc::Sender<Message>, id: u64) {
    let sub_id = app.terms.next_sub_id();
    let Some((snap, exited, mut rx)) = app.terms.attach(id, sub_id) else {
        let _ = out_tx
            .send(json_frame(
                &serde_json::json!({"ev": "error", "msg": format!("terminal {id} not found")}),
            ))
            .await;
        return;
    };
    // attached event (client resets the terminal on receipt) → snapshot replay → live stream.
    // All three go through the same outbound queue, so ordering is naturally correct.
    let _ = out_tx
        .send(json_frame(&serde_json::json!({
            "ev": "attached",
            "id": id,
            "sub": sub_id,
            "exited": exited,
        })))
        .await;
    for chunk in snap.chunks(SLICE) {
        if out_tx.send(frame(FT_BYTES, id, chunk)).await.is_err() {
            app.terms.detach(id, sub_id);
            return;
        }
    }
    // Forward task: live stream → outbound queue
    let fwd_tx = out_tx.clone();
    let app2 = app.clone();
    tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            match m {
                SubMsg::Output { data } => {
                    // attach and vt100 updates are serialized under the same lock,
                    // so bytes received here strictly follow the snapshot.
                    let mut ok = true;
                    for chunk in data.chunks(SLICE) {
                        if fwd_tx.send(frame(FT_BYTES, id, chunk)).await.is_err() {
                            ok = false;
                            break;
                        }
                    }
                    if !ok {
                        break;
                    }
                }
                SubMsg::Exited => break,
            }
        }
        app2.terms.detach(id, sub_id);
    });
}
