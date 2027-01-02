//! On-demand thumbnails of shared files (images, and the first page of PDFs). The cache is private, not part of
//! the share.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use crate::error::{AppError, AppResult};
use crate::files::content_version;
use crate::{image_proc, noreplace, pdf_thumb};

// How many are made at once: half the cores of the small server, each decoding one image
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
// For one path, publish the new thumbnail and remove older versions in order.
static PATH_LOCKS: [tokio::sync::Mutex<()>; 16] = [const { tokio::sync::Mutex::const_new(()) }; 16];

pub(crate) async fn cached(dir: PathBuf, source: PathBuf) -> AppResult<PathBuf> {
    // A copy is put in place whole: one that is there is read without waiting for others being made
    let (_, cache) = version_and_copy(&dir, &source).await?;
    if is_file(&cache).await {
        return Ok(cache);
    }
    let mut hash = DefaultHasher::new();
    source.hash(&mut hash);
    let _path = PATH_LOCKS[hash.finish() as usize % PATH_LOCKS.len()]
        .lock()
        .await;
    // Read again: the file may have changed while this waited
    let (version, cache) = version_and_copy(&dir, &source).await?;
    if is_file(&cache).await {
        return Ok(cache);
    }
    let _slot = SLOTS.acquire().await.map_err(AppError::internal)?;
    tokio::task::spawn_blocking(move || {
        // Cancellation of the HTTP request does not cancel the blocking work.
        let _guards = (_path, _slot);
        in_background(|| generate(&dir, &source, &cache, &version)).map(|()| cache)
    })
    .await
    .map_err(AppError::internal)?
    .map_err(|err| {
        tracing::debug!("Could not generate a shared thumbnail: {err}");
        not_found()
    })
}

/// The version of the file now, and where its thumbnail is kept
async fn version_and_copy(dir: &Path, source: &Path) -> AppResult<(String, PathBuf)> {
    let meta = tokio::fs::symlink_metadata(source).await?;
    if !meta.is_file() {
        return Err(not_found());
    }
    let version = content_version(&meta);
    let cache = pdf_thumb::cache_path(dir, source, &version);
    Ok((version, cache))
}

async fn is_file(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path)
        .await
        .is_ok_and(|meta| meta.is_file())
}

fn not_found() -> AppError {
    AppError::not_found("サムネイルがありません")
}

/// Runs `work` at a low priority, so that calls and messages get the processor first. It takes a thread of its
/// own: a thread of the blocking pool would keep the priority for whatever it runs next.
fn in_background(work: impl FnOnce() -> Result<(), String> + Send) -> Result<(), String> {
    std::thread::scope(|scope| {
        let thread = scope.spawn(move || {
            // On Linux a priority is a thread's own, and a program started from the thread inherits it
            #[cfg(target_os = "linux")]
            let _ = rustix::process::nice(10);
            work()
        });
        thread
            .join()
            .map_err(|_| "Making a thumbnail panicked".to_owned())?
    })
}

fn generate(dir: &Path, source: &Path, cache: &Path, version: &str) -> Result<(), String> {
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
        } else {
            let thumb = image_proc::thumbnail_file(source)?;
            std::fs::write(&tmp, thumb.data).map_err(|err| err.to_string())?;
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

/// Removes the thumbnails in `dir` of files which are gone from `roots` or have changed there. Samba changes the
/// share without the server, so the thumbnails are compared with what is there. Returns how many were removed.
pub(crate) fn remove_orphans(dir: &Path, roots: &[PathBuf]) -> usize {
    // Listed before the files are walked, so that a thumbnail made during the walk is not judged
    let mut copies: HashMap<String, Vec<(String, PathBuf)>> = HashMap::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        // Names which start with a dot are files still being made
        if let Some((key, version)) = name
            .to_str()
            .filter(|name| !name.starts_with('.'))
            .and_then(|name| name.strip_suffix(".webp"))
            .and_then(|stem| stem.split_once('-'))
        {
            let copy = (version.to_owned(), entry.path());
            copies.entry(key.to_owned()).or_default().push(copy);
        }
    }
    if copies.is_empty() {
        return 0;
    }
    let mut folders = roots.to_vec();
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            // Neither follows a link
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file()
                && let Some(held) = copies.get_mut(&pdf_thumb::key_of(&entry.path()))
                && let Ok(meta) = entry.metadata()
            {
                let version = content_version(&meta);
                held.retain(|(of, _)| *of != version);
            }
        }
    }
    // What is left matched no file
    copies
        .into_values()
        .flatten()
        .filter(|(_, path)| std::fs::remove_file(path).is_ok())
        .count()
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

        let first = cached(cache.clone(), source.clone()).await.unwrap();
        let black = std::fs::read(first).unwrap();
        std::fs::rename(&other, &source).unwrap();
        let second = cached(cache, source).await.unwrap();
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
        let first = cached(cache.clone(), source.clone()).await.unwrap();
        assert_eq!(cached(cache.clone(), source.clone()).await.unwrap(), first);
        set_time(t + Duration::from_secs(1));
        let second = cached(cache.clone(), source.clone()).await.unwrap();
        assert_ne!(second, first);
        assert!(!first.exists());
        std::fs::remove_file(&second).unwrap();
        assert_eq!(cached(cache, source).await.unwrap(), second);
        assert!(second.is_file());
    }

    #[tokio::test]
    async fn thumbnails_of_files_gone_or_changed_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let share = tmp.path().join("share");
        let folder = share.join("photos");
        let cache = tmp.path().join("thumbs");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir(&cache).unwrap();
        let mut made = Vec::new();
        for name in ["kept.png", "deleted.png", "renamed.png", "changed.png"] {
            let source = folder.join(name);
            image::RgbImage::new(8, 8).save(&source).unwrap();
            made.push(cached(cache.clone(), source).await.unwrap());
        }
        let unfinished = cache.join(".disnans-thumb-1.webp");
        std::fs::write(&unfinished, "x").unwrap();
        let roots = [share.clone(), tmp.path().join("missing")];
        assert_eq!(remove_orphans(&cache, &roots), 0);

        // as Samba does them, without the server
        std::fs::remove_file(folder.join("deleted.png")).unwrap();
        std::fs::rename(folder.join("renamed.png"), share.join("renamed.png")).unwrap();
        image::RgbImage::new(9, 9)
            .save(folder.join("changed.png"))
            .unwrap();
        assert_eq!(remove_orphans(&cache, &roots), 3);
        assert!(made[0].is_file() && unfinished.is_file());
        assert!(made[1..].iter().all(|path| !path.exists()));
    }
}
