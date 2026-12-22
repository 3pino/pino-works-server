//! アップロードされたファイルの保存・削除。
//!
//! 保存先は `<data_dir>/files/<id>`（本体）と `<data_dir>/files/<id>.thumb`（サムネイル）。
//! アップロード中は `<data_dir>/tmp/` に書き、終わったら移す。

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::Config;
use crate::db;
use crate::image_proc::{self, Kind};
use crate::pdf_thumb;
use crate::state::SharedState;
use crate::store::files as file_store;

/// 投稿されないまま、この時間が過ぎたファイルは消す。
pub const ORPHAN_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// 投稿されていないファイルを探す間隔。
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60 * 60);

pub fn file_path(config: &Config, id: &str) -> PathBuf {
    config.files_dir().join(id)
}

/// Resolve a public attachment's bytes without changing its HTTP name or ID.
pub async fn read_path(state: &SharedState, id: &str) -> crate::error::AppResult<PathBuf> {
    Ok(mapped_body(state, id)
        .await?
        .unwrap_or_else(|| file_path(&state.config, id)))
}

pub(crate) async fn mapped_body(
    state: &SharedState,
    id: &str,
) -> crate::error::AppResult<Option<PathBuf>> {
    if !state.config.shared_read_only {
        return Ok(None);
    }
    let (storage_path, editing): (Option<String>, bool) = sqlx::query_as(
        "SELECT path, EXISTS(SELECT 1 FROM attachment_change j WHERE j.file_id = files.id)
         FROM files WHERE id = ?",
    )
    .bind(id)
    .fetch_one(&state.pool)
    .await?;
    if editing {
        return Err(crate::shared_storage::unavailable());
    }
    let Some(relative) = storage_path else {
        // Unpublished uploads stay in the original private directory.
        return Ok(None);
    };
    crate::shared_storage::require_ready(&state.config).await?;
    let name = relative
        .strip_prefix("attachments/")
        .filter(|name| crate::webdav::names::valid_name(name))
        .ok_or_else(|| crate::error::AppError::internal("Invalid attachment path in database"))?;
    let dir = state.config.shared_dir().join("attachments");
    let path = dir.join(name);
    if !tokio::fs::symlink_metadata(&dir)
        .await
        .is_ok_and(|m| m.is_dir())
        || !tokio::fs::symlink_metadata(&path)
            .await
            .is_ok_and(|m| m.is_file())
    {
        return Err(crate::shared_storage::unavailable());
    }
    Ok(Some(path))
}

pub fn thumb_path(config: &Config, id: &str) -> PathBuf {
    config.files_dir().join(format!("{id}.thumb"))
}

/// 保存したファイルの情報。
#[derive(Debug)]
pub struct Stored {
    pub file_name: String,
    pub mime: String,
    pub size: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub has_thumb: bool,
}

/// 一時ファイルを、種類に応じて変換して保存する。`tmp` はなくなる。
///
/// 時間がかかるので `spawn_blocking` の中で呼ぶこと。
pub fn store_upload(
    tmp: &Path,
    dest: &Path,
    thumb: &Path,
    file_name: String,
    mime: String,
    max_edge: u32,
) -> std::io::Result<Stored> {
    let kind = image_proc::detect(tmp);
    if let Kind::Still(format) = kind {
        match convert_still(tmp, dest, thumb, format, max_edge) {
            Ok((size, width, height)) => {
                std::fs::remove_file(tmp)?;
                return Ok(Stored {
                    file_name: webp_file_name(&file_name),
                    mime: "image/webp".into(),
                    size,
                    width: Some(width),
                    height: Some(height),
                    has_thumb: true,
                });
            }
            Err(err) => {
                // 壊れた画像などは、変換せずにふつうのファイルとして保存する
                tracing::warn!(file_name = %file_name, "画像を変換できなかったので、そのまま保存します: {err}");
                let _ = std::fs::remove_file(dest);
                let _ = std::fs::remove_file(thumb);
            }
        }
    }

    std::fs::rename(tmp, dest)?;
    let size = std::fs::metadata(dest)?.len();

    match kind {
        Kind::Animated(format) => {
            // 本体はそのまま。サムネイルは最初のフレームから作る（作れなくても保存は続ける）
            let preview = image_proc::decode(dest, format)
                .map_err(|e| e.to_string())
                .and_then(|image| {
                    let encoded = image_proc::thumbnail(&image)?;
                    std::fs::write(thumb, &encoded.data).map_err(|e| e.to_string())?;
                    Ok((image.width(), image.height()))
                });
            let (size_wh, has_thumb) = match preview {
                Ok(wh) => (Some(wh), true),
                Err(err) => {
                    tracing::warn!(file_name = %file_name, "アニメーション画像のサムネイルを作れませんでした: {err}");
                    (None, false)
                }
            };
            Ok(Stored {
                file_name,
                mime: format.to_mime_type().into(),
                size,
                width: size_wh.map(|(w, _)| w),
                height: size_wh.map(|(_, h)| h),
                has_thumb,
            })
        }
        _ => {
            // PDF は、1 ページ目のサムネイルを作る（中身で決める。作れなくても保存は続ける）
            let has_thumb = pdf_thumb::is_pdf(dest)
                && {
                    let scratch = thumb.parent().unwrap_or(Path::new("."));
                    match pdf_thumb::render(dest, thumb, scratch) {
                        Ok(()) => true,
                        Err(err) => {
                            tracing::warn!(file_name = %file_name, "PDF のサムネイルを作れませんでした: {err}");
                            false
                        }
                    }
                };
            Ok(Stored {
                file_name,
                mime,
                size,
                width: None,
                height: None,
                has_thumb,
            })
        }
    }
}

/// 静止画を WebP にして保存し、（サイズ, 幅, 高さ）を返す。
fn convert_still(
    tmp: &Path,
    dest: &Path,
    thumb: &Path,
    format: image::ImageFormat,
    max_edge: u32,
) -> Result<(u64, u32, u32), String> {
    let image = image_proc::decode(tmp, format).map_err(|e| e.to_string())?;
    let full = image_proc::convert(&image, max_edge)?;
    let small = image_proc::thumbnail(&image)?;
    std::fs::write(dest, &full.data).map_err(|e| e.to_string())?;
    std::fs::write(thumb, &small.data).map_err(|e| e.to_string())?;
    Ok((full.data.len() as u64, full.width, full.height))
}

/// 変換後のファイル名（拡張子を `.webp` にする）。
fn webp_file_name(name: &str) -> String {
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("image");
    format!("{stem}.webp")
}

/// クライアントから送られたファイル名を、保存・表示しても安全な形にする。
pub fn sanitize_file_name(name: Option<&str>) -> String {
    let name = name.unwrap_or_default();
    // パスの区切りより後ろだけを使う
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base.chars().filter(|c| !c.is_control()).collect();
    crate::attachment_names::portable(&cleaned)
}

/// 保存したファイル（本体とサムネイル）を消す。なければ何もしない。
pub async fn remove_stored(config: &Config, ids: &[String]) {
    for id in ids {
        for path in [file_path(config, id), thumb_path(config, id)] {
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    tracing::warn!("ファイルを消せませんでした（{}）: {err}", path.display())
                }
            }
        }
    }
}

/// 投稿されていない古いファイルを消す。
pub async fn cleanup_orphans(state: &SharedState) -> Result<usize, sqlx::Error> {
    let before = db::now_ms() - ORPHAN_TTL.as_millis() as i64;
    // 書き込みは、他の書き込みと同じく write_lock の中で行う（起動直後の投稿と競わせない）
    let ids = {
        let _guard = state.write_lock().await;
        file_store::delete_orphans(&state.pool, before).await?
    };
    remove_stored(&state.config, &ids).await;
    Ok(ids.len())
}

/// 共有フォルダの PDF のサムネイルの置き場で、これより古いものは捨てる（要るものは、次に頼まれたとき作り直す）。
const THUMB_CACHE_TTL: Duration = Duration::from_secs(180 * 24 * 60 * 60);

/// サムネイルの無い PDF の添付（このサムネイルを作る前にアップロードされたもの）に、サムネイルを作る。作った数を返す。
///
/// 新しい PDF はアップロードのときに作る。これは、起動のあとに 1 回、順に（1 件ずつ）行う。
pub async fn backfill_pdf_thumbs(state: &SharedState) -> Result<usize, sqlx::Error> {
    let mut made = 0;
    for row in file_store::pdf_without_thumb(&state.pool).await? {
        let src = file_path(&state.config, &row.id);
        let scratch = state.config.tmp_dir();
        let part = scratch.join(format!("{}.backfill.webp", row.id));
        let ok = {
            let (src, part, scratch) = (src.clone(), part.clone(), scratch.clone());
            tokio::task::spawn_blocking(move || {
                pdf_thumb::is_pdf(&src) && pdf_thumb::render(&src, &part, &scratch).is_ok()
            })
            .await
            .unwrap_or(false)
        };
        if !ok {
            let _ = tokio::fs::remove_file(&part).await;
            continue;
        }
        // 置き換え・削除と競わないよう、確認してから置くのは write_lock の中で行う
        let _guard = state.write_lock().await;
        let unchanged = file_store::get(&state.pool, &row.id)
            .await?
            .is_some_and(|c| c.deleted_at.is_none() && !c.has_thumb && c.size == row.size);
        if unchanged
            && tokio::fs::rename(&part, thumb_path(&state.config, &row.id))
                .await
                .is_ok()
        {
            file_store::set_has_thumb(&mut *state.pool.acquire().await?, &row.id).await?;
            made += 1;
        } else {
            let _ = tokio::fs::remove_file(&part).await;
        }
    }
    Ok(made)
}

/// `backfill_pdf_thumbs` を、起動のあとに 1 回行うタスクを起こす。
pub fn spawn_pdf_thumb_backfill(state: SharedState) {
    tokio::spawn(async move {
        match backfill_pdf_thumbs(&state).await {
            Ok(0) => {}
            Ok(n) => tracing::info!("PDF のサムネイルを {n} 件作りました"),
            Err(err) => tracing::error!("PDF のサムネイルの作成に失敗しました: {err}"),
        }
    });
}

/// `cleanup_orphans` を定期的に実行するタスクを起こす。
pub fn spawn_cleanup_task(state: SharedState) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CLEANUP_INTERVAL);
        loop {
            interval.tick().await;
            match cleanup_orphans(&state).await {
                Ok(0) => {}
                Ok(n) => tracing::info!("投稿されなかったファイルを {n} 件削除しました"),
                Err(err) => tracing::error!("投稿されなかったファイルの削除に失敗しました: {err}"),
            }
            let dir = state.config.thumbs_dir();
            let _ =
                tokio::task::spawn_blocking(move || pdf_thumb::sweep(&dir, THUMB_CACHE_TTL)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_file_names() {
        assert_eq!(sanitize_file_name(Some("../../etc/passwd")), "passwd");
        assert_eq!(
            sanitize_file_name(Some("C:\\Users\\a\\写真.jpg")),
            "写真.jpg"
        );
        assert_eq!(sanitize_file_name(Some("a\nb.txt")), "ab.txt");
        assert_eq!(sanitize_file_name(Some("..")), "file");
        assert_eq!(sanitize_file_name(None), "file");
    }

    #[test]
    fn renames_to_webp() {
        assert_eq!(webp_file_name("IMG_0001.JPG"), "IMG_0001.webp");
        assert_eq!(webp_file_name("noext"), "noext.webp");
    }
}
