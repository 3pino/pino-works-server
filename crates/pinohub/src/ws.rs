//! The device's WebSocket (`/api/ws`).
//!
//! ```text
//! device -> {"type":"hello","device":"<id>","name":"Pixel 9a","platform":"android"}
//! server -> {"type":"ready","login":"alice@github","name":"alice"}
//! server -> {"type":"msg","seq":12,"app":"disnans","data":{...},"at":1765400000000}   (kept ones first)
//! device -> {"type":"ack","seq":12}                                                  (up to and with 12)
//! ```
//!
//! The device id is made by pinohub on the device (random, 16 to 64 of `A-Za-z0-9_-`). The
//! server pings every minute and closes a connection that sent nothing for three.

use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::auth::CurrentUser;
use crate::push::{self, Delivered, DeviceError};
use crate::{Profile, SharedState};

const PING_INTERVAL: Duration = Duration::from_secs(60);
const IDLE_TIMEOUT: Duration = Duration::from_secs(180);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello {
        device: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        platform: String,
    },
    Ack {
        seq: i64,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg<'a> {
    Ready { login: &'a str, name: &'a str },
    Msg(&'a Delivered),
    Error { message: &'a str },
}

pub async fn handler(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser,
    ws: WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(move |socket| run(state, user, socket))
}

pub fn valid_device_id(id: &str) -> bool {
    (16..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn text(msg: &ServerMsg<'_>) -> WsMessage {
    WsMessage::Text(serde_json::to_string(msg).unwrap_or_default().into())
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
    })) = hello
    else {
        let _ = sink
            .send(text(&ServerMsg::Error {
                message: "hello が必要です",
            }))
            .await;
        return;
    };
    if !valid_device_id(&device) {
        let _ = sink
            .send(text(&ServerMsg::Error {
                message: "デバイスの ID が不正です",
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
                        message: "このデバイスの ID は、ほかの利用者のものです",
                    }))
                    .await;
                return;
            }
            Err(DeviceError::Db(e)) => {
                tracing::error!("pinohub: cannot record the device: {e}");
                return;
            }
        };

    // Register before reading the kept messages, so nothing sent in between is lost; what comes
    // through both ways is sent once (by number)
    let (tx, mut rx) = mpsc::unbounded_channel::<Delivered>();
    let conn_id = state.hub.register(&device, &user.login_name, tx);
    tracing::debug!(device = %device, user = %user.login_name, "pinohub: device connected");

    let mut last = acked;
    let ok = async {
        sink.send(text(&ServerMsg::Ready {
            login: &user.login_name,
            name: &user.display_name,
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
                            Ok(ClientMsg::Hello { .. }) => {}
                            Err(e) => tracing::debug!("pinohub: unreadable message: {e}"),
                        },
                        WsMessage::Close(_) => break,
                        _ => {}
                    }
                }
                out = rx.recv() => {
                    // None: replaced by a newer connection of the same device, or closed by the host
                    let Some(m) = out else { break };
                    if m.seq > last {
                        if sink.send(text(&ServerMsg::Msg(&m))).await.is_err() {
                            break;
                        }
                        last = m.seq;
                    }
                }
                _ = ping.tick() => {
                    if sink.send(WsMessage::Ping(Vec::new().into())).await.is_err() {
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
