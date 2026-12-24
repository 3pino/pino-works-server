//! デバイスの pinohub 経由のやり取り（pinohub の `up`）。
//!
//! offsave のアプリは、pinohub がサーバーにつながっている間は、自分の WebSocket（`/api/ws/device`）を開かず、
//! 同じメッセージ（`DeviceMsg`）を pinohub に渡す。pinohub は、それを自分の接続で `up` としてサーバーに送り、
//! サーバーの返事（`ServerMsg`）は、pinohub の push で、そのデバイスだけに戻る。デバイスを起こす接続が 1 本で済む。
//!
//! ```text
//! アプリ -> pinohub -> {"type":"up","app":"offsave","data":{"token":"<デバイスのトークン>","msg":{"type":"heartbeat",...}}}
//! サーバー -> pinohub -> アプリ   {"type":"policy",...,"ref":7}（WebSocket の ServerMsg と同じ形）
//! ```
//!
//! - `ref`（任意の数か文字列）を付けると、そのメッセージへの返事に同じ `ref` が付く。ルールの変更で送る方針には
//!   付かない。アプリは、`ref` の合う方針で、送った利用区間が届いたと分かる
//!
//! - 認証は WebSocket と同じ: 接続元の Tailscale のユーザー（pinohub の接続のもの）と、デバイスのトークン
//! - 友達のイベントは、もともと push で全デバイスに届くので、ここでは追いつきの送り直しをしない
//! - 友達がルールを変えたときの方針は、最後にこの経路を使ったデバイスへ、push で送る（WebSocket で
//!   つながっているデバイスには、これまでどおり WebSocket で）

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use offsave_core::protocol::{DeviceMsg, ServerMsg};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::db::now_ms;
use crate::power::Extra;
use crate::service::build_policy;
use crate::state::SharedState;
use crate::store::{devices, users};

/// 返事を pinohub が保持する時間。ハートビートは 1 分ごとなので、それより古い方針は要らない。
pub const REPLY_TTL: Duration = Duration::from_secs(3 * 60);
/// この時間 `up` が来ていないデバイスには、方針の変更を送らない（次のハートビートの返事で届く）。
const ROUTE_FRESH: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Deserialize)]
struct Up {
    token: String,
    /// `DeviceMsg`。型に無い項目（[`Extra`]）も読むので、JSON のまま受ける
    msg: Value,
}

/// 最後に pinohub 経由で届いた、offsave のデバイスごとの道。
#[derive(Debug, Clone)]
struct Route {
    user_id: String,
    login_name: String,
    pinohub_device: String,
    at: Instant,
}

/// pinohub 経由のデバイスへの道と、方針の送り直しの依頼。
#[derive(Default)]
pub struct UpRoutes {
    routes: Mutex<HashMap<String, Route>>,
    refresh: Mutex<Option<mpsc::UnboundedSender<String>>>,
}

impl UpRoutes {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Route>> {
        self.routes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// そのユーザーの、pinohub 経由のデバイスに方針を送り直す（[`spawn`] のタスクが送る）。
    pub fn refresh_policy(&self, user_id: &str) {
        let has = self.lock().values().any(|r| r.user_id == user_id);
        if !has {
            return;
        }
        if let Some(tx) = self
            .refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = tx.send(user_id.to_owned());
        }
    }

    pub fn forget(&self, device_id: &str) {
        self.lock().remove(device_id);
    }
}

fn error(message: impl Into<String>) -> Vec<Value> {
    vec![to_value(&ServerMsg::Error {
        message: message.into(),
    })]
}

fn to_value(msg: &ServerMsg) -> Value {
    serde_json::to_value(msg).unwrap_or(Value::Null)
}

/// pinohub から届いた `up` を、WebSocket と同じように扱う。返事は、送ってきたデバイスの pinohub に渡すもの。
pub async fn handle(
    state: &SharedState,
    login_name: &str,
    pinohub_device: &str,
    data: Value,
) -> Vec<Value> {
    let reference = data
        .get("ref")
        .filter(|r| r.is_number() || r.is_string())
        .cloned();
    let up: Up = match serde_json::from_value(data) {
        Ok(u) => u,
        Err(e) => return with_ref(error(format!("メッセージを読めません: {e}")), reference),
    };
    with_ref(answer(state, login_name, pinohub_device, up).await, reference)
}

fn with_ref(mut replies: Vec<Value>, reference: Option<Value>) -> Vec<Value> {
    if let Some(r) = reference {
        for reply in &mut replies {
            if let Value::Object(o) = reply {
                o.insert("ref".to_owned(), r.clone());
            }
        }
    }
    replies
}

async fn answer(state: &SharedState, login_name: &str, pinohub_device: &str, up: Up) -> Vec<Value> {
    let user = match users::by_login(&state.pool, login_name).await {
        Ok(Some(u)) => u,
        Ok(None) => return error("Offsave のユーザーではありません"),
        Err(e) => {
            tracing::warn!("offsave: up: {e}");
            return error("サーバーの内部エラーです");
        }
    };
    let device = match devices::find_by_token(&state.pool, &up.token).await {
        Ok(Some(d)) => d,
        Ok(None) => return error("デバイスが登録されていません（削除されたかもしれません）"),
        Err(e) => {
            tracing::warn!("offsave: up: {e}");
            return error("サーバーの内部エラーです");
        }
    };
    if device.user_id != user.id {
        return error("このデバイスは別のユーザーのものです");
    }

    let extra = Extra::deserialize(&up.msg).unwrap_or_default();
    let msg = match DeviceMsg::deserialize(&up.msg) {
        Ok(m) => m,
        Err(e) => return error(format!("メッセージを読めません: {e}")),
    };
    let bye = matches!(msg, DeviceMsg::Bye);
    if bye {
        state.up_routes.forget(&device.id);
    } else {
        state.up_routes.lock().insert(
            device.id.clone(),
            Route {
                user_id: user.id.clone(),
                login_name: user.login_name.clone(),
                pinohub_device: pinohub_device.to_owned(),
                at: Instant::now(),
            },
        );
    }

    // 友達のイベントは push で届いているので、追いつきは要らない
    let mut catchup_done = true;
    match crate::ws::handle(state, &user, &device.id, msg, extra, &mut catchup_done).await {
        Ok(msgs) => msgs.iter().map(to_value).collect(),
        Err(e) => error(e.message),
    }
}

/// 方針の送り直しのタスク（push があるときだけ）。
pub fn spawn(state: SharedState) {
    let Some(push) = state.push.clone() else {
        return;
    };
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    *state
        .up_routes
        .refresh
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(tx);
    let weak = std::sync::Arc::downgrade(&state);
    drop(state);
    tokio::spawn(async move {
        while let Some(user_id) = rx.recv().await {
            let Some(state) = weak.upgrade() else { break };
            let routes: Vec<(String, Route)> = state
                .up_routes
                .lock()
                .iter()
                .filter(|(_, r)| r.user_id == user_id && r.at.elapsed() < ROUTE_FRESH)
                .map(|(id, r)| (id.clone(), r.clone()))
                .collect();
            if routes.is_empty() {
                continue;
            }
            let Ok(Some(user)) = users::get(&state.pool, &user_id).await else {
                continue;
            };
            for (device_id, route) in routes {
                // WebSocket でつながっているデバイスには、WebSocket が送る
                if state.hub.is_connected(&device_id) {
                    continue;
                }
                match build_policy(&state, &user, &device_id, now_ms()).await {
                    Ok(policy) => {
                        let data = to_value(&ServerMsg::Policy(policy));
                        push.send_to_device(
                            route.login_name,
                            route.pinohub_device,
                            data,
                            REPLY_TTL,
                        )
                        .await;
                    }
                    Err(e) => tracing::warn!("offsave: 方針を作れません: {}", e.message),
                }
            }
        }
    });
}
