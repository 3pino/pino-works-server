//! アップロードされたファイルの保存・削除。
//!
//! 保存先は `<data_dir>/files/<id>`（本体）と `<data_dir>/files/<id>.thumb`（サムネイル）。
//! アップロード中は `<data_dir>/tmp/` に書き、終わったら移す。

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::config::Config;
use crate::db;
use crate::image_proc::{self, Kind};
use crate::pdf_thumb;
use crate::state::SharedState;
use crate::store::files as file_store;
use crate::thumb_cache;

/// 投稿されないまま、この時間が過ぎたファイルは消す。
pub const ORPHAN_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60 * 60);

pub fn file_path(config: &Config, id: &str) -> PathBuf {
    config.files_dir().join(id)
}

/// 中身の版。同じ URL の中身が替わったことを見分ける。中身を読むと大きなファイルで遅いので、ファイルの
/// 情報から作る。上書きは新しいファイルへの差し替えなので、大きさと時刻が同じでもファイルの番号が
/// 変わる。名前の変更では変わらない。
pub(crate) fn content_version(meta: &std::fs::Metadata) -> String {
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos());
    #[cfg(unix)]
    let file = std::os::unix::fs::MetadataExt::ino(meta);
    #[cfg(not(unix))]
    let file = 0;
    format!("{:x}-{modified:x}-{file:x}", meta.len())
}

/// `path` のファイルの版。ファイルが無ければ None。
pub(crate) fn version_at(path: &Path) -> Option<String> {
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|meta| meta.is_file())
        .map(|meta| content_version(&meta))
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
    // The attachment which a pending edit replaces counts too: its name may hold the other's content
    let (storage_path, editing): (Option<String>, bool) = sqlx::query_as(
        "SELECT path, EXISTS(SELECT 1 FROM attachment_change j
             WHERE j.file_id = files.id OR json_extract(j.plan, '$.replaced.id') = files.id)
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
    let dir = state.config.attachments_dir();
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
            // サムネイルは作れなくても、保存は続ける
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
            // サムネイルは作れなくても、保存は続ける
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

fn webp_file_name(name: &str) -> String {
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("image");
    format!("{stem}.webp")
}

pub fn sanitize_file_name(name: Option<&str>) -> String {
    let name = name.unwrap_or_default();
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
                    tracing::warn!("ファイルを削除できませんでした（{}）: {err}", path.display())
                }
            }
        }
    }
}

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

/// A thumbnail of a shared file older than this is removed; it is made again when asked.
const THUMB_CACHE_TTL: Duration = Duration::from_secs(180 * 24 * 60 * 60);

/// Removes the thumbnails of the share which are not needed: old ones, and those of files gone or changed.
async fn sweep_thumbs(state: &SharedState) {
    let config = state.config.clone();
    let swept = tokio::task::spawn_blocking(move || {
        let dir = config.thumbs_dir();
        pdf_thumb::sweep(&dir, THUMB_CACHE_TTL);
        // An unmounted share would look as if every file were gone
        if config.storage().check() {
            // Every folder whose files get a thumbnail here: the share's three, and the uploads
            let share = config.share_root();
            let roots = [
                config.shared_dir(),
                config.attachments_dir(),
                share.join(crate::trash::NAMESPACE),
                config.files_dir(),
            ];
            thumb_cache::remove_orphans(&dir, &roots);
        }
    })
    .await;
    if let Err(err) = swept {
        tracing::warn!("Could not sweep the thumbnails: {err}");
    }
}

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
            sweep_thumbs(&state).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unmounted share would look as if every file were gone
    #[tokio::test]
    async fn the_sweep_keeps_the_copies_while_the_share_is_not_there() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::config::Config {
            data_dir: dir.path().to_owned(),
            dev: true,
            image_max_edge: image_proc::DEFAULT_MAX_EDGE,
            shared_storage: None,
            smb_group: None,
        };
        let (_, state) = crate::build(config, None).await.unwrap();
        let marker = state
            .config
            .storage()
            .dir()
            .join(crate::shared_storage::MARKER);
        let id = std::fs::read(&marker).unwrap();
        // before the first sweep of the cleanup task runs: nothing is awaited since `build`
        std::fs::remove_file(&marker).unwrap();
        // a copy of no file
        let copy = state.config.thumbs_dir().join("0123-1-1-1.webp");
        std::fs::write(&copy, b"copy").unwrap();
        sweep_thumbs(&state).await;
        assert!(copy.exists());
        std::fs::write(&marker, id).unwrap();
        sweep_thumbs(&state).await;
        assert!(!copy.exists());
        state.pool.close().await;
    }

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
