//! `/api/shared`（共有フォルダ）。WebDAV（`/dav`）と同じ中身と同じ規則で、REST から使う。
//!
//! - `GET /api/shared`: 共有フォルダの中身（一覧）。
//! - `GET /api/shared/{パス}`: フォルダなら一覧、ファイルなら中身（Range 可）。
//! - `PUT /api/shared/{パス}`: 本文をファイルにする（作成・上書き）。親のフォルダが無ければ 409。
//! - `DELETE /api/shared/{パス}`: 削除（フォルダは中身ごと）。
//! - `POST /api/shared`: `{op: "mkdir" | "move" | "copy", ...}`。
//!
//! `attachments/` は読み取り専用（添付の一覧）。名前の検査・一時ファイルからの差し替え・変更の通知は
//! `webdav::fs::SharedFs` が行う。

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use dav_server::fs::{DavFile, FsError, OpenOptions};
use disnans_shared::{SharedEntry, SharedKind, SharedListing, SharedOp, SharedSize};
use futures_util::StreamExt;

use super::files;
use crate::error::{AppError, AppResult};
use crate::pdf_thumb;
use crate::state::SharedState;
use crate::webdav::fs::{Listed, SharedFs, rel};
use crate::webdav::tree::ATTACHMENTS_DIR;
use disnans_shared::User;
use server_kit::auth::CurrentUser;

/// 区切りの列（空の要素は捨てる）。
fn segments(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(super) fn entry(path: &str, l: &Listed) -> SharedEntry {
    SharedEntry {
        name: l.name.clone(),
        path: path.to_owned(),
        kind: if l.meta.dir {
            SharedKind::Dir
        } else {
            SharedKind::File
        },
        size: l.meta.len,
        modified: l.meta.modified_ms(),
        mime: l.mime.clone(),
        message_id: l.message_id.clone(),
        file_id: l.file_id.clone(),
        trash: l.trash.clone(),
    }
}

/// 親のパスと名前から、項目のパス。
fn child_path(parent: &[String], name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{}/{name}", rel(parent))
    }
}

/// 共有フォルダの失敗を、利用者に見せる形にする。
fn map_err(e: FsError) -> AppError {
    match e {
        FsError::NotFound => AppError::not_found("見つかりません"),
        FsError::Forbidden => {
            AppError::forbidden("この場所は変えられません（名前が使えない場合もあります）")
        }
        FsError::Exists => {
            AppError::new(StatusCode::CONFLICT, "exists", "同じ名前のものがあります")
        }
        FsError::TooLarge => {
            AppError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "大きすぎます")
        }
        FsError::NotImplemented => AppError::new(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported",
            "この環境では上書きしない移動ができないので、動かしません",
        ),
        FsError::InsufficientStorage => AppError::new(
            StatusCode::INSUFFICIENT_STORAGE,
            "insufficient_storage",
            "容量が足りません",
        ),
        _ => AppError::internal("共有フォルダの操作に失敗しました"),
    }
}

async fn listing(fs: &SharedFs, segs: &[String]) -> AppResult<SharedListing> {
    let items = fs.list(segs).await.map_err(map_err)?;
    Ok(SharedListing {
        path: rel(segs),
        entries: items
            .iter()
            .map(|l| entry(&child_path(segs, &l.name), l))
            .collect(),
    })
}

/// 共有フォルダの直下の一覧。
pub(crate) async fn list_root(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
) -> AppResult<Json<SharedListing>> {
    let fs = SharedFs::new(&state, &user.id);
    Ok(Json(listing(&fs, &[]).await?))
}

/// `GET /api/shared/{パス}` のクエリ。
#[derive(serde::Deserialize)]
pub(crate) struct GetQuery {
    /// あれば、中身の代わりに、PDF の 1 ページ目のサムネイル（WebP）。PDF でない・作れないなら 404。
    thumb: Option<String>,
}

/// PDF のサムネイルを同時に作る数（一覧を開いた直後に、まとめて作らないように）。
static PDF_THUMB_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// フォルダなら一覧、ファイルなら中身（`?thumb=1` なら、PDF のサムネイル）。
pub(crate) async fn get(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Path(path): Path<String>,
    Query(query): Query<GetQuery>,
    req: Request,
) -> AppResult<Response> {
    let fs = SharedFs::new(&state, &user.id);
    let segs = segments(&path);
    let found = fs.stat(&segs).await.map_err(map_err)?;
    if found.meta.dir {
        return Ok(Json(listing(&fs, &segs).await?).into_response());
    }
    let target = fs.read_target(&segs).await.map_err(map_err)?;
    if query.thumb.is_some() {
        return pdf_thumb(
            &state,
            target.path,
            found.meta.modified_ms(),
            found.meta.len,
            req,
        )
        .await;
    }
    let (mime, disposition) = match &target.mime {
        Some(m) => (m.clone(), files::content_disposition(m, &found.name)),
        None => {
            let m = "application/octet-stream";
            (m.to_owned(), files::content_disposition(m, &found.name))
        }
    };
    files::serve(target.path, &mime, disposition, req).await
}

/// PDF の 1 ページ目のサムネイル。置き場（`thumbs/`）に無ければ作る（ファイルが変わると置き場の名前も変わる）。
async fn pdf_thumb(
    state: &SharedState,
    real: std::path::PathBuf,
    modified_ms: i64,
    size: u64,
    req: Request,
) -> AppResult<Response> {
    let dir = state.config.thumbs_dir();
    let cache = pdf_thumb::cache_path(&dir, &real, modified_ms, size);
    if !tokio::fs::try_exists(&cache).await? {
        let _slot = PDF_THUMB_SLOTS
            .acquire()
            .await
            .map_err(AppError::internal)?;
        // 待っている間に、同じファイルの分を他の要求が作っていることがある
        if !tokio::fs::try_exists(&cache).await? {
            let scratch = state.config.tmp_dir();
            let (src, dest) = (real.clone(), cache.clone());
            let made = tokio::task::spawn_blocking(move || {
                if !pdf_thumb::is_pdf(&src) {
                    return Err("PDF ではありません".to_owned());
                }
                pdf_thumb::render(&src, &dest, &scratch)?;
                pdf_thumb::remove_stale(&dir, &src, &dest);
                Ok(())
            })
            .await
            .map_err(AppError::internal)?;
            if let Err(err) = made {
                tracing::debug!("PDF のサムネイルを作れませんでした: {err}");
                return Err(AppError::not_found("サムネイルを作れません"));
            }
        }
    }
    let mut res =
        files::serve(cache, "image/webp", HeaderValue::from_static("inline"), req).await?;
    // URL はファイルで決まる（中身では決まらない）ので、毎回確認させる（変わっていなければ 304）
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    Ok(res)
}

/// 本文を、そのパスのファイルにする（作成・上書き）。一時ファイルに書いてから差し替える。
pub(crate) async fn put(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Path(path): Path<String>,
    body: Body,
) -> AppResult<Json<SharedEntry>> {
    let fs = SharedFs::new(&state, &user.id);
    let segs = segments(&path);
    refuse_root(&state, &segs, false)?;
    let options = OpenOptions {
        write: true,
        create: true,
        truncate: true,
        ..Default::default()
    };
    let mut file: Box<dyn DavFile> = fs.write_file(&segs, options).await.map_err(|e| match e {
        // 作成の場合、親のフォルダが無いときだけ NotFound になる
        FsError::NotFound => AppError::new(
            StatusCode::CONFLICT,
            "parent_missing",
            "親のフォルダがありません",
        ),
        other => map_err(other),
    })?;
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk
            .map_err(|_| AppError::bad_request_with("invalid_body", "本文を読めませんでした"))?;
        file.write_bytes(chunk).await.map_err(map_err)?;
    }
    // ここで名前が差し替わる（途中で切れたら一時ファイルは消える）
    file.flush().await.map_err(map_err)?;
    drop(file);
    let found = fs.stat(&segs).await.map_err(map_err)?;
    Ok(Json(entry(&rel(&segs), &found)))
}

/// 削除。フォルダは中身ごと消す。
pub(crate) async fn delete(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Path(path): Path<String>,
) -> AppResult<StatusCode> {
    let fs = SharedFs::new(&state, &user.id);
    fs.remove(&segments(&path), true).await.map_err(map_err)?;
    Ok(StatusCode::NO_CONTENT)
}

/// フォルダの作成・移動・コピー。結果の項目を返す。
pub(crate) async fn ops(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Json(op): Json<SharedOp>,
) -> AppResult<Json<SharedEntry>> {
    let fs = SharedFs::new(&state, &user.id);
    let to = match op {
        SharedOp::Mkdir { path } => {
            let segs = segments(&path);
            refuse_root(&state, &segs, true)?;
            fs.make_dir(&segs).await.map_err(map_err)?;
            segs
        }
        SharedOp::Move {
            from,
            to,
            overwrite,
        } => {
            let to = segments(&to);
            refuse_reserved(&to)?;
            fs.rename(&segments(&from), &to, overwrite.unwrap_or(false))
                .await
                .map_err(map_err)?;
            to
        }
        SharedOp::Copy {
            from,
            to,
            overwrite,
        } => {
            let to = segments(&to);
            refuse_reserved(&to)?;
            fs.copy(&segments(&from), &to, overwrite.unwrap_or(false))
                .await
                .map_err(map_err)?;
            to
        }
    };
    let found = fs.stat(&to).await.map_err(map_err)?;
    Ok(Json(entry(&rel(&to), &found)))
}

/// ルート直下に新しく作るものを、理由つきで断る（WebDAV は理由を返せないので、REST だけがこれを使う）。
fn refuse_root(state: &SharedState, segs: &[String], is_dir: bool) -> AppResult<()> {
    let exists = std::fs::symlink_metadata(state.config.shared_dir().join(segs.join("/"))).is_ok();
    match crate::webdav::names::root_creation_refusal(segs, is_dir, exists) {
        Some(reason) => Err(AppError::forbidden(reason)),
        None => Ok(()),
    }
}

/// 移動・コピーの先が予約名なら、理由つきで断る。
fn refuse_reserved(to: &[String]) -> AppResult<()> {
    match to {
        [name] if crate::webdav::names::reserved_root(name) => {
            Err(AppError::forbidden(crate::webdav::names::RESERVED_REASON))
        }
        _ => Ok(()),
    }
}

/// 大きさ（ルート）。仮想の `attachments/` は、DB の添付を 1 回だけ数える。
pub(crate) async fn size_root(
    State(state): State<SharedState>,
    CurrentUser(_user): CurrentUser<User>,
) -> AppResult<Json<SharedSize>> {
    Ok(Json(size_of(&state, &[]).await?))
}

/// フォルダ・ファイル・添付の大きさ。
pub(crate) async fn size(
    State(state): State<SharedState>,
    CurrentUser(_user): CurrentUser<User>,
    Path(path): Path<String>,
) -> AppResult<Json<SharedSize>> {
    Ok(Json(size_of(&state, &segments(&path)).await?))
}

/// 大きさの集計。ルート・添付・実際のファイルとフォルダを区別する（リンクは辿らない）。
async fn size_of(state: &SharedState, segs: &[String]) -> AppResult<SharedSize> {
    use crate::webdav::usage::{Usage, usage};
    match segs.first().map(String::as_str) {
        // ルート: 実際のフォルダ（attachments は除く）＋ 仮想の attachments（1 フォルダ・DB の添付）
        None => {
            let shared_dir = state.config.shared_dir();
            let skip: &[&str] = if state.config.shared_read_only {
                &[ATTACHMENTS_DIR, crate::trash::NAMESPACE]
            } else {
                &[ATTACHMENTS_DIR]
            };
            let real = tokio::task::spawn_blocking(move || usage(&shared_dir, skip))
                .await
                .map_err(AppError::internal)?
                .map_err(|_| map_err(FsError::GeneralFailure))?;
            let mut total = real;
            total.add(attachments_usage(state).await?);
            total.dirs += 1; // 仮想の attachments
            Ok(to_size(total))
        }
        Some(ATTACHMENTS_DIR) if segs.len() == 1 => {
            let mut total = attachments_usage(state).await?;
            total.dirs = 0; // 要求先（attachments）自身は含めない
            Ok(to_size(total))
        }
        Some(ATTACHMENTS_DIR) => {
            // attachments/<名前> は 1 ファイル（添付）
            if segs.len() != 2 {
                return Err(AppError::not_found("見つかりません"));
            }
            let item = crate::store::files::attachment_items(&state.pool)
                .await?
                .into_iter()
                .find(|i| i.name.to_lowercase() == segs[1].to_lowercase())
                .ok_or_else(|| AppError::not_found("見つかりません"))?;
            Ok(to_size(Usage {
                size: item.size,
                files: 1,
                dirs: 0,
            }))
        }
        // 仮想のゴミ箱（使えるとき）: 完了した中身だけを、一つずつ一度だけ数える
        Some(first)
            if first.eq_ignore_ascii_case(crate::trash::NAMESPACE)
                && crate::trash::namespace_active(state).await =>
        {
            Ok(to_size(crate::trash::size_of(state, &segs[1..]).await?))
        }
        Some(_) => {
            let fs = SharedFs::new(state, "");
            let p = fs.real_path(segs, false).map_err(map_err)?;
            let u = tokio::task::spawn_blocking(move || usage(&p, &[]))
                .await
                .map_err(AppError::internal)?
                .map_err(|_| AppError::not_found("見つかりません"))?;
            Ok(to_size(u))
        }
    }
}

/// 添付の合計（件数はファイル数。フォルダの数は 0。呼び出し側で足す）。
async fn attachments_usage(state: &SharedState) -> AppResult<crate::webdav::usage::Usage> {
    let items = crate::store::files::attachment_items(&state.pool).await?;
    Ok(crate::webdav::usage::Usage {
        size: items.iter().map(|i| i.size).sum(),
        files: items.len() as u64,
        dirs: 0,
    })
}

fn to_size(u: crate::webdav::usage::Usage) -> SharedSize {
    SharedSize {
        size: u.size,
        files: u.files,
        dirs: u.dirs,
    }
}
