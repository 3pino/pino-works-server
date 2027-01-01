//! デバイスの電源オフ。
//!
//! - 電源を切るとき: `{"type":"bye","reason":"shutdown"}`。デバイスを `off`（電源オフ）にする。通知はしない
//! - 次の起動のあと: ハートビートの `off_at`（電源を切った時刻）と `uptime_ms`（起動してからの時間）。圏外などで
//!   `bye` が届かなかった分も、ここで分かる。「連絡がありません」を通知していたら、記録を直す
//!
//! どちらもデバイスの自己申告。確認するのは、その間の利用の記録が無いことのみ。
//!
//! 追加の項目は offsave-core の型に無いので、ここで読む（前の版のアプリは送らず、前の版のサーバーは読み飛ばす）。

use offsave_core::Ms;
use offsave_core::protocol::EventKind;
use serde::Deserialize;

use crate::error::AppResult;
use crate::service::emit;
use crate::state::AppState;
use crate::store::devices::{self, DeviceRow};
use crate::store::{events, usage};

/// デバイスの時計のずれと、送るまでの遅れの許容。
const SLACK: Ms = 2 * 60_000;

/// `DeviceMsg` に足された項目。
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Extra {
    /// `bye` の理由（`shutdown`: 電源を切る）。
    pub reason: Option<String>,
    /// ハートビート: 前に電源を切った時刻。
    pub off_at: Option<Ms>,
    /// ハートビート: デバイスを起動してからの時間。
    pub uptime_ms: Option<Ms>,
    /// `report`（`limit_reached`）: どの制限のどの回か。他のデバイスも同じ値になる。
    pub key: Option<String>,
}

/// このハートビートで分かった、電源が切れていた期間。`prev` はハートビートを記録する前のデバイス。
fn off_period(prev: &DeviceRow, extra: &Extra, now: Ms) -> Option<(Ms, Ms)> {
    let booted = now.checked_sub(extra.uptime_ms.filter(|u| *u >= 0)?)?;
    // 最後の連絡のあとに起動していなければ、切れていた期間は無い（再送もここで除かれる）
    if prev.state == "new" || booted <= prev.last_seen {
        return None;
    }
    if prev.state == "off" {
        return Some((prev.last_seen, booted));
    }
    let off_at = extra.off_at?;
    (off_at >= prev.last_seen - SLACK && off_at <= booted + SLACK).then(|| (off_at.min(booted), booted))
}

/// ハートビートを受けたときの、接続の状態の通知と、記録の修正。
pub(crate) async fn on_heartbeat(
    state: &AppState,
    prev: &DeviceRow,
    extra: &Extra,
    now: Ms,
) -> AppResult<()> {
    let off = off_period(prev, extra, now);
    let mut used_while_off = false;
    if let Some((from, to)) = off {
        used_while_off =
            usage::used_between(&state.pool, &prev.id, from + SLACK, to - SLACK).await?;
    }
    let message = match off {
        _ if used_while_off => format!("{}: 電源オフの間に使用の記録があります", prev.name),
        _ if prev.state != "suspect" => return Ok(()),
        Some((from, to)) => {
            // 連絡が無かったのが電源オフのためだけなら、「連絡がありません」の記録は消す
            if from - prev.last_seen <= state.config.suspect_after_ms {
                events::delete_offline(&state.pool, &prev.id, prev.last_seen).await?;
            }
            format!("{} は電源オフでした（{}）", prev.name, duration(to - from))
        }
        None => format!("{} が再び接続しました", prev.name),
    };
    emit(state, &prev.user_id, Some(&prev.id), EventKind::DeviceOnline, &message).await?;
    Ok(())
}

/// 電源を切るという通知。
pub(crate) async fn shutdown(state: &AppState, device_id: &str, now: Ms) -> AppResult<()> {
    devices::power_off(&state.pool, device_id, now).await?;
    Ok(())
}

fn duration(ms: Ms) -> String {
    let min = (ms / 60_000).max(1);
    match (min / 1440, min / 60, min % 60) {
        (0, 0, m) => format!("{m}分"),
        (0, h, 0) => format!("{h}時間"),
        (0, h, m) => format!("{h}時間{m}分"),
        (d, ..) => format!("{d}日"),
    }
}
