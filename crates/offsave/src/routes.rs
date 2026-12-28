//! REST の API（`/api`）。

use axum::extract::{Path, Query, State};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use offsave_core::model::{Limit, Rule, Target, valid_key};
use offsave_core::protocol::{
    DeviceInfo, Event, EventKind, Friend, FriendState, User, UserSettings, UserStatus,
};
use offsave_core::time::{logical_day, parse_date};
use serde::{Deserialize, Serialize};

use crate::db::now_ms;
use crate::error::{AppError, AppResult};
use crate::service::{self, can_view, clock_of, emit, recipients};
use crate::state::SharedState;
use crate::store::friends::RequestResult;
use crate::store::users::UserRow;
use crate::store::{devices, events, friends, hidden, pause_apps, rules, users};
use crate::timeutil::valid_timezone;
use server_kit::auth::CurrentUser;

/// Accessibility を拒むアプリの上限数
const MAX_PAUSE_APPS: usize = 20;
/// 非表示にするアプリ・サイトの上限数
const MAX_HIDDEN: usize = 500;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/me", get(me))
        .route("/me/settings", put(update_settings))
        .route("/people", get(list_people))
        .route("/friends", get(list_friends).post(request_friend))
        .route("/friends/{id}/accept", post(accept_friend))
        .route("/friends/{id}", delete(remove_friend))
        .route("/devices", post(register_device))
        .route("/devices/{id}", delete(remove_device))
        .route("/devices/{id}/name", put(rename_device))
        .route("/users/{id}/status", get(user_status))
        .route("/users/{id}/usage", get(user_usage))
        .route("/users/{id}/pages", get(user_pages))
        .route("/users/{id}/rules", post(create_rule))
        .route("/users/{id}/overrides", post(create_override))
        .route("/users/{id}/pause-apps", put(set_pause_apps))
        .route("/pause-apps", get(list_pause_apps).post(change_pause_apps))
        .route("/hidden", get(list_hidden).post(change_hidden))
        .route("/shared-settings", get(shared_settings))
        .route("/rules/{id}", put(update_rule).delete(delete_rule))
        .route("/overrides/{id}", delete(delete_override))
        .route("/events", get(list_events))
        .route("/icons", get(get_icon))
        .route("/ws/device", get(crate::ws::device_ws))
}

#[derive(Serialize)]
struct MeResponse {
    user: User,
    settings: UserSettings,
}

async fn me(CurrentUser(user): CurrentUser<UserRow>) -> Json<MeResponse> {
    Json(MeResponse {
        user: user.to_user(),
        settings: user.settings(),
    })
}

async fn update_settings(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<UserRow>,
    Json(body): Json<UserSettings>,
) -> AppResult<Json<UserSettings>> {
    if !valid_timezone(&body.timezone) {
        return Err(AppError::bad_request(
            "タイムゾーンが不正です（例: Asia/Tokyo）",
        ));
    }
    if body.day_boundary_min >= 1440 {
        return Err(AppError::bad_request(
            "日付の境界は 0〜1439 分で指定してください",
        ));
    }
    if body.week_start > 6 {
        return Err(AppError::bad_request(
            "週の始まりは 0（月）〜6（日）で指定してください",
        ));
    }
    let before = user.settings();
    users::update_settings(
        &state.pool,
        &user.id,
        &body.timezone,
        body.day_boundary_min,
        body.week_start,
    )
    .await?;
    // 週の始まりは、表示だけの設定（制限に関係しない）なので、友達には通知しない
    if before.timezone != body.timezone || before.day_boundary_min != body.day_boundary_min {
        emit(
            &state,
            &user.id,
            None,
            EventKind::SettingsChanged,
            &format!(
                "タイムゾーンを {}、日付の境界を {:02}:{:02} にしました",
                body.timezone,
                body.day_boundary_min / 60,
                body.day_boundary_min % 60
            ),
        )
        .await?;
        crate::service::refresh_policy(&state, &user.id);
    }
    Ok(Json(body))
}

// ---- 友達 ----

/// 友達にできる人（offsave を使っていて、まだ友達でも申請中でもない人）。名前の検索に使う。
async fn list_people(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<UserRow>,
) -> AppResult<Json<Vec<User>>> {
    let related: std::collections::HashSet<String> = friends::list(&state.pool, &user.id)
        .await?
        .into_iter()
        .map(|(u, _)| u.id)
        .collect();
    Ok(Json(
        users::others(&state.pool, &user.id)
            .await?
            .into_iter()
            .filter(|u| !related.contains(&u.id))
            .map(|u| u.to_user())
            .collect(),
    ))
}

async fn list_friends(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<UserRow>,
) -> AppResult<Json<Vec<Friend>>> {
    let list = friends::list(&state.pool, &user.id).await?;
    Ok(Json(
        list.into_iter()
            .map(|(u, state)| Friend {
                user: u.to_user(),
                state,
            })
            .collect(),
    ))
}

#[derive(Deserialize)]
struct FriendRequest {
    login_name: String,
}

async fn request_friend(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<UserRow>,
    Json(body): Json<FriendRequest>,
) -> AppResult<Json<Friend>> {
    let other = users::by_login(&state.pool, body.login_name.trim())
        .await?
        .ok_or_else(|| AppError::not_found("そのユーザーはまだ Offsave を使っていません（先に相手がアプリを開く必要があります）"))?;
    if other.id == user.id {
        return Err(AppError::bad_request("自分は友達にできません"));
    }
    let (result_state, event_kind) = match friends::request(&state.pool, &user.id, &other.id)
        .await?
    {
        RequestResult::Requested => (FriendState::PendingOut, None),
        RequestResult::Accepted => (FriendState::Accepted, Some(EventKind::FriendAdded)),
        RequestResult::AlreadyFriends => return Err(AppError::conflict("すでに友達です")),
        RequestResult::AlreadyRequested => return Err(AppError::conflict("すでに申請しています")),
    };
    if let Some(kind) = event_kind {
        let msg = format!(
            "{} と {} が友達になりました",
            user.display_name, other.display_name
        );
        emit(&state, &user.id, None, kind, &msg).await?;
        emit(&state, &other.id, None, kind, &msg).await?;
        crate::service::refresh_policy(&state, &user.id);
        crate::service::refresh_policy(&state, &other.id);
    }
    Ok(Json(Friend {
        user: other.to_user(),
        state: result_state,
    }))
}

async fn accept_friend(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<UserRow>,
    Path(other_id): Path<String>,
) -> AppResult<Json<Friend>> {
    let other = users::get(&state.pool, &other_id)
        .await?
        .ok_or_else(|| AppError::not_found("ユーザーがいません"))?;
    if !friends::accept(&state.pool, &user.id, &other.id).await? {
        return Err(AppError::not_found("承認できる申請がありません"));
    }
    let msg = format!(
        "{} と {} が友達になりました",
        user.display_name, other.display_name
    );
    emit(&state, &user.id, None, EventKind::FriendAdded, &msg).await?;
    emit(&state, &other.id, None, EventKind::FriendAdded, &msg).await?;
    Ok(Json(Friend {
        user: other.to_user(),
        state: FriendState::Accepted,
    }))
}

/// 申請の取り消し・拒否・友達の解消（一方的にできる）。
async fn remove_friend(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<UserRow>,
    Path(other_id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let other = users::get(&state.pool, &other_id)
        .await?
        .ok_or_else(|| AppError::not_found("ユーザーがいません"))?;
    // 解消の前に、イベントを見られる人を決める（解消後は友達ではなくなる）
    let was_accepted = match friends::remove(&state.pool, &user.id, &other.id).await? {
        Some(accepted) => accepted,
        None => return Err(AppError::not_found("関係がありません")),
    };
    if was_accepted {
        let msg = format!(
            "{} が {} との友達を解消しました",
            user.display_name, other.display_name
        );
        // 解消した本人と相手の両方に残す（解消後なので、それぞれ自分宛てに記録する）
        let e1 =
            events::insert(&state.pool, &user.id, None, EventKind::FriendRemoved, &msg).await?;
        let e2 =
            events::insert(&state.pool, &other.id, None, EventKind::FriendRemoved, &msg).await?;
        state
            .hub
            .push_event(&e1, &[user.id.clone(), other.id.clone()]);
        state
            .hub
            .push_event(&e2, &[user.id.clone(), other.id.clone()]);
        crate::service::refresh_policy(&state, &user.id);
        crate::service::refresh_policy(&state, &other.id);
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ---- デバイス ----

#[derive(Deserialize)]
struct DeviceRegistration {
    name: String,
    platform: String,
}

#[derive(Serialize)]
struct DeviceRegistered {
    device: DeviceInfo,
    /// この 1 回しか見られない。デバイスに保存する。
    token: String,
}

fn device_name(sent: &str) -> AppResult<&str> {
    let name = sent.trim();
    if name.is_empty() || name.chars().count() > 60 {
        return Err(AppError::bad_request(
            "デバイス名は 1〜60 文字にしてください",
        ));
    }
    Ok(name)
}

async fn register_device(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<UserRow>,
    Json(body): Json<DeviceRegistration>,
) -> AppResult<Json<DeviceRegistered>> {
    let name = device_name(&body.name)?;
    if !matches!(body.platform.as_str(), "android" | "windows" | "linux") {
        return Err(AppError::bad_request(
            "platform は android / windows / linux のいずれかです",
        ));
    }
    let (row, token) = devices::create(&state.pool, &user.id, name, &body.platform).await?;
    emit(
        &state,
        &user.id,
        Some(&row.id),
        EventKind::DeviceAdded,
        &format!("デバイス「{name}」（{}）が追加されました", body.platform),
    )
    .await?;
    Ok(Json(DeviceRegistered {
        device: row.to_info(),
        token,
    }))
}

#[derive(Deserialize)]
struct DeviceName {
    name: String,
}

/// 本人のデバイスの名前を変える。アプリが、tailnet の名前が変わったときに送る。
async fn rename_device(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<UserRow>,
    Path(id): Path<String>,
    Json(body): Json<DeviceName>,
) -> AppResult<Json<serde_json::Value>> {
    let name = device_name(&body.name)?;
    let device = devices::get(&state.pool, &id)
        .await?
        .filter(|d| d.removed_at.is_none() && d.user_id == user.id)
        .ok_or_else(|| AppError::not_found("デバイスがありません"))?;
    if device.name != name {
        devices::rename(&state.pool, &device.id, &device.name, name).await?;
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn remove_device(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<UserRow>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let device = devices::get(&state.pool, &id)
        .await?
        .filter(|d| d.removed_at.is_none())
        .ok_or_else(|| AppError::not_found("デバイスがありません"))?;
    // 本人と友達が削除できる（友達は、もう使わないデバイスの整理や、手放したデバイスの切り離し用）。どちらも友達に通知する
    let owner = target_user(&state, &device.user_id).await?;
    require_access(&state, &user, &owner.id, false).await?;
    devices::remove(&state.pool, &device.id).await?;
    let by = if owner.id == user.id {
        String::new()
    } else {
        format!("（{} による削除）", user.display_name)
    };
    emit(
        &state,
        &owner.id,
        Some(&device.id),
        EventKind::DeviceRemoved,
        &format!("デバイス「{}」が削除されました{by}", device.name),
    )
    .await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ---- アイコン ----

#[derive(Deserialize)]
struct IconQuery {
    key: String,
}

/// サイトのファビアイコンを取り直す間隔（取れたとき / 取れなかったとき）
const SITE_ICON_TTL_MS: i64 = 7 * 86_400_000;
const SITE_ICON_MISS_TTL_MS: i64 = 86_400_000;

/// アイコン。アプリ（`android:...`）はデバイスが送ったもの、サイト（`domain:...`）はサーバーが取ったファビアイコン。無ければ 404。
async fn get_icon(
    State(state): State<SharedState>,
    CurrentUser(_me): CurrentUser<UserRow>,
    Query(q): Query<IconQuery>,
) -> AppResult<axum::response::Response> {
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;
    if !offsave_core::model::valid_key(&q.key) {
        return Err(AppError::bad_request("識別子が不正です"));
    }
    let now = now_ms();
    let mut row = crate::store::icons::get(&state.pool, &q.key).await?;
    if let Some(domain) = q.key.strip_prefix("domain:") {
        let fresh = row.as_ref().is_some_and(|r| {
            let ttl = if r.data.is_some() {
                SITE_ICON_TTL_MS
            } else {
                SITE_ICON_MISS_TTL_MS
            };
            now - r.updated_at < ttl
        });
        if !fresh {
            let fetched = crate::favicon::fetch(domain).await;
            let (mime, data) = match &fetched {
                Some((m, d)) => (*m, Some(d.as_slice())),
                None => ("", None),
            };
            crate::store::icons::put(&state.pool, &q.key, mime, data, now, None).await?;
            row = crate::store::icons::get(&state.pool, &q.key).await?;
        }
    }
    let Some((mime, data)) = row.and_then(|r| r.data.map(|d| (r.mime, d))) else {
        return Err(AppError::not_found("アイコンがありません"));
    };
    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_str(&mime)
                    .unwrap_or(HeaderValue::from_static("application/octet-stream")),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=86400"),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        data,
    )
        .into_response())
}

// ---- 状態・ルール ----

async fn target_user(state: &SharedState, id: &str) -> AppResult<UserRow> {
    users::get(&state.pool, id)
        .await?
        .ok_or_else(|| AppError::not_found("ユーザーがいません"))
}

async fn user_status(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<UserRow>,
    Path(id): Path<String>,
) -> AppResult<Json<UserStatus>> {
    if !can_view(&state, &me.id, &id).await? {
        return Err(AppError::forbidden("友達のみ閲覧できます"));
    }
    let target = target_user(&state, &id).await?;
    Ok(Json(service::user_status(&state, &target, now_ms()).await?))
}

#[derive(Deserialize)]
struct UsageQuery {
    /// 論理日の日付 `YYYY-MM-DD`（この日から `days` 日ぶん）。
    from: String,
    #[serde(default = "one_week")]
    days: u32,
    /// true なら、`from` の 1 日を 1 時間ごと（24 個）に分ける。
    #[serde(default)]
    hourly: bool,
}

fn one_week() -> u32 {
    7
}

/// 利用の履歴（日ごと・時間ごと）。本人と友達だけが見られる。
async fn user_usage(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<UserRow>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<UsageQuery>,
) -> AppResult<Json<offsave_core::protocol::UsageHistory>> {
    if !can_view(&state, &me.id, &id).await? {
        return Err(AppError::forbidden("友達のみ閲覧できます"));
    }
    let from = parse_date(&q.from)
        .ok_or_else(|| AppError::bad_request("日付は YYYY-MM-DD で指定してください"))?;
    if q.days > 31 {
        return Err(AppError::bad_request(
            "一度に見られるのは 31 日ぶんまでです",
        ));
    }
    let target = target_user(&state, &id).await?;
    Ok(Json(
        service::usage_history(&state, &target, from, q.days, q.hourly, now_ms()).await?,
    ))
}

#[derive(Deserialize)]
struct PagesQuery {
    /// サイト（`domain:example.com`）。
    key: String,
    /// 論理日の日付 `YYYY-MM-DD`。
    date: String,
    /// 指すと、その日の何時台（0〜23。論理日の始まりから数える）に絞る。
    hour: Option<u32>,
}

/// サイトで見ていたページ（題名ごとの秒数）。本人と友達だけが見られる。
async fn user_pages(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<UserRow>,
    Path(id): Path<String>,
    Query(q): Query<PagesQuery>,
) -> AppResult<Json<Vec<offsave_core::protocol::PageUsage>>> {
    if !can_view(&state, &me.id, &id).await? {
        return Err(AppError::forbidden("友達のみ閲覧できます"));
    }
    if !q.key.starts_with("domain:") || !valid_key(&q.key) {
        return Err(AppError::bad_request("サイトの識別子を指定してください"));
    }
    let day = parse_date(&q.date)
        .ok_or_else(|| AppError::bad_request("日付は YYYY-MM-DD で指定してください"))?;
    if q.hour.is_some_and(|h| h > 23) {
        return Err(AppError::bad_request("時間は 0〜23 で指定してください"));
    }
    let target = target_user(&state, &id).await?;
    let d = offsave_core::time::logical_day_of(day, &clock_of(&target, now_ms()));
    let (lo, hi) = match q.hour {
        Some(h) => (
            d.start + i64::from(h) * offsave_core::time::HOUR_MS,
            d.start + i64::from(h + 1) * offsave_core::time::HOUR_MS,
        ),
        None => (d.start, d.end),
    };
    let mut pages =
        crate::store::usage::page_usage(&state.pool, &target.id, &q.key, lo, hi).await?;
    pages.truncate(100);
    Ok(Json(pages))
}

#[derive(Deserialize)]
struct RuleInput {
    name: String,
    targets: Vec<Target>,
    limits: Vec<Limit>,
    #[serde(default = "yes")]
    enabled: bool,
}

fn yes() -> bool {
    true
}

impl RuleInput {
    fn into_rule(self) -> AppResult<Rule> {
        let rule = Rule {
            id: String::new(),
            name: self.name.trim().to_owned(),
            targets: self.targets,
            limits: self.limits,
            enabled: self.enabled,
        };
        rule.validate().map_err(AppError::bad_request)?;
        Ok(rule)
    }
}

/// 1 つのアプリ・サイトは、1 つのルールにしか入れられない。`rule` の対象が、同じ人の他のルールと重なっていないかを確認する。
async fn check_targets_free(state: &SharedState, owner_id: &str, rule: &Rule) -> AppResult<()> {
    for other in rules::list(&state.pool, owner_id).await? {
        if other.rule.id == rule.id {
            continue;
        }
        for t in &rule.targets {
            let clash = t.keys.iter().any(|k| {
                other.rule.targets.iter().any(|o| {
                    o.keys
                        .iter()
                        .any(|ok| offsave_core::model::keys_overlap(ok, k))
                })
            });
            if clash {
                return Err(AppError::bad_request(format!(
                    "「{}」は、ルール「{}」にすでに含まれています（1 つのアプリ・サイトは、1 つのルールにしか追加できません）",
                    t.label,
                    other.rule.display_name()
                )));
            }
        }
    }
    Ok(())
}

/// 本人か友達か。`friend_only` なら友達だけ（本人は不可）。
async fn require_access(
    state: &SharedState,
    me: &UserRow,
    owner_id: &str,
    friend_only: bool,
) -> AppResult<()> {
    if me.id == owner_id {
        return if friend_only {
            Err(AppError::forbidden(
                "自分では変えられません（友達に頼んでください）",
            ))
        } else {
            Ok(())
        };
    }
    if crate::store::friends::is_friend(&state.pool, &me.id, owner_id).await? {
        Ok(())
    } else {
        Err(AppError::forbidden("友達のみ操作できます"))
    }
}

async fn rule_changed(
    state: &SharedState,
    owner: &UserRow,
    by: &UserRow,
    what: &str,
) -> AppResult<()> {
    emit(
        state,
        &owner.id,
        None,
        EventKind::RuleChanged,
        &format!("{} が {what}", by.display_name),
    )
    .await?;
    crate::service::refresh_policy(state, &owner.id);
    Ok(())
}

/// ルールを足す。自分に足せるのは「厳しくする」ためなので、本人でもよい。
async fn create_rule(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<UserRow>,
    Path(owner_id): Path<String>,
    Json(body): Json<RuleInput>,
) -> AppResult<Json<Rule>> {
    require_access(&state, &me, &owner_id, false).await?;
    let owner = target_user(&state, &owner_id).await?;
    let mut rule = body.into_rule()?;
    check_targets_free(&state, &owner.id, &rule).await?;
    rule.id = rules::insert(&state.pool, &owner.id, &me.id, &rule).await?;
    rule_changed(
        &state,
        &owner,
        &me,
        &format!("ルール「{}」を追加しました", rule.display_name()),
    )
    .await?;
    Ok(Json(rule))
}

async fn update_rule(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<UserRow>,
    Path(id): Path<String>,
    Json(body): Json<RuleInput>,
) -> AppResult<Json<Rule>> {
    let stored = rules::get(&state.pool, &id)
        .await?
        .ok_or_else(|| AppError::not_found("ルールがありません"))?;
    let is_owner = me.id == stored.owner_id;
    if !is_owner {
        require_access(&state, &me, &stored.owner_id, true).await?;
    }
    let mut rule = body.into_rule()?;
    rule.id = id.clone();
    if is_owner {
        // 本人は、ルールを緩めない変更だけできる
        rule.check_not_looser_than(&stored.rule)
            .map_err(AppError::forbidden)?;
    }
    let owner = target_user(&state, &stored.owner_id).await?;
    check_targets_free(&state, &owner.id, &rule).await?;
    rules::update(&state.pool, &id, &rule).await?;
    rule_changed(
        &state,
        &owner,
        &me,
        &format!("ルール「{}」を変更しました", rule.display_name()),
    )
    .await?;
    Ok(Json(rule))
}

async fn delete_rule(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<UserRow>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let stored = rules::get(&state.pool, &id)
        .await?
        .ok_or_else(|| AppError::not_found("ルールがありません"))?;
    require_access(&state, &me, &stored.owner_id, true).await?;
    let owner = target_user(&state, &stored.owner_id).await?;
    rules::delete(&state.pool, &id).await?;
    rule_changed(
        &state,
        &owner,
        &me,
        &format!("ルール「{}」を削除しました", stored.rule.display_name()),
    )
    .await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
struct OverrideInput {
    /// 論理日（`YYYY-MM-DD`）。
    date: String,
    /// 省略すると全ルール。
    rule_id: Option<String>,
}

async fn create_override(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<UserRow>,
    Path(owner_id): Path<String>,
    Json(body): Json<OverrideInput>,
) -> AppResult<Json<offsave_core::model::Override>> {
    require_access(&state, &me, &owner_id, true).await?;
    let owner = target_user(&state, &owner_id).await?;
    if parse_date(&body.date).is_none() {
        return Err(AppError::bad_request(
            "日付は YYYY-MM-DD で指定してください",
        ));
    }
    let today = logical_day(now_ms(), &clock_of(&owner, now_ms())).date;
    if body.date < today {
        return Err(AppError::bad_request("過去の日付は指定できません"));
    }
    if let Some(rule_id) = &body.rule_id {
        let stored = rules::get(&state.pool, rule_id).await?;
        if stored.is_none_or(|s| s.owner_id != owner.id) {
            return Err(AppError::bad_request("そのルールはありません"));
        }
    }
    let id = rules::insert_override(
        &state.pool,
        &owner.id,
        &me.id,
        &body.date,
        body.rule_id.as_deref(),
    )
    .await?;
    rule_changed(
        &state,
        &owner,
        &me,
        &format!("{} の制限を外しました", body.date),
    )
    .await?;
    Ok(Json(offsave_core::model::Override {
        id,
        date: body.date,
        rule_id: body.rule_id,
    }))
}

#[derive(Deserialize)]
struct PauseAppsInput {
    keys: Vec<String>,
}

/// 前の版のアプリ向け: 一覧をまるごと送ってくる。いまの全員の一覧との差を、足し・外しとして扱う。
async fn set_pause_apps(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<UserRow>,
    Path(owner_id): Path<String>,
    Json(body): Json<PauseAppsInput>,
) -> AppResult<Json<Vec<String>>> {
    require_access(&state, &me, &owner_id, false).await?;
    let before = pause_apps::list(&state.pool).await?;
    let add: Vec<String> = body
        .keys
        .iter()
        .filter(|k| !before.contains(k))
        .cloned()
        .collect();
    let remove: Vec<String> = before
        .iter()
        .filter(|k| !body.keys.contains(k))
        .cloned()
        .collect();
    change_pause_apps_by(&state, &me, add, remove)
        .await
        .map(Json)
}

/// 監視を一時停止するアプリ（Accessibility を拒むアプリ。決済アプリなど）。これが前面にある間だけ、デバイスは監視を一時停止する。
/// 一覧は全員で 1 つ。サーバーの利用者なら誰でも足し・外しでき、そのたびに全員に通知する。
async fn change_pause_apps(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<UserRow>,
    Json(body): Json<HiddenInput>,
) -> AppResult<Json<Vec<String>>> {
    change_pause_apps_by(&state, &me, body.add, body.remove)
        .await
        .map(Json)
}

async fn change_pause_apps_by(
    state: &SharedState,
    me: &UserRow,
    mut add: Vec<String>,
    remove: Vec<String>,
) -> AppResult<Vec<String>> {
    add.sort();
    add.dedup();
    // この仕組みは Android のアプリだけ。サイトや他 OS の識別子は受け付けない
    if add
        .iter()
        .any(|k| !k.starts_with("android:") || !valid_key(k))
    {
        return Err(AppError::bad_request(
            "Android のアプリ（android:…）のみ指定できます",
        ));
    }
    if remove.iter().any(|k| !valid_key(k)) {
        return Err(AppError::bad_request("識別子が正しくありません"));
    }
    let before = pause_apps::list(&state.pool).await?;
    let after = before.iter().filter(|k| !remove.contains(k)).count()
        + add.iter().filter(|k| !before.contains(k)).count();
    if after > MAX_PAUSE_APPS {
        return Err(AppError::bad_request(format!(
            "{MAX_PAUSE_APPS} 件までです"
        )));
    }
    let (added, removed) = pause_apps::change(&state.pool, &me.id, &add, &remove).await?;
    if !added.is_empty() || !removed.is_empty() {
        let mut parts = Vec::new();
        if !added.is_empty() {
            parts.push(format!(
                "「{}」を足しました",
                app_names(state, &added).await?
            ));
        }
        if !removed.is_empty() {
            parts.push(format!(
                "「{}」を外しました",
                app_names(state, &removed).await?
            ));
        }
        service::emit_shared(
            state,
            &me.id,
            EventKind::RuleChanged,
            &format!(
                "{} が、監視を一時停止するアプリに{}",
                me.display_name,
                parts.join("。また、")
            ),
        )
        .await?;
    }
    Ok(pause_apps::list(&state.pool).await?)
}

/// アプリの表示名を「、」でつなぐ。表示名が無ければ、パッケージ名。
async fn app_names(state: &SharedState, keys: &[String]) -> AppResult<String> {
    let mut out = Vec::new();
    for k in keys {
        let label = crate::store::usage::label_of_key(&state.pool, k).await?;
        out.push(label.unwrap_or_else(|| k.trim_start_matches("android:").to_owned()));
    }
    Ok(out.join("、"))
}

async fn list_pause_apps(State(state): State<SharedState>) -> AppResult<Json<Vec<String>>> {
    Ok(Json(pause_apps::list(&state.pool).await?))
}

/// 全員で 1 つの設定。他のアプリ（Widfull など）が読むための API。形は README の「全員で 1 つの設定」。
#[derive(Serialize)]
struct SharedSettings {
    pause_apps: Vec<String>,
    hidden: Vec<String>,
}

async fn shared_settings(State(state): State<SharedState>) -> AppResult<Json<SharedSettings>> {
    Ok(Json(SharedSettings {
        pause_apps: pause_apps::list(&state.pool).await?,
        hidden: hidden::list(&state.pool).await?,
    }))
}

#[derive(Deserialize)]
struct HiddenInput {
    #[serde(default)]
    add: Vec<String>,
    #[serde(default)]
    remove: Vec<String>,
}

/// 「今日の利用」で初めは隠すもの。`add` は足し（すでにあるものはそのまま = 和集合）、`remove` は外す。
/// 一覧は全員で 1 つ（誰が見ても同じ基準）。表示だけの設定（記録・制限には関係しない）で、隠したものは「非表示アプリを表示」で見られる。
/// サーバーの利用者なら誰でも変えられる。友達には通知しない。
async fn change_hidden(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<UserRow>,
    Json(body): Json<HiddenInput>,
) -> AppResult<Json<Vec<String>>> {
    if body.add.iter().chain(&body.remove).any(|k| !valid_key(k)) {
        return Err(AppError::bad_request("識別子が正しくありません"));
    }
    hidden::change(&state.pool, &me.id, &body.add, &body.remove).await?;
    let keys = hidden::list(&state.pool).await?;
    if keys.len() > MAX_HIDDEN {
        // 上限を超えた分は受け付けない（元に戻す）
        hidden::change(&state.pool, &me.id, &[], &body.add).await?;
        return Err(AppError::bad_request(format!("{MAX_HIDDEN} 件までです")));
    }
    Ok(Json(keys))
}

async fn list_hidden(State(state): State<SharedState>) -> AppResult<Json<Vec<String>>> {
    Ok(Json(hidden::list(&state.pool).await?))
}

async fn delete_override(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<UserRow>,
    Path(id): Path<String>,
) -> AppResult<Json<serde_json::Value>> {
    let row = rules::get_override(&state.pool, &id)
        .await?
        .ok_or_else(|| AppError::not_found("オーバーライドがありません"))?;
    require_access(&state, &me, &row.owner_id, true).await?;
    let owner = target_user(&state, &row.owner_id).await?;
    rules::delete_override(&state.pool, &id).await?;
    rule_changed(
        &state,
        &owner,
        &me,
        &format!("{} の制限の解除を取り消しました", row.date),
    )
    .await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ---- イベント ----

#[derive(Deserialize)]
struct EventsQuery {
    limit: Option<i64>,
}

/// 自分と友達についてのイベント（新しい順）。
async fn list_events(
    State(state): State<SharedState>,
    CurrentUser(me): CurrentUser<UserRow>,
    Query(q): Query<EventsQuery>,
) -> AppResult<Json<Vec<Event>>> {
    let to = recipients(&state, &me.id).await?;
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    Ok(Json(events::list(&state.pool, &to, None, limit).await?))
}
