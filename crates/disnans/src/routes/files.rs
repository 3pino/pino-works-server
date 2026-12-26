//! `/api/files`（アップロードと配信）。

use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use disnans_shared::Attachment;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use tokio::io::AsyncWriteExt;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::attachments::{self, Naming};
use crate::db;
use crate::error::{AppError, AppResult};
use crate::files;
use crate::state::SharedState;
use crate::store::files::{self as file_store, FileRow};
use disnans_shared::User;
use server_kit::auth::CurrentUser;

#[derive(serde::Deserialize)]
pub(crate) struct UploadQuery {
    /// The client's ID for this upload, the same every time it sends the same file again
    client_id: Option<String>,
}

/// アップロード（multipart、フィールド名 `file`）。ディスクにストリーミングで書いてから変換する。
pub(crate) async fn upload(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Query(query): Query<UploadQuery>,
    mut multipart: Multipart,
) -> AppResult<Json<Attachment>> {
    let upload_id = query.client_id.filter(|id| !id.is_empty());
    while let Some(mut field) = multipart.next_field().await.map_err(bad_multipart)? {
        if field.name() != Some("file") {
            continue;
        }
        let file_name = files::sanitize_file_name(field.file_name());
        // 送信側が種類を付けなかった（octet-stream など）ときは、ファイル名の拡張子で決める（AVIF などを画像として扱えるように）
        let mime = field
            .content_type()
            .filter(|m| {
                m.parse::<mime::Mime>().is_ok()
                    && !m.eq_ignore_ascii_case("application/octet-stream")
            })
            .map(str::to_owned)
            .unwrap_or_else(|| crate::webdav::fs::guess_mime(&file_name));

        let tmp = state
            .config
            .tmp_dir()
            .join(format!("{}.upload", db::new_ulid()));

        // 一時ファイルに書く。失敗したら消す
        let written = async {
            let mut out = tokio::fs::File::create(&tmp).await?;
            while let Some(chunk) = field.chunk().await.map_err(bad_multipart)? {
                out.write_all(&chunk).await?;
            }
            out.flush().await?;
            AppResult::Ok(())
        }
        .await;
        if let Err(err) = written {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(err);
        }

        // 別名はここで 1 回だけ決める（同じ名前があれば `name (2).ext`…）
        let row = attachments::create_keyed(
            &state,
            &user.id,
            tmp,
            &file_name,
            mime,
            Naming::Unique,
            false,
            upload_id.as_deref(),
        )
        .await?;
        tracing::info!(id = %row.id, mime = %row.mime, size = row.size, "ファイルを保存しました");
        return Ok(Json(row.into()));
    }
    Err(AppError::bad_request_with(
        "missing_file",
        "フィールド `file` がありません",
    ))
}

/// ファイル本体。Range リクエストにも対応する（動画のシークなど）。
pub(crate) async fn get(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    req: Request,
) -> AppResult<Response> {
    let row = find(&state, &id).await?;
    let path = files::read_path(&state, &row.id).await?;
    let disposition = content_disposition(&row.mime, &row.file_name);
    serve(path, &row.mime, disposition, req).await
}

/// 投稿前のアップロードを取り消す（本人のもので、まだどの本文にも投稿されていないもの。それ以外は 403）。
pub(crate) async fn discard(
    State(state): State<SharedState>,
    CurrentUser(user): CurrentUser<User>,
    Path(id): Path<String>,
) -> AppResult<StatusCode> {
    attachments::discard(&state, &user.id, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// サムネイル（WebP）。
pub(crate) async fn thumb(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    req: Request,
) -> AppResult<Response> {
    let row = find(&state, &id).await?;
    if !row.has_thumb {
        return Err(AppError::not_found("サムネイルがありません"));
    }
    if let Some(source) = files::mapped_body(&state, &row.id).await? {
        let path = crate::thumb_cache::cached(
            state.config.thumbs_dir(),
            source,
            crate::thumb_cache::Preview::Attachment,
        )
        .await?;
        let mut res = serve(path, "image/webp", HeaderValue::from_static("inline"), req).await?;
        res.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        return Ok(res);
    }
    let path = files::thumb_path(&state.config, &row.id);
    serve(path, "image/webp", HeaderValue::from_static("inline"), req).await
}

async fn find(state: &SharedState, id: &str) -> AppResult<FileRow> {
    let row = file_store::get(&state.pool, id)
        .await?
        .ok_or_else(|| AppError::not_found("ファイルが見つかりません"))?;
    if row.deleted_at.is_some() {
        return Err(AppError::new(
            StatusCode::GONE,
            "deleted",
            "削除されたファイルです",
        ));
    }
    Ok(row)
}

pub(crate) async fn serve(
    path: std::path::PathBuf,
    mime: &str,
    disposition: HeaderValue,
    req: Request,
) -> AppResult<Response> {
    if !tokio::fs::try_exists(&path).await? {
        return Err(AppError::not_found("ファイルが見つかりません"));
    }
    let mime: mime::Mime = mime.parse().unwrap_or(mime::APPLICATION_OCTET_STREAM);
    let Ok(res) = ServeFile::new_with_mime(path, &mime).oneshot(req).await;
    let mut res = res.map(Body::new);

    let headers = res.headers_mut();
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // ファイルの中身は変わらない（ID ごとに作り直す）ので、長くキャッシュしてよい
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    Ok(res)
}

/// 画像・動画・音声はその場で表示し、それ以外はダウンロードさせる。
///
/// SVG や HTML はスクリプトを含められるので、同じオリジンで開かれないよう必ずダウンロードにする。
pub(crate) fn content_disposition(mime: &str, file_name: &str) -> HeaderValue {
    let inline = (mime.starts_with("image/") && mime != "image/svg+xml")
        || mime.starts_with("video/")
        || mime.starts_with("audio/");
    let kind = if inline { "inline" } else { "attachment" };

    // ASCII 以外のファイル名は RFC 5987 の形式（filename*）で送る
    let ascii: String = file_name
        .chars()
        .map(|c| {
            if (c.is_ascii_graphic() && c != '"' && c != '\\') || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = utf8_percent_encode(file_name, NON_ALPHANUMERIC);
    HeaderValue::from_str(&format!(
        "{kind}; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"
    ))
    .unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

fn bad_multipart(err: axum::extract::multipart::MultipartError) -> AppError {
    tracing::warn!("could not read the upload: {err}");
    AppError::bad_request_with("invalid_upload", "アップロードを受信できませんでした")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_content_disposition() {
        assert_eq!(
            content_disposition("image/webp", "写真.webp"),
            "inline; filename=\"__.webp\"; filename*=UTF-8''%E5%86%99%E7%9C%9F%2Ewebp"
        );
        assert_eq!(
            content_disposition("image/svg+xml", "a.svg"),
            "attachment; filename=\"a.svg\"; filename*=UTF-8''a%2Esvg"
        );
        assert!(
            content_disposition("text/html", "x.html")
                .to_str()
                .unwrap()
                .starts_with("attachment")
        );
    }
}
