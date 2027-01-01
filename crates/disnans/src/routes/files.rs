//! `/api/files`（アップロードと配信）。

use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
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
    let source = Source::of(&path);
    serve(path, &row.mime, disposition, req, source).await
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

pub(crate) async fn thumb(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    req: Request,
) -> AppResult<Response> {
    let row = find(&state, &id).await?;
    if !row.has_thumb {
        return Err(AppError::not_found("サムネイルがありません"));
    }
    let mapped = files::mapped_body(&state, &row.id).await?;
    // サムネイルより先に読む。作る間に上書きされても、返すものが版より古くなることはない
    let source = match &mapped {
        Some(body) => Source::of(body),
        None => Source::of(&files::file_path(&state.config, &row.id)),
    };
    let path = match mapped {
        Some(source) => {
            crate::thumb_cache::cached(
                state.config.thumbs_dir(),
                source,
                crate::thumb_cache::Preview::Attachment,
            )
            .await?
        }
        None => files::thumb_path(&state.config, &row.id),
    };
    let disposition = HeaderValue::from_static("inline");
    serve(path, "image/webp", disposition, req, source).await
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

/// The content an answer is made from, and its version as read before the content was
pub(crate) struct Source {
    path: std::path::PathBuf,
    version: Option<String>,
}

impl Source {
    pub(crate) fn of(path: &std::path::Path) -> Self {
        Self {
            path: path.to_owned(),
            version: files::version_at(path),
        }
    }
}

/// ファイルを配信する（GET・HEAD）。添付も共有フォルダのファイルも、中身は上書きされる。URL の `v` が
/// 今の中身の版なら、その URL の中身は変わらないので、確認なしで使わせる。それ以外は、
/// 保存させたうえで毎回確認させ、変わっていなければ本体の無い 304 を返す。
///
/// `source` は返すものの元の中身（サムネイルなら、作る元のファイル）。
pub(crate) async fn serve(
    path: std::path::PathBuf,
    mime: &str,
    disposition: HeaderValue,
    mut req: Request,
    source: Source,
) -> AppResult<Response> {
    let named = source.version.as_deref().is_some_and(|version| {
        req.uri().query().is_some_and(|query| {
            query
                .split('&')
                .filter_map(|pair| pair.strip_prefix("v="))
                .any(|v| v == version)
        })
    });
    let meta = match tokio::fs::metadata(&path).await {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(AppError::not_found("ファイルが見つかりません"));
        }
        Err(err) => return Err(err.into()),
    };
    // 中身より先に読む。あとで上書きされても、返す中身がタグより古くなることはない
    let tag = format!("\"{}\"", files::content_version(&meta));
    let asked = req.headers_mut();
    let unchanged = asked
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|value| value == "*" || value.strip_prefix("W/").unwrap_or(value) == tag);
    // ServeFile は日時を秒の単位で比べるので、同じ秒のうちの上書きを見落とす
    asked.remove(header::IF_MODIFIED_SINCE);
    // 前の中身の一部に、今の中身の続きをつなげさせない
    if asked
        .get(header::IF_RANGE)
        .is_some_and(|value| value != tag.as_str())
    {
        asked.remove(header::RANGE);
    }
    let mut res = if unchanged {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let mime: mime::Mime = mime.parse().unwrap_or(mime::APPLICATION_OCTET_STREAM);
        let Ok(res) = ServeFile::new_with_mime(path, &mime).oneshot(req).await;
        res.map(Body::new)
    };

    // 範囲の指定の誤りなどの失敗は、持たせない。版を読んでから中身を開くまでに上書きされたときも、
    // 返すのはその版の中身ではない。開いたあとの今、もう一度読んで比べる
    let keep = named
        && (res.status().is_success() || res.status() == StatusCode::NOT_MODIFIED)
        && files::version_at(&source.path) == source.version;
    let headers = res.headers_mut();
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if keep {
            "private, max-age=31536000, immutable"
        } else {
            "private, no-cache"
        }),
    );
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(&tag).map_err(AppError::internal)?,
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

    async fn kept(path: &std::path::Path, source: Source) -> bool {
        let uri = format!("/a?v={}", source.version.as_deref().unwrap());
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let disposition = HeaderValue::from_static("inline");
        let res = serve(path.to_owned(), "text/plain", disposition, req, source)
            .await
            .unwrap();
        let cache = res.headers()[header::CACHE_CONTROL].to_str().unwrap();
        cache.contains("immutable")
    }

    #[tokio::test]
    async fn an_answer_is_not_kept_when_the_content_changed_after_its_version_was_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "old").unwrap();
        let before = Source::of(&path);
        assert!(kept(&path, Source::of(&path)).await);

        // Overwritten as the server does it, by putting a new file in its place
        let next = dir.path().join("next");
        std::fs::write(&next, "newer").unwrap();
        std::fs::rename(&next, &path).unwrap();
        assert!(!kept(&path, before).await);
    }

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
