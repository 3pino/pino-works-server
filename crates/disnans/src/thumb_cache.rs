//! On-demand thumbnails of shared files. The cache is private, not part of the share.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use crate::error::{AppError, AppResult};
use crate::files::content_version;
use crate::image_proc::{self, Kind};
use crate::{noreplace, pdf_thumb};

static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
// For one path, publish the new thumbnail and remove older versions in order.
static PATH_LOCKS: [tokio::sync::Mutex<()>; 16] = [const { tokio::sync::Mutex::const_new(()) }; 16];

#[derive(Clone, Copy)]
pub(crate) enum Preview {
    Pdf,
    Attachment,
}

pub(crate) async fn cached(dir: PathBuf, source: PathBuf, preview: Preview) -> AppResult<PathBuf> {
    let mut hash = DefaultHasher::new();
    source.hash(&mut hash);
    let _path = PATH_LOCKS[hash.finish() as usize % PATH_LOCKS.len()]
        .lock()
        .await;
    let before = tokio::fs::symlink_metadata(&source).await?;
    if !before.is_file() {
        return Err(not_found());
    }
    let version = content_version(&before);
    let cache = pdf_thumb::cache_path(&dir, &source, &version);
    if tokio::fs::symlink_metadata(&cache)
        .await
        .is_ok_and(|meta| meta.is_file())
    {
        return Ok(cache);
    }
    let _slot = SLOTS.acquire().await.map_err(AppError::internal)?;
    tokio::task::spawn_blocking(move || {
        // Cancellation of the HTTP request does not cancel the blocking work.
        let _guards = (_path, _slot);
        generate(&dir, &source, &cache, preview, &version).map(|()| cache)
    })
    .await
    .map_err(AppError::internal)?
    .map_err(|err| {
        tracing::debug!("Could not generate a shared thumbnail: {err}");
        not_found()
    })
}

fn not_found() -> AppError {
    AppError::not_found("サムネイルがありません")
}

fn generate(
    dir: &Path,
    source: &Path,
    cache: &Path,
    preview: Preview,
    version: &str,
) -> Result<(), String> {
    let check = || {
        let meta = std::fs::symlink_metadata(source).map_err(|err| err.to_string())?;
        if meta.is_file() && content_version(&meta) == version {
            Ok(())
        } else {
            Err("Source changed while generating a thumbnail".to_owned())
        }
    };
    check()?;
    if std::fs::symlink_metadata(cache).is_ok_and(|meta| meta.is_file()) {
        return Ok(());
    }
    let tmp = dir.join(format!(".disnans-thumb-{}.webp", crate::db::new_id()));
    let result = (|| {
        if pdf_thumb::is_pdf(source) {
            pdf_thumb::render(source, &tmp, dir)?;
        } else if matches!(preview, Preview::Attachment)
            && let Kind::Still(format) | Kind::Animated(format) = image_proc::detect(source)
        {
            let image = image_proc::decode(source, format).map_err(|err| err.to_string())?;
            let thumb = image_proc::thumbnail(&image)?;
            std::fs::write(&tmp, thumb.data).map_err(|err| err.to_string())?;
        } else {
            return Err("No preview for this type of file".to_owned());
        }
        check()?;
        match noreplace::rename_no_replace(&tmp, cache) {
            Ok(()) => {
                pdf_thumb::remove_stale(dir, source, cache);
                Ok(())
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::AlreadyExists
                    && std::fs::symlink_metadata(cache).is_ok_and(|meta| meta.is_file()) =>
            {
                Ok(())
            }
            Err(err) => Err(err.to_string()),
        }
    })();
    let _ = std::fs::remove_file(tmp);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    /// A rename can put another file of the same size and time in place of one with a thumbnail
    #[cfg(unix)]
    #[tokio::test]
    async fn another_file_of_the_same_size_and_time_gets_its_own_thumbnail() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source.bmp");
        let other = tmp.path().join("other.bmp");
        let cache = tmp.path().join("thumbs");
        std::fs::create_dir(&cache).unwrap();
        image::RgbImage::new(8, 8).save(&source).unwrap();
        image::RgbImage::from_pixel(8, 8, image::Rgb([255, 0, 0]))
            .save(&other)
            .unwrap();
        let t = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        for path in [&source, &other] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(t))
                .unwrap();
        }
        let size = |path: &Path| std::fs::metadata(path).unwrap().len();
        assert_eq!(size(&source), size(&other));

        let first = cached(cache.clone(), source.clone(), Preview::Attachment)
            .await
            .unwrap();
        let black = std::fs::read(first).unwrap();
        std::fs::rename(&other, &source).unwrap();
        let second = cached(cache, source, Preview::Attachment).await.unwrap();
        assert_ne!(std::fs::read(second).unwrap(), black);
    }

    #[tokio::test]
    async fn caches_by_full_modification_time_and_can_rebuild() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source.png");
        let cache = tmp.path().join("thumbs");
        std::fs::create_dir(&cache).unwrap();
        image::RgbImage::new(8, 8).save(&source).unwrap();
        let set_time = |time| {
            std::fs::File::options()
                .write(true)
                .open(&source)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(time))
                .unwrap();
        };
        let t = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        set_time(t);
        let first = cached(cache.clone(), source.clone(), Preview::Attachment)
            .await
            .unwrap();
        assert_eq!(
            cached(cache.clone(), source.clone(), Preview::Attachment)
                .await
                .unwrap(),
            first
        );
        set_time(t + Duration::from_secs(1));
        let second = cached(cache.clone(), source.clone(), Preview::Attachment)
            .await
            .unwrap();
        assert_ne!(second, first);
        assert!(!first.exists());
        std::fs::remove_file(&second).unwrap();
        assert_eq!(
            cached(cache, source, Preview::Attachment).await.unwrap(),
            second
        );
        assert!(second.is_file());
    }
}
