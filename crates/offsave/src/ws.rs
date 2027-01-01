//! デバイスの WebSocket（`/api/ws/device`）。
//!
//! 認証は Tailscale のユーザー + ヘッダー `x-device-token`。
//! ハートビート（デバイスが 60 秒ごとに送る）が、生存の確認・状態の更新・方針の受け渡しを兼ねる。

use std::time::{Duration, Instant};

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use offsave_core::Ms;
use offsave_core::model::valid_key;
use offsave_core::protocol::{DeviceFlags, DeviceMsg, EventKind, ServerMsg, UNLOCK_MINUTES};
use tokio::sync::mpsc;

use crate::db::now_ms;
use crate::error::{AppError, AppResult};
use crate::hub::Outgoing;
use crate::power::{self, Extra};
use crate::service::{build_policy, emit, recipients};
use crate::state::SharedState;
use crate::store::devices::{self, DeviceRow};
use crate::store::users::UserRow;
use crate::store::{events, icons, usage};
use server_kit::auth::CurrentUser;

pub const TOKEN_HEADER: &str = "x-device-token";
/// これだけ何も届かなければ、接続を閉じる（ハートビートは 60 秒ごと）。
const IDLE: Duration = Duration::from_secs(200);
const MAX_SEGMENTS: usize = 1000;
/// ページの題名の最大の文字数（超えるものは記録しない）
const MAX_PAGE_TITLE: usize = 200;
const MAX_ICONS_PER_MSG: usize = 50;
/// アプリのアイコン 1 つの上限（PNG で 16KB。表示は 24px 程度なので十分）
const MAX_ICON_BYTES: usize = 16 * 1024;
/// 同じアプリのアイコンを更新しない期間
const ICON_REFRESH_MS: Ms = 7 * 86_400_000;

pub async fn device_ws(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<UserRow>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> AppResult<Response> {
    let token = headers
        .get(TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| AppError::unauthorized("デバイスのトークンがありません"))?;
    let device = devices::find_by_token(&state.pool, token)
        .await?
        .ok_or_else(|| {
            AppError::unauthorized("デバイスが登録されていません（削除されたかもしれません）")
        })?;
    if device.user_id != user.id {
        return Err(AppError::forbidden("このデバイスは別のユーザーのものです"));
    }
    Ok(ws
        .max_message_size(1 << 20)
        .on_upgrade(move |socket| run(state, user, device, socket)))
}

async fn run(state: SharedState, user: UserRow, device: DeviceRow, socket: WebSocket) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let conn_id = state.hub.register(&device.id, &user.id, tx);
    let (mut sink, mut stream) = socket.split();
    let mut last_rx = Instant::now();
    let mut catchup_done = false;

    loop {
        let deadline = tokio::time::Instant::from_std(last_rx + IDLE);
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                tracing::info!(device = %device.id, "ハートビートが途絶えたので接続を閉じます");
                break;
            }
            incoming = stream.next() => {
                last_rx = Instant::now();
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let replies = match serde_json::from_str::<DeviceMsg>(&text) {
                            Ok(msg) => {
                                let extra = serde_json::from_str(&text).unwrap_or_default();
                                handle(&state, &user, &device.id, msg, extra, &mut catchup_done).await
                            }
                            Err(e) => Err(AppError::bad_request(format!("メッセージを読めません: {e}"))),
                        };
                        match replies {
                            Ok(msgs) => {
                                for m in msgs {
                                    if send(&mut sink, &m).await.is_err() { break; }
                                }
                            }
                            Err(e) => {
                                let _ = send(&mut sink, &ServerMsg::Error { message: e.message }).await;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {} // ping / pong / binary
                }
            }
            out = rx.recv() => {
                // The hub dropped this connection (a newer one of the device, or Hub::close_all)
                let Some(out) = out else {
                    let _ = sink.send(Message::Close(None)).await;
                    break;
                };
                let msg = match out {
                    Outgoing::Msg(m) => Some(m),
                    Outgoing::RefreshPolicy => build_policy(&state, &user_now(&state, &user).await, &device.id, now_ms())
                        .await
                        .ok()
                        .map(ServerMsg::Policy),
                };
                if let Some(m) = msg
                    && send(&mut sink, &m).await.is_err()
                {
                    break;
                }
            }
        }
    }
    state.hub.unregister(&device.id, conn_id);
}

/// 接続中にタイムゾーンが変わることがあるので、方針を作るたびに読み直す。
async fn user_now(state: &SharedState, user: &UserRow) -> UserRow {
    crate::store::users::get(&state.pool, &user.id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| user.clone())
}

async fn send(
    sink: &mut (impl SinkExt<Message, Error = axum::Error> + Unpin),
    msg: &ServerMsg,
) -> Result<(), axum::Error> {
    let text = serde_json::to_string(msg).unwrap_or_default();
    sink.send(Message::Text(text.into())).await
}

pub(crate) async fn handle(
    state: &SharedState,
    user: &UserRow,
    device_id: &str,
    msg: DeviceMsg,
    extra: Extra,
    catchup_done: &mut bool,
) -> AppResult<Vec<ServerMsg>> {
    let now = now_ms();
    match msg {
        DeviceMsg::Heartbeat {
            flags,
            foreground,
            last_event_id,
            ..
        } => {
            let user = user_now(state, user).await;
            let prev = devices::get(&state.pool, device_id)
                .await?
                .ok_or_else(|| AppError::not_found("デバイスがありません"))?;
            devices::heartbeat(&state.pool, device_id, now, &flags, foreground.as_deref()).await?;

            power::on_heartbeat(state, &prev, &extra, now).await?;
            if prev.state != "new" {
                let before = prev.flags();
                if before.protected() && !flags.protected() {
                    state
                        .pending_loss
                        .lock()
                        .unwrap()
                        .insert(device_id.to_owned());
                    spawn_loss_check(state.clone(), user.id.clone(), device_id.to_owned(), before);
                } else if !before.protected() && flags.protected() {
                    // 猶予のうちに戻った（「無効」が未通知の）ときは、どちらも通知しない
                    let quiet = state.pending_loss.lock().unwrap().remove(device_id);
                    if !quiet {
                        emit(
                            state,
                            &user.id,
                            Some(device_id),
                            EventKind::ProtectionRestored,
                            &format!("{} の監視が有効になりました", prev.name),
                        )
                        .await?;
                    }
                }
            }

            let mut out = Vec::new();
            if !*catchup_done {
                *catchup_done = true;
                if let Some(last) = last_event_id {
                    let to = recipients(state, &user.id).await?;
                    for event in events::list(&state.pool, &to, Some(&last), 100).await? {
                        out.push(ServerMsg::Event { event });
                    }
                }
            }
            out.push(ServerMsg::Policy(
                build_policy(state, &user, device_id, now).await?,
            ));
            Ok(out)
        }
        DeviceMsg::Usage { segments, labels } => {
            if segments.len() > MAX_SEGMENTS {
                return Err(AppError::bad_request("区間が多すぎます"));
            }
            let valid: Vec<_> = segments
                .into_iter()
                .filter(|s| {
                    valid_key(&s.key)
                        && s.start < s.end
                        && s.end - s.start <= 86_400_000
                        && s.end <= now + 5 * 60_000
                        && s.start >= now - 48 * 3_600_000
                })
                .collect();
            usage::insert_segments(&state.pool, device_id, &user.id, &valid).await?;
            let labels: Vec<_> = labels
                .into_iter()
                .filter(|l| {
                    valid_key(&l.key) && !l.label.trim().is_empty() && l.label.chars().count() <= 80
                })
                .take(200)
                .collect();
            if !labels.is_empty() {
                usage::upsert_labels(&state.pool, &user.id, &labels).await?;
            }
            Ok(vec![])
        }
        DeviceMsg::Pages { pages } => {
            if pages.len() > MAX_SEGMENTS {
                return Err(AppError::bad_request("ページが多すぎます"));
            }
            let valid: Vec<_> = pages
                .into_iter()
                .filter_map(|mut p| {
                    p.title = p.title.split_whitespace().collect::<Vec<_>>().join(" ");
                    let ok = p.key.starts_with("domain:")
                        && valid_key(&p.key)
                        && !p.title.is_empty()
                        && p.title.chars().count() <= MAX_PAGE_TITLE
                        && p.start < p.end
                        && p.end - p.start <= 86_400_000
                        && p.end <= now + 5 * 60_000
                        && p.start >= now - 48 * 3_600_000;
                    ok.then_some(p)
                })
                .collect();
            usage::insert_pages(&state.pool, device_id, &user.id, &valid).await?;
            Ok(vec![])
        }
        DeviceMsg::Icons { icons } => {
            use base64::Engine as _;
            for i in icons.into_iter().take(MAX_ICONS_PER_MSG) {
                // アプリのアイコンだけ（サイトはサーバーが取る）。小さな PNG だけ受け取る
                if !i.key.starts_with("android:") || !valid_key(&i.key) {
                    continue;
                }
                let Ok(png) = base64::engine::general_purpose::STANDARD.decode(&i.png) else {
                    continue;
                };
                if png.len() > MAX_ICON_BYTES || crate::favicon::sniff(&png) != Some("image/png") {
                    continue;
                }
                icons::put(
                    &state.pool,
                    &i.key,
                    "image/png",
                    Some(&png),
                    now,
                    Some(now - ICON_REFRESH_MS),
                )
                .await?;
            }
            Ok(vec![])
        }
        DeviceMsg::Unlock {
            reason,
            started_at,
            until,
        } => {
            let reason = reason.trim().to_owned();
            if reason.is_empty() || reason.chars().count() > 500 {
                return Err(AppError::bad_request("理由は 1〜500 文字で書いてください"));
            }
            let max_len: Ms =
                state.config.unlock_minutes.max(UNLOCK_MINUTES) as Ms * 60_000 + 5_000;
            if until <= started_at
                || until - started_at > max_len
                || started_at > now + 5 * 60_000
                || started_at < now - 24 * 3_600_000
            {
                return Err(AppError::bad_request("一時解除の時刻が不正です"));
            }
            // 届いたか分からないため再送されることがある。同じ解除は一度だけ通知する
            if events::insert_unlock(&state.pool, &user.id, device_id, &reason, started_at, until)
                .await?
            {
                emit(
                    state,
                    &user.id,
                    Some(device_id),
                    EventKind::TempUnlock,
                    &reason,
                )
                .await?;
                crate::service::refresh_policy(state, &user.id);
            }
            Ok(vec![])
        }
        DeviceMsg::Report { kind, message } => {
            if !matches!(
                kind,
                EventKind::TamperAttempt
                    | EventKind::LimitReached
                    | EventKind::ProtectionDisabled
                    | EventKind::UnsupportedBrowser
                    | EventKind::ClockSkew
                    | EventKind::ProtectionPaused
            ) {
                return Err(AppError::bad_request("このイベントは送れません"));
            }
            let message: String = message.chars().take(300).collect();
            // 上限は全デバイスの合計で決まるので、同じ制限の到達は、人ごとに 1 回だけ通知する。前の版のアプリは key を送らない
            let limit = extra
                .key
                .filter(|_| kind == EventKind::LimitReached)
                .map(|key| (user.id.clone(), key));
            if let Some(limit) = &limit
                && !state.reported_limits.lock().unwrap().insert(limit.clone())
            {
                return Ok(vec![]);
            }
            if let Err(e) = emit(state, &user.id, Some(device_id), kind, &message).await {
                // 通知できていないので、次の報告で通知する
                if let Some(limit) = &limit {
                    state.reported_limits.lock().unwrap().remove(limit);
                }
                return Err(e);
            }
            Ok(vec![])
        }
        DeviceMsg::Bye => {
            if extra.reason.as_deref() == Some("shutdown") {
                power::shutdown(state, device_id, now).await?;
            } else {
                devices::set_state(&state.pool, device_id, "offline").await?;
            }
            Ok(vec![])
        }
    }
}

/// 監視が外れているのが猶予（`protection_grace_ms`）を超えて続いていたら、友達に通知する。
fn spawn_loss_check(state: SharedState, user_id: String, device_id: String, before: DeviceFlags) {
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(
            state.config.protection_grace_ms,
        ))
        .await;
        // 猶予の間に戻っていれば、もう消えている
        if !state.pending_loss.lock().unwrap().remove(&device_id) {
            return;
        }
        let Ok(Some(device)) = devices::get(&state.pool, &device_id).await else {
            return;
        };
        let after = device.flags();
        if after.protected() {
            return;
        }
        let mut what = lost_protection(&before, &after);
        if what.is_empty() {
            what = "Accessibility が無効になりました".into();
        }
        if let Err(e) = emit(
            &state,
            &user_id,
            Some(&device_id),
            EventKind::ProtectionDisabled,
            &format!("{}: {what}", device.name),
        )
        .await
        {
            tracing::warn!("監視の無効化の通知に失敗: {e:?}");
        }
    });
}

fn lost_protection(before: &DeviceFlags, now: &DeviceFlags) -> String {
    let mut lost = Vec::new();
    if before.accessibility && !now.accessibility {
        lost.push("Accessibility が無効になりました");
    }
    if before.device_admin && !now.device_admin {
        lost.push("デバイス管理者が無効になりました");
    }
    lost.join("、")
}
