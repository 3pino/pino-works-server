//! The device's WebSocket (`/api/ws`).
//!
//! ```text
//! device -> {"type":"hello","device":"<id>","name":"Pixel 9a","platform":"android",
//!            "os":"Android 16","apps":{"pinohub":"0.3.24"}}          (crate::versions)
//! server -> {"type":"ready","login":"alice@github","name":"alice"}
//! server -> {"type":"msg","seq":12,"app":"disnans","data":{...},"at":1765400000000}   (kept ones first)
//! device -> {"type":"ack","seq":12}                                                  (up to and with 12)
//! device -> {"type":"up","app":"offsave","data":{...}}            (to the app's handler; crate::up)
//! device -> {"type":"peer","to":"<id>","data":{...}}            (to another device of the user)
//! server -> {"type":"peer","from":"<id>","name":"Laptop","data":{...}}        (at that device)
//! server -> {"type":"peer_gone","to":"<id>"}                      (not connected: back to the sender)
//! ```
//!
//! `ready` says `"up": true`: a device's pinohub passes its apps' `up` on only to a server that
//! takes it (an older server would drop it unread). `"peer": true` likewise. A `peer` is handed on
//! at once or not at all: what the devices say to each other holds only while both are there.
//!
//! The device id is made by pinohub on the device (random, 16 to 64 of `A-Za-z0-9_-`). The
//! server pings every minute and closes a connection that sent nothing for three.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::hub::PEER_QUEUE;
use crate::push::{self, Delivered, DeviceError};
use crate::up::{MAX_APP_LEN, UpRequest};
use crate::{Profile, SharedState, versions};
use server_kit::auth::CurrentUser;

const PING_INTERVAL: Duration = Duration::from_secs(60);
const IDLE_TIMEOUT: Duration = Duration::from_secs(180);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// The largest `data` of a `peer`: the devices send only short notes to each other.
const MAX_PEER_BYTES: usize = 16 * 1024;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello {
        device: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        platform: String,
        /// The OS with its version, and the installed 3pino Works apps with theirs. An older
        /// pinohub sends neither.
        #[serde(default)]
        os: String,
        #[serde(default)]
        apps: BTreeMap<String, String>,
    },
    Ack {
        seq: i64,
    },
    Up {
        app: String,
        #[serde(default)]
        data: serde_json::Value,
    },
    Peer {
        to: String,
        #[serde(default)]
        data: serde_json::Value,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg<'a> {
    Ready {
        login: &'a str,
        name: &'a str,
        /// This server takes `up` (crate::up).
        up: bool,
        /// This server takes `peer`.
        peer: bool,
    },
    Msg(&'a Delivered),
    Peer {
        from: &'a str,
        name: &'a str,
        data: &'a serde_json::Value,
    },
    PeerGone {
        to: &'a str,
    },
    Error {
        message: &'a str,
        /// The device of the `peer` the error is about.
        #[serde(skip_serializing_if = "Option::is_none")]
        to: Option<&'a str>,
    },
}

pub async fn handler(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<Profile>,
    ws: WebSocketUpgrade,
) -> Response {
    // What a message takes in memory is many times its size. The largest a device sends is an `up`,
    // which pinohub keeps to 256K characters (768 KiB of Japanese). A frame is limited as well: it
    // is read whole before the size of its message is looked at.
    ws.max_message_size(1 << 20)
        .max_frame_size(1 << 20)
        .on_upgrade(move |socket| run(state, user, socket))
}

/// Hands an `up` to its app's handler and sends the replies to this device.
async fn up(
    state: &SharedState,
    login_name: &str,
    device: &str,
    app: &str,
    data: serde_json::Value,
) {
    if app.is_empty() || app.len() > MAX_APP_LEN || app == "pinohub" {
        tracing::debug!(app, "pinohub: up for no app");
        return;
    }
    let Some(handler) = state.up.get(app) else {
        tracing::debug!(app, "pinohub: up for an app without a handler");
        return;
    };
    let replies = handler(UpRequest {
        login_name: login_name.to_owned(),
        device: device.to_owned(),
        data,
    })
    .await;
    for r in replies {
        if let Err(e) = push::send(state, login_name, Some(device), app, &r.data, r.ttl).await {
            tracing::warn!("pinohub: reply to an up of {app} failed: {e}");
        }
    }
}

pub fn valid_device_id(id: &str) -> bool {
    (16..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn json(msg: &ServerMsg<'_>) -> String {
    serde_json::to_string(msg).unwrap_or_default()
}

fn text(msg: &ServerMsg<'_>) -> WsMessage {
    WsMessage::Text(json(msg).into())
}

/// False when the message did not go: the device is gone, or takes nothing for as long as a silent
/// one is kept.
async fn send(sink: &mut SplitSink<WebSocket, WsMessage>, msg: WsMessage) -> bool {
    tokio::time::timeout(IDLE_TIMEOUT, sink.send(msg))
        .await
        .is_ok_and(|sent| sent.is_ok())
}

async fn run(state: SharedState, user: Profile, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();

    // The first message names the device
    let hello = tokio::time::timeout(HELLO_TIMEOUT, async {
        while let Some(Ok(m)) = stream.next().await {
            if let WsMessage::Text(t) = m {
                return serde_json::from_str::<ClientMsg>(&t).ok();
            }
        }
        None
    })
    .await;
    let Ok(Some(ClientMsg::Hello {
        device,
        name,
        platform,
        os,
        apps,
    })) = hello
    else {
        let _ = sink
            .send(text(&ServerMsg::Error {
                message: "hello が必要です",
                to: None,
            }))
            .await;
        return;
    };
    if !valid_device_id(&device) {
        let _ = sink
            .send(text(&ServerMsg::Error {
                message: "デバイスの ID が不正です",
                to: None,
            }))
            .await;
        return;
    }
    let name: String = name.chars().take(100).collect();
    let platform: String = platform.chars().take(20).collect();
    let acked =
        match push::register_device(&state.pool, &device, &user.login_name, &name, &platform).await
        {
            Ok(a) => a,
            Err(DeviceError::OtherUser) => {
                let _ = sink
                    .send(text(&ServerMsg::Error {
                        message: "このデバイスの ID は、他の利用者のものです",
                        to: None,
                    }))
                    .await;
                return;
            }
            Err(DeviceError::Db(e)) => {
                tracing::error!("pinohub: cannot record the device: {e}");
                return;
            }
        };

    if let Err(e) = versions::record(&state.pool, &device, &os, &apps).await {
        tracing::warn!("pinohub: cannot record the device's versions: {e}");
    }

    // Register before reading the kept messages, so nothing sent in between is lost; what comes
    // through both ways is sent once (by number)
    let (tx, mut rx) = mpsc::unbounded_channel::<Delivered>();
    let (peer_tx, mut peer_rx) = mpsc::channel::<String>(PEER_QUEUE);
    let conn_id = state.hub.register(&device, &user.login_name, tx, peer_tx);
    tracing::debug!(device = %device, user = %user.login_name, "pinohub: device connected");

    let mut last = acked;
    let ok = async {
        sink.send(text(&ServerMsg::Ready {
            login: &user.login_name,
            name: &user.display_name,
            up: true,
            peer: true,
        }))
        .await?;
        for m in push::pending(&state.pool, &user.login_name, &device, acked)
            .await
            .unwrap_or_default()
        {
            sink.send(text(&ServerMsg::Msg(&m))).await?;
            last = m.seq;
        }
        Ok::<_, axum::Error>(())
    }
    .await
    .is_ok();

    if ok {
        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.tick().await;
        let mut idle = Box::pin(tokio::time::sleep(IDLE_TIMEOUT));
        loop {
            tokio::select! {
                incoming = stream.next() => {
                    let Some(Ok(m)) = incoming else { break };
                    idle.as_mut().reset(tokio::time::Instant::now() + IDLE_TIMEOUT);
                    match m {
                        WsMessage::Text(t) => match serde_json::from_str::<ClientMsg>(&t) {
                            Ok(ClientMsg::Ack { seq }) => {
                                if let Err(e) = push::ack(&state.pool, &device, seq.min(last)).await {
                                    tracing::warn!("pinohub: ack failed: {e}");
                                }
                            }
                            Ok(ClientMsg::Up { app, data }) => {
                                // In order: an app's reply follows what it sent before (offsave's
                                // usage, then the heartbeat whose policy confirms it)
                                up(&state, &user.login_name, &device, &app, data).await;
                            }
                            Ok(ClientMsg::Peer { to, data }) => {
                                let reply = if data.to_string().len() > MAX_PEER_BYTES {
                                    Some(ServerMsg::Error {
                                        message: "データが大きすぎます",
                                        to: Some(&to),
                                    })
                                } else {
                                    // Queued as it goes out: a value takes many times its size
                                    let out = json(&ServerMsg::Peer {
                                        from: &device,
                                        name: &name,
                                        data: &data,
                                    });
                                    let sent = state
                                        .hub
                                        .relay(&user.login_name, &device, conn_id, &to, out);
                                    (!sent).then_some(ServerMsg::PeerGone { to: &to })
                                };
                                if let Some(reply) = reply
                                    && !send(&mut sink, text(&reply)).await
                                {
                                    break;
                                }
                            }
                            Ok(ClientMsg::Hello { .. }) => {}
                            Err(e) => tracing::debug!("pinohub: unreadable message: {e}"),
                        },
                        WsMessage::Close(_) => break,
                        // So that the last seen time of a connected device is a recent one
                        WsMessage::Pong(_) => {
                            let _ = push::touch_device(&state.pool, &device).await;
                        }
                        _ => {}
                    }
                }
                out = rx.recv() => {
                    // None: replaced by a newer connection of the same device, or closed by the host
                    let Some(m) = out else { break };
                    if m.seq > last {
                        if !send(&mut sink, text(&ServerMsg::Msg(&m))).await {
                            break;
                        }
                        last = m.seq;
                    }
                }
                out = peer_rx.recv() => {
                    let Some(out) = out else { break };
                    if !send(&mut sink, WsMessage::Text(out.into())).await {
                        break;
                    }
                }
                _ = ping.tick() => {
                    if !send(&mut sink, WsMessage::Ping(Vec::new().into())).await {
                        break;
                    }
                }
                _ = &mut idle => break,
            }
        }
    }

    state.hub.unregister(&device, conn_id);
    let _ = push::touch_device(&state.pool, &device).await;
    let _ = sink.close().await;
    tracing::debug!(device = %device, "pinohub: device disconnected");
}
