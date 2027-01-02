//! `/api/shared`（共有フォルダ）。WebDAV（`/dav`）と同じ中身と同じ規則で、REST から使う。
//!
//! - `GET /api/shared`: 共有フォルダの中身（一覧）。
//! - `GET /api/shared/{パス}`: フォルダなら一覧、ファイルなら中身（Range 可）。
//! - `PUT /api/shared/{パス}`: 本文をファイルにする（作成・上書き）。親のフォルダが無ければ 409。
//! - `DELETE /api/shared/{パス}`: 削除（フォルダは中身ごと）。
//! - `POST /api/shared`: `{op: "mkdir" | "move" | "copy", ...}`。
//!
//! `attachments/` は添付の一覧で、中身は置き換えない（同じ名前があれば 409）。名前の検査・一時ファイルからの
//! 差し替え・変更の通知は `webdav::fs::SharedFs` が行う。

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use dav_server::fs::{DavFile, FsError, OpenOptions};
use disnans_shared::{SharedEntry, SharedKind, SharedOp, SharedSize};
use futures_util::StreamExt;

use super::files;
use crate::error::{AppError, AppResult};
use crate::files::version_at;
use crate::state::SharedState;
use crate::thumb_cache;
use crate::webdav::fs::{Listed, SharedFs, rel};
use crate::webdav::tree::ATTACHMENTS_DIR;
use disnans_shared::User;
use server_kit::auth::CurrentUser;

fn segments(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// [`SharedEntry`] and what this server says beside it. Kept apart from the shared type, so that a server
/// built with an earlier version of the shared crate can add the field on its own. A client that does not know
/// it ignores it.
#[derive(serde::Serialize)]
pub(crate) struct Entry {
    #[serde(flatten)]
    entry: SharedEntry,
    /// For a file: what the `v` of its URL is for the receiver to keep the content without asking again
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

/// `SharedListing` of [`Entry`]
#[derive(serde::Serialize)]
pub(crate) struct Listing {
    path: String,
    entries: Vec<Entry>,
}

pub(super) fn entry(path: &str, l: &Listed) -> Entry {
    let entry = SharedEntry {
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
    };
    Entry {
        entry,
        version: l.body.as_deref().and_then(version_at),
    }
}

fn child_path(parent: &[String], name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{}/{name}", rel(parent))
    }
}

fn map_err(e: FsError) -> AppError {
    match e {
        FsError::NotFound => AppError::not_found("見つかりません"),
        FsError::Forbidden => {
            AppError::forbidden("この場所は変更できません。名前を使用できない場合もあります")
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
            "この環境では移動できません",
        ),
        FsError::InsufficientStorage => AppError::new(
            StatusCode::INSUFFICIENT_STORAGE,
            "insufficient_storage",
            "容量が足りません",
        ),
        _ => AppError::internal("共有フォルダの操作に失敗しました"),
    }
}

/// [`map_err`] for a write to `to`. An attachment which is there is not replaced even with `overwrite`, so say so.
fn write_err(to: &[String], e: FsError) -> AppError {
    match e {
        FsError::Exists if to.first().is_some_and(|first| first == ATTACHMENTS_DIR) => {
            AppError::new(
                StatusCode::CONFLICT,
                "exists",
                "同じ名前の添付があります。添付は上書きできません",
            )
        }
        e => map_err(e),
    }
}

async fn listing(fs: &SharedFs, segs: &[String]) -> AppResult<Listing> {
    let items = fs.list(segs).await.map_err(map_err)?;
    Ok(Listing {
        path: rel(segs),
        entries: items
            .iter()
            .map(|l| entry(&child_path(segs, &l.name), l))
            .collect(),
    })
}

pub(crate) async fn list_root(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
) -> AppResult<Json<Listing>> {
    let fs = SharedFs::new(&state, &user.id);
    Ok(Json(listing(&fs, &[]).await?))
}

#[derive(serde::Deserialize)]
pub(crate) struct GetQuery {
    /// If there, a thumbnail (WebP) instead of the content: of an image, or of the first page of a PDF. 404 when
    /// none can be made.
    thumb: Option<String>,
}

pub(crate) async fn get(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Path(path): Path<String>,
    Query(query): Query<GetQuery>,
    req: Request,
) -> AppResult<Response> {
    let fs = SharedFs::new(&state, &user.id);
    let segs = segments(&path);
    if query.thumb.is_some() {
        // Not through `stat`, which reads the whole folder: a grid asks for many thumbnails of one folder
        let target = fs.read_target(&segs).await.map_err(|e| match e {
            FsError::Forbidden => map_err(FsError::NotFound),
            e => map_err(e),
        })?;
        let source = files::Source::of(&target.path);
        return thumbnail(&state, target.path, source, req).await;
    }
    let found = fs.stat(&segs).await.map_err(map_err)?;
    if found.meta.dir {
        return Ok(Json(listing(&fs, &segs).await?).into_response());
    }
    let target = fs.read_target(&segs).await.map_err(map_err)?;
    // Read before the content
    let source = files::Source::of(&target.path);
    let (mime, disposition) = match &target.mime {
        Some(m) => (m.clone(), files::content_disposition(m, &found.name)),
        None => {
            let m = "application/octet-stream";
            (m.to_owned(), files::content_disposition(m, &found.name))
        }
    };
    files::serve(target.path, &mime, disposition, req, source).await
}

/// 共有の実体からサムネイルを作り、`thumbs/` に再利用できる形で置く。
async fn thumbnail(
    state: &SharedState,
    real: std::path::PathBuf,
    source: files::Source,
    req: Request,
) -> AppResult<Response> {
    let cache = thumb_cache::cached(state.config.thumbs_dir(), real).await?;
    let disposition = HeaderValue::from_static("inline");
    files::serve(cache, "image/webp", disposition, req, source).await
}

pub(crate) async fn put(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Path(path): Path<String>,
    body: Body,
) -> AppResult<Json<Entry>> {
    let fs = SharedFs::new(&state, &user.id);
    let segs = segments(&path);
    refuse_reserved(&segs)?;
    let options = OpenOptions {
        write: true,
        create: true,
        truncate: true,
        ..Default::default()
    };
    let mut chunks = body.into_data_stream();
    let mut file: Box<dyn DavFile> = match fs.write_file(&segs, options).await {
        Ok(file) => file,
        Err(FsError::Exists) => {
            // A sender still in the middle of the body would get a broken connection, not the reason
            while let Some(Ok(_)) = chunks.next().await {}
            return Err(write_err(&segs, FsError::Exists));
        }
        // 作成の場合、親のフォルダが無いときだけ NotFound になる
        Err(FsError::NotFound) => {
            return Err(AppError::new(
                StatusCode::CONFLICT,
                "parent_missing",
                "親のフォルダがありません",
            ));
        }
        Err(e) => return Err(write_err(&segs, e)),
    };
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk
            .map_err(|_| AppError::bad_request_with("invalid_body", "本文を受信できませんでした"))?;
        file.write_bytes(chunk).await.map_err(map_err)?;
    }
    // ここで名前が差し替わる（途中で切れたら一時ファイルは消える）
    file.flush().await.map_err(|e| write_err(&segs, e))?;
    drop(file);
    let found = fs.stat(&segs).await.map_err(map_err)?;
    Ok(Json(entry(&rel(&segs), &found)))
}

pub(crate) async fn delete(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Path(path): Path<String>,
) -> AppResult<StatusCode> {
    let fs = SharedFs::new(&state, &user.id);
    fs.remove(&segments(&path), true).await.map_err(map_err)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn ops(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Json(op): Json<SharedOp>,
) -> AppResult<Json<Entry>> {
    let fs = SharedFs::new(&state, &user.id);
    let to = match op {
        SharedOp::Mkdir { path } => {
            let segs = segments(&path);
            refuse_reserved(&segs)?;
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
                .map_err(|e| write_err(&to, e))?;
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
                .map_err(|e| write_err(&to, e))?;
            to
        }
    };
    let found = fs.stat(&to).await.map_err(map_err)?;
    Ok(Json(entry(&rel(&to), &found)))
}

/// 作る・動かす先がルート直下の予約名なら、理由つきで断る（WebDAV は理由を返せないので、REST だけがこれを使う）。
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

pub(crate) async fn size(
    State(state): State<SharedState>,
    CurrentUser(_user): CurrentUser<User>,
    Path(path): Path<String>,
) -> AppResult<Json<SharedSize>> {
    Ok(Json(size_of(&state, &segments(&path)).await?))
}

async fn size_of(state: &SharedState, segs: &[String]) -> AppResult<SharedSize> {
    use crate::webdav::usage::{Usage, usage};
    match segs.first().map(String::as_str) {
        // ルート: 実際のフォルダ（attachments は除く）＋ 仮想の attachments（1 フォルダ・DB の添付）
        None => {
            let shared_dir = state.config.shared_dir();
            let real = tokio::task::spawn_blocking(move || {
                usage(&shared_dir, &[ATTACHMENTS_DIR, crate::trash::NAMESPACE])
            })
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
        // 仮想のゴミ箱: 完了した中身だけを、一つずつ一度だけ数える
        Some(first) if first.eq_ignore_ascii_case(crate::trash::NAMESPACE) => {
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
