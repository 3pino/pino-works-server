//! WebDAV（共有フォルダを、ネットワークドライブとしてエクスプローラー等からつなぐ）。
//!
//! `/dav/` の直下に `attachments/`（添付の仮想フォルダ。中のファイルは、名前の変更と削除ができ、中身は置き換えない）と、
//! 共有フォルダ（`public/`）の中身がある。
//! 設計は `docs/api/shared-folder.md`。プロトコルの処理は dav-server クレートに任せる。

pub mod conditions;
pub mod fs;
pub mod names;
pub mod props;
pub mod tree;
pub mod usage;

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{StatusCode, Uri};
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use dav_server::davpath::DavPath;
use dav_server::ls::DavLockSystem;
use dav_server::{DavHandler, DavMethodSet, memls::MemLs};

use disnans_shared::User;
use server_kit::auth::CurrentUser;

use crate::attachments;
use crate::auth;
use crate::state::SharedState;
use crate::trash;
use crate::webdav::conditions::Conditions;

/// dav-server に許可するメソッド。書き込みは fs.rs の規則で守る。
const METHODS: &[&str] = &[
    "OPTIONS",
    "PROPFIND",
    "PROPPATCH",
    "GET",
    "HEAD",
    "PUT",
    "MKCOL",
    "DELETE",
    "MOVE",
    "COPY",
    "LOCK",
    "UNLOCK",
];
/// The limit which dav-server puts on the bodies it reads itself
const MAX_XML: usize = 64 * 1024;
/// URL の先頭（`/dav`）。dav-server に渡す前に取り除く。
const PREFIX: &str = "/dav";

/// dav-server のハンドラーを作る。利用者（`user_id`）ごと・要求ごとに作る。ロックの表は `locks` で共有する。
/// `transfer` は [`fs::SharedFs::transfer`]、`conditions` は [`fs::SharedFs::conditions`]。
fn handler(
    state: &SharedState,
    user_id: &str,
    locks: MemLs,
    transfer: Option<bool>,
    conditions: Option<Arc<Conditions>>,
) -> DavHandler {
    let mut fs = fs::SharedFs::new(state, user_id);
    fs.transfer = transfer;
    fs.conditions = conditions;
    DavHandler::builder()
        .filesystem(Box::new(fs))
        .locksystem(Box::new(locks))
        .strip_prefix(PREFIX)
        .principal("disnans")
        .methods(DavMethodSet::from_vec(METHODS.to_vec()).expect("メソッドの名前"))
        .build_handler()
}

/// Lock tokens under which a write over an attachment was refused. Windows answers such a refusal with a DELETE
/// of the same file under the same lock, which would take the original away.
#[derive(Clone, Default)]
struct RefusedWrites(Arc<Mutex<HashSet<String>>>);

impl RefusedWrites {
    fn tokens(&self) -> MutexGuard<'_, HashSet<String>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The lock tokens in a header of a request (`if`, `lock-token`).
fn lock_tokens(req: &Request, header: &str) -> Vec<String> {
    req.headers()
        .get_all(header)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split('<').skip(1))
        .filter_map(|rest| rest.split_once('>'))
        .map(|(token, _)| token)
        // The locks of `MemLs` have such tokens. The other `<...>` of `If` name a resource
        .filter(|token| token.starts_with("urn:uuid:"))
        .map(str::to_owned)
        .collect()
}

/// Releases a lock of the file which `uri` names.
async fn unlock(locks: &MemLs, uri: &Uri, token: &str) {
    let Ok(mut path) = DavPath::new(uri.path()) else {
        return;
    };
    if path.set_prefix(PREFIX).is_ok() {
        let _ = locks.unlock(&path, token).await;
    }
}

/// Whether a write to `attachments/<name>` would replace contents.
async fn holds_contents(state: &SharedState, name: &str) -> bool {
    matches!(
        attachments::holder(&state.pool, name).await,
        Ok(Some(row)) if !attachments::takes_content(&row)
    )
}

/// DELETE で、共有フォルダの直下そのもの（`/dav`）か、`attachments` フォルダを指しているか。
/// パスは一つずつ取り出して比べる（`..` があれば、安全のため同じく拒否する）。
fn deletes_a_reserved_folder(req: &Request) -> bool {
    if req.method() != axum::http::Method::DELETE {
        return false;
    }
    let raw = req.uri().path();
    let decoded = percent_encoding::percent_decode_str(raw).decode_utf8_lossy();
    let segs: Vec<&str> = decoded.split('/').filter(|s| !s.is_empty()).collect();
    if segs.contains(&"..") {
        return true;
    }
    match segs.as_slice() {
        ["dav"] => true,
        ["dav", name] => *name == tree::ATTACHMENTS_DIR,
        _ => false,
    }
}

/// MOVE・COPY の宛先にできない、直下の 2 つのフォルダ（共有フォルダそのものと `attachments`）。`rel` は
/// `/dav` の後ろ。直下そのものは、dav-server が親を調べるときに panic する。
fn is_reserved_destination(rel: &[String]) -> bool {
    match rel {
        [] => true,
        [name] => name == tree::ATTACHMENTS_DIR,
        _ => false,
    }
}

fn forbidden_response() -> Response {
    (StatusCode::FORBIDDEN, "この場所は変更できません").into_response()
}

/// dav-server の失敗を、HTTP の状態にする（ゴミ箱の直接の処理で使う）。
fn fs_status(e: dav_server::fs::FsError) -> StatusCode {
    use dav_server::fs::FsError;
    match e {
        FsError::NotFound => StatusCode::NOT_FOUND,
        FsError::Forbidden => StatusCode::FORBIDDEN,
        FsError::Exists => StatusCode::CONFLICT,
        FsError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        FsError::InsufficientStorage => StatusCode::INSUFFICIENT_STORAGE,
        FsError::NotImplemented => StatusCode::NOT_IMPLEMENTED,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// パスを、正規の区切りの列にする（パーセントを戻し、`.` を捨て、`..` は一つ前に戻す）。
/// dav-server が実際に使うパスと同じになるように、デコードは一度だけ行う。
fn canonical_segments(raw: &str) -> Vec<String> {
    let decoded = percent_encoding::percent_decode_str(raw).decode_utf8_lossy();
    let mut out: Vec<String> = Vec::new();
    for part in decoded.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other.to_owned()),
        }
    }
    out
}

/// `Destination` ヘッダー（絶対の URL か、パス）の、パスの部分。
fn destination_path(value: &str) -> &str {
    let rest = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"));
    match rest {
        // 絶対の URL: 最初の `/` より後ろがパス（無ければルート）
        Some(after) => after.find('/').map_or("/", |i| &after[i..]),
        None => value,
    }
}

/// マウントの接頭辞（`/dav`）の後ろの区切り。`/dav` の外のものは None。
fn mount_relative(segs: &[String]) -> Option<&[String]> {
    match segs.split_first() {
        Some((first, rest)) if first == "dav" => Some(rest),
        _ => None,
    }
}

/// `attachments/` の中の名前を指すパスか。
fn in_attachments(rel: &[String]) -> bool {
    matches!(rel, [first, _, ..] if first == tree::ATTACHMENTS_DIR)
}

/// 仮想のゴミ箱（`.trash`）の中のパスか。
fn in_trash(rel: &[String]) -> bool {
    rel.first()
        .is_some_and(|f| f.eq_ignore_ascii_case(trash::NAMESPACE))
}

/// ゴミ箱（仮想の `.trash`）に関わる要求の扱い。
enum TrashRequest {
    /// 普通に処理する
    Normal,
    /// ゴミ箱の項目を完全に消す（直下の一つだけ）。中身を一つずつ消させない
    Purge(String),
    /// ゴミ箱の中の変更（直下そのもの・中身の削除）は拒否
    Forbidden,
}

/// DELETE の扱い（ゴミ箱の中のもののみ）。`rel` は `/dav` の後ろ。
fn trash_delete(rel: &[String]) -> TrashRequest {
    if !in_trash(rel) {
        return TrashRequest::Normal;
    }
    match rel {
        [_, alias] => TrashRequest::Purge(alias.clone()),
        _ => TrashRequest::Forbidden,
    }
}

/// `/dav` 以下のルーター。他の `/api` と同じく、利用者を特定してから通す。
pub fn router(state: SharedState) -> Router<SharedState> {
    // ロックの表は全員で共有する（MemLs は複製しても中身は同じ表を指す）
    let locks = *MemLs::new();
    let refused = RefusedWrites::default();
    let state_for_auth = state.clone();
    let serve = move |CurrentUser(user): CurrentUser<User>, mut req: Request| {
        let locks = locks.clone();
        let refused = refused.clone();
        let state = state.clone();
        async move {
            if let Err(err) = crate::shared_storage::require_ready(&state.config).await {
                return err.into_response();
            }
            // フォルダの DELETE は、dav-server が中身を先に一つずつ消す。共有フォルダの直下と
            // `attachments/` は、中身ごと消させない（403）
            if deletes_a_reserved_folder(&req) {
                return forbidden_response();
            }
            let segs = canonical_segments(req.uri().path());
            // `attachments/` の中の名前へ書く要求か
            let mut writes_attachment = false;
            // For a PUT of `attachments/<name>`: the name, and the locks it was sent under
            let mut put: Option<(String, Vec<String>)> = None;
            if req.method().as_str() == "UNLOCK" {
                let released = lock_tokens(&req, "lock-token");
                refused.tokens().retain(|token| !released.contains(token));
            }
            if let Some(rel) = mount_relative(&segs) {
                if req.method() == axum::http::Method::DELETE {
                    let sent = lock_tokens(&req, "if");
                    // The token stays, so that a repeat of the DELETE is refused too
                    let found = sent
                        .into_iter()
                        .find(|token| refused.tokens().contains(token));
                    if let Some(token) = found {
                        // Windows sends no UNLOCK after this, and the lock would keep the file from being
                        // renamed or deleted
                        unlock(&locks, req.uri(), &token).await;
                        return StatusCode::LOCKED.into_response();
                    }
                }
                match req.method().as_str() {
                    "PUT" => {
                        writes_attachment = in_attachments(rel);
                        if let [_, name] = rel
                            && writes_attachment
                        {
                            put = Some((name.clone(), lock_tokens(&req, "if")));
                        }
                    }
                    "DELETE" => match trash_delete(rel) {
                        TrashRequest::Forbidden => return forbidden_response(),
                        TrashRequest::Purge(alias) => {
                            // ゴミ箱の項目を完全に消す（dav-server の再帰は通さない）
                            let fs = fs::SharedFs::new(&state, &user.id);
                            let path = [trash::NAMESPACE.to_owned(), alias];
                            return match fs.remove(&path, true).await {
                                Ok(()) => axum::http::StatusCode::NO_CONTENT.into_response(),
                                Err(e) => fs_status(e).into_response(),
                            };
                        }
                        TrashRequest::Normal => {}
                    },
                    "MOVE" | "COPY" => {
                        let dest = req
                            .headers()
                            .get("destination")
                            .and_then(|v| v.to_str().ok())
                            .map(|v| canonical_segments(destination_path(v)))
                            .unwrap_or_default();
                        if mount_relative(&dest).is_some_and(is_reserved_destination) {
                            return forbidden_response();
                        }
                        writes_attachment = mount_relative(&dest).is_some_and(in_attachments);
                        // ゴミ箱の中が元でも先でも、今あるものは置き換えない: Overwrite を F にして、
                        // 同名があれば 412 で止める
                        if [mount_relative(&segs), mount_relative(&dest)]
                            .into_iter()
                            .flatten()
                            .any(in_trash)
                        {
                            req.headers_mut()
                                .insert("overwrite", axum::http::HeaderValue::from_static("F"));
                        }
                    }
                    _ => {}
                }
            }
            // The modification time which a PROPPATCH sets, and the item it is set on
            let mut set_time = None;
            if req.method().as_str() == "PROPPATCH" {
                if mount_relative(&segs).is_some_and(in_trash) {
                    return forbidden_response();
                }
                let (parts, body) = req.into_parts();
                let Ok(body) = to_bytes(body, MAX_XML).await else {
                    return StatusCode::PAYLOAD_TOO_LARGE.into_response();
                };
                set_time =
                    props::windows_modified(&body).zip(mount_relative(&segs).map(<[_]>::to_vec));
                req = Request::from_parts(parts, Body::from(body));
            }
            let transfer = matches!(req.method().as_str(), "MOVE" | "COPY")
                .then(|| req.headers().get("overwrite").is_none_or(|v| v != "F"));
            let conditions = (req.method() == axum::http::Method::PUT)
                .then(|| Conditions::of(req.headers()))
                .flatten()
                .map(Arc::new);
            let dav = handler(&state, &user.id, locks, transfer, conditions.clone());
            let mut res: Response<dav_server::body::Body> = dav.handle(req).await;
            // The file changed while the body arrived: the same answer as when it had changed before
            if conditions.is_some_and(|c| c.refused()) {
                *res.status_mut() = StatusCode::PRECONDITION_FAILED;
            }
            if let Some((name, tokens)) = put
                && !tokens.is_empty()
                && !res.status().is_success()
                && holds_contents(&state, &name).await
            {
                refused.tokens().extend(tokens);
            }
            if let Some((modified, path)) = set_time
                && res.status() == StatusCode::MULTI_STATUS
            {
                fs::SharedFs::new(&state, &user.id)
                    .set_modified(&path, modified)
                    .await;
            }
            // dav-server answers a taken name with 405, which a client reads as "there is no such method"
            if writes_attachment && res.status() == StatusCode::METHOD_NOT_ALLOWED {
                *res.status_mut() = StatusCode::CONFLICT;
            }
            res.map(axum::body::Body::new)
        }
    };
    Router::new()
        .route("/dav", any(serve.clone()))
        .route("/dav/", any(serve.clone()))
        .route("/dav/{*rest}", any(serve))
        .layer(from_fn_with_state(state_for_auth, auth::middleware))
}
