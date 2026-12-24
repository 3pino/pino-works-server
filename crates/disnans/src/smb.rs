//! The SMB side of a library on the share: the Samba group may write inside `public/`, what it
//! deletes there moves into the trash, and its changes reach the apps. The apps see `public/` as
//! their root, so paths given to the trash and to them are relative to it.
//!
//! Samba (`vfs_recycle`) moves a deleted file to `.disnans-recycle/<time>/<original path>`.
//! It deletes for good when that move fails, so the folder must stay writable to the Samba user
//! (`samba/storage-ready.sh` refuses connections otherwise).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use disnans_shared::ServerEvent;

use crate::config::PUBLIC_DIR;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use crate::trash::{self, NAMESPACE};
use crate::webdav::names::is_internal;
use crate::webdav::tree::ATTACHMENTS_DIR;

const RECYCLE: &str = ".disnans-recycle";
/// Leave a deletion alone until Samba has finished writing into its time folder.
const SETTLE: Duration = Duration::from_secs(2);
/// Above this many changes in one folder, only the folder is announced.
const FLOOD: usize = 10;

struct Deleted {
    source: PathBuf,
    original: Vec<String>,
    deleted_at: i64,
}

/// `Copy #2 of name` is what Samba calls a second deletion of `name` within the same second.
fn strip_copy(name: &str) -> Option<&str> {
    let (number, original) = name.strip_prefix("Copy #")?.split_once(" of ")?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(original)
}

/// The path the apps know for an entry of the share: only what is below `public/`.
fn public_path(segments: &[String]) -> Option<&[String]> {
    let (first, rest) = segments.split_first()?;
    (first == PUBLIC_DIR && ordinary(rest)).then_some(rest)
}

/// A path below `public/` which the apps can show.
fn ordinary(segments: &[String]) -> bool {
    segments.first().is_some_and(|first| {
        !first.eq_ignore_ascii_case(ATTACHMENTS_DIR) && !first.eq_ignore_ascii_case(NAMESPACE)
    }) && !segments.iter().any(|s| is_internal(s))
}

/// When the entry was last moved or changed.
fn changed_at(meta: &fs::Metadata) -> SystemTime {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        UNIX_EPOCH
            + Duration::new(
                u64::try_from(meta.ctime()).unwrap_or(0),
                u32::try_from(meta.ctime_nsec()).unwrap_or(0),
            )
    }
    #[cfg(not(unix))]
    meta.modified().unwrap_or(UNIX_EPOCH)
}

fn collect(
    dir: &Path,
    segments: &mut Vec<String>,
    found: &mut Vec<Deleted>,
    newest: &mut SystemTime,
) -> io::Result<()> {
    *newest = (*newest).max(changed_at(&fs::symlink_metadata(dir)?));
    let entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    let names: HashSet<String> = entries
        .iter()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    for item in entries {
        let path = item.path();
        let Ok(name) = item.file_name().into_string() else {
            tracing::warn!(path = %path.display(), "Left a deleted entry with a non-UTF-8 name");
            continue;
        };
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            segments.push(name);
            collect(&path, segments, found, newest)?;
            segments.pop();
        } else if meta.is_file() {
            let changed = changed_at(&meta);
            *newest = (*newest).max(changed);
            let original = strip_copy(&name)
                .filter(|original| names.contains(*original))
                .unwrap_or(&name);
            let mut segments = segments.clone();
            segments.push(original.to_owned());
            let since = changed.duration_since(UNIX_EPOCH).unwrap_or_default();
            found.push(Deleted {
                source: path,
                original: segments,
                deleted_at: i64::try_from(since.as_millis()).unwrap_or(i64::MAX),
            });
        }
    }
    Ok(())
}

/// The time folders which have been quiet for `settle`, with their files.
fn scan(root: &Path, settle: Duration) -> io::Result<Vec<(PathBuf, Vec<Deleted>)>> {
    let mut batches = Vec::new();
    for item in fs::read_dir(root)? {
        let item = item?;
        if !item.file_type()?.is_dir() {
            continue;
        }
        let mut found = Vec::new();
        let mut newest = UNIX_EPOCH;
        collect(&item.path(), &mut Vec::new(), &mut found, &mut newest)?;
        if SystemTime::now().duration_since(newest).unwrap_or_default() >= settle {
            batches.push((item.path(), found));
        }
    }
    batches.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(batches)
}

fn remove_empty(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for item in entries.flatten() {
            if item.file_type().is_ok_and(|kind| kind.is_dir()) {
                remove_empty(&item.path());
            }
        }
    }
    // Fails when something is left, which is what we want.
    let _ = fs::remove_dir(dir);
}

/// Move what Samba recycled into the trash. Returns the number of files taken.
async fn import_deleted(state: &SharedState, settle: Duration) -> AppResult<usize> {
    let _guard = state.write_lock().await;
    crate::shared_storage::require_ready(&state.config).await?;
    let root = state.config.share_root().join(RECYCLE);
    let batches = match tokio::task::spawn_blocking(move || scan(&root, settle))
        .await
        .map_err(AppError::internal)?
    {
        Ok(batches) => batches,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(AppError::internal(e)),
    };
    let mut count = 0;
    let mut parents = BTreeSet::new();
    for (time_folder, files) in batches {
        for file in files {
            let Some(original) = public_path(&file.original) else {
                tracing::warn!(path = %file.source.display(), "Left an unexpected deleted entry");
                continue;
            };
            trash::adopt(state, &file.source, original, file.deleted_at).await?;
            parents.insert(original[..original.len() - 1].join("/"));
            count += 1;
        }
        remove_empty(&time_folder);
    }
    if count > 0 {
        for path in parents.into_iter().chain([NAMESPACE.to_owned()]) {
            state.hub.broadcast(&ServerEvent::FilesChanged { path });
        }
        tracing::info!(files = count, "Moved files deleted over SMB into the trash");
    }
    Ok(count)
}

/// Before a backup: a generation does not copy what is still waiting in the recycle folder.
pub(crate) async fn import_before_backup(state: &SharedState) {
    if state.config.smb_group.is_some()
        && let Err(e) = import_deleted(state, SETTLE).await
    {
        tracing::warn!("Could not import SMB deletions before the backup: {e:?}");
    }
}

/// The paths to announce for the changed entries (relative to the share).
fn announcements(changed: &BTreeSet<String>) -> Vec<String> {
    let mut folders: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
    for path in changed {
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        folders.entry(parent).or_default().push(path);
    }
    folders
        .into_iter()
        .flat_map(|(parent, paths)| {
            if paths.len() > FLOOD {
                vec![parent.to_owned()]
            } else {
                paths.into_iter().cloned().collect()
            }
        })
        .collect()
}

/// Temporary files of editors and copy tools: not worth a reload on every device.
fn temporary(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("~$") || lower.ends_with(".tmp") || lower.ends_with(".part")
}

#[cfg(target_os = "linux")]
pub(crate) use watch::spawn;

#[cfg(not(target_os = "linux"))]
pub(crate) fn spawn(_state: SharedState, _group: String) {
    tracing::warn!("DISNANS_SMB_GROUP is only supported on Linux");
}

#[cfg(target_os = "linux")]
mod watch {
    use std::process::Command;

    use notify::event::{AccessKind, AccessMode, ModifyKind};
    use notify::{Event, EventKind, EventKindMask, RecursiveMode, Watcher};
    use tokio::sync::mpsc;

    use super::*;

    const DEBOUNCE: Duration = Duration::from_millis(300);
    const TICK: Duration = Duration::from_secs(30);

    /// Let the server and the Samba group read and write everything below `paths`, including
    /// what either creates later. Entries made by Samba already inherited this.
    fn share_with_group(paths: &[PathBuf], group: &str) -> io::Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let user = rustix::process::getuid().as_raw().to_string();
        let acl = format!("u:{user}:rwX,g:{group}:rwX");
        for default in [false, true] {
            let mut find = Command::new("find");
            find.args(paths).args(["-user", &user]);
            if default {
                find.args(["-type", "d", "-exec", "setfacl", "-d"]);
            } else {
                find.args(["!", "-type", "l", "-exec", "setfacl"]);
            }
            let out = find.args(["-m", &acl, "--", "{}", "+"]).output()?;
            if !out.status.success() {
                return Err(io::Error::other(
                    String::from_utf8_lossy(&out.stderr).trim().to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// The recycle folder and `public/`. The share root itself stays read-only.
    fn prepare(share: &Path, group: &str) -> io::Result<()> {
        match fs::create_dir(share.join(RECYCLE)) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        share_with_group(&[share.join(RECYCLE), share.join(PUBLIC_DIR)], group)
    }

    pub(crate) fn spawn(state: SharedState, group: String) {
        tokio::spawn(async move {
            loop {
                if let Err(e) = run(&state, &group).await {
                    tracing::warn!("SMB support is waiting for the share: {e}");
                }
                tokio::time::sleep(TICK).await;
            }
        });
    }

    async fn ready(state: &SharedState) -> Result<(), String> {
        crate::shared_storage::require_ready(&state.config)
            .await
            .map_err(|_| "The shared storage is unavailable".to_owned())
    }

    async fn import(state: &SharedState) {
        if let Err(e) = import_deleted(state, SETTLE).await {
            tracing::warn!("Could not import SMB deletions: {e:?}");
        }
    }

    async fn apply_acl(paths: Vec<PathBuf>, group: &str) {
        let group = group.to_owned();
        match tokio::task::spawn_blocking(move || share_with_group(&paths, &group)).await {
            Ok(Ok(())) => {}
            // Entries can disappear while we work on them.
            Ok(Err(e)) => tracing::warn!("Could not give the Samba group access: {e}"),
            Err(e) => tracing::warn!("Could not give the Samba group access: {e}"),
        }
    }

    /// Watch until the share goes away.
    async fn run(state: &SharedState, group: &str) -> Result<(), String> {
        ready(state).await?;
        let share = state.config.share_root();
        let (root, owner) = (share.clone(), group.to_owned());
        tokio::task::spawn_blocking(move || prepare(&root, &owner))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("Cannot prepare the share for SMB writes: {e}"))?;

        let (tx, mut rx) = mpsc::unbounded_channel::<notify::Result<Event>>();
        let mut watcher = notify::RecommendedWatcher::new(
            move |event| {
                let _ = tx.send(event);
            },
            notify::Config::default()
                .with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE),
        )
        .map_err(|e| e.to_string())?;
        // Only what Samba writes. The share root may also hold the databases, which change all the
        // time and would hold off the periodic import.
        // Without a watch (too many folders), deletions are still imported every `TICK`.
        for folder in [PUBLIC_DIR, RECYCLE] {
            if let Err(e) = watcher.watch(&share.join(folder), RecursiveMode::Recursive) {
                tracing::warn!("Changes made over SMB are not announced: {e}");
            }
        }
        // What was deleted while nothing was watching, once even the latest of it is settled.
        tokio::time::sleep(SETTLE).await;
        import(state).await;

        loop {
            let first = match tokio::time::timeout(TICK, rx.recv()).await {
                Err(_) => {
                    ready(state).await?;
                    import(state).await;
                    continue;
                }
                Ok(None) => return Err("The watcher stopped".into()),
                Ok(Some(event)) => event,
            };
            tokio::time::sleep(DEBOUNCE).await;
            let mut events = vec![first];
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }

            let mut changed = BTreeSet::new();
            let mut appeared = BTreeSet::new();
            let mut recycled = false;
            for event in events {
                let event = match event {
                    Ok(event) => event,
                    Err(e) => {
                        tracing::warn!("Watching the share failed: {e}");
                        continue;
                    }
                };
                if event.need_rescan() {
                    changed.insert(String::new());
                    recycled = true;
                }
                let made = matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_))
                );
                if !made
                    && !matches!(
                        event.kind,
                        EventKind::Remove(_)
                            | EventKind::Access(AccessKind::Close(AccessMode::Write))
                    )
                {
                    continue;
                }
                for path in event.paths {
                    let Ok(relative) = path.strip_prefix(&share) else {
                        continue;
                    };
                    let segments: Vec<String> = relative
                        .iter()
                        .map(|s| s.to_string_lossy().into_owned())
                        .collect();
                    if segments.first().is_some_and(|s| s == RECYCLE) {
                        recycled = true;
                    } else if let Some(shown) = public_path(&segments)
                        && !shown.last().is_some_and(|name| temporary(name))
                    {
                        changed.insert(shown.join("/"));
                        if made && path.symlink_metadata().is_ok() {
                            appeared.insert(path);
                        }
                    }
                }
            }
            ready(state).await?;
            // New folders and entries moved in by the server start with read-only access.
            apply_acl(appeared.into_iter().collect(), group).await;
            for path in announcements(&changed) {
                state.hub.broadcast(&ServerEvent::FilesChanged { path });
            }
            if recycled {
                tokio::time::sleep(SETTLE).await;
                import(state).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, SharedMode};
    use crate::shared_storage::SharedStorage;

    #[test]
    fn samba_copy_names_and_announcements() {
        assert_eq!(strip_copy("Copy #12 of a.txt"), Some("a.txt"));
        assert_eq!(strip_copy("Copy of a.txt"), None);
        assert_eq!(strip_copy("Copy #x of a.txt"), None);
        assert!(temporary("~$report.docx") && temporary("movie.PART"));

        let few: BTreeSet<String> = ["a/1", "a/2"].map(str::to_owned).into();
        assert_eq!(announcements(&few), ["a/1", "a/2"]);
        let many: BTreeSet<String> = (0..11).map(|i| format!("a/{i}")).collect();
        assert_eq!(announcements(&many), ["a"]);
    }

    #[tokio::test]
    async fn deletions_over_smb_reach_the_trash_and_come_back() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let share = temp.path().join("share");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&share).unwrap();
        let storage = SharedStorage::from_vars(
            Some(share.to_str().unwrap().into()),
            Some("disk-smb".into()),
        )
        .unwrap();
        let legacy = Config {
            data_dir: data.clone(),
            dev: true,
            image_max_edge: crate::image_proc::DEFAULT_MAX_EDGE,
            shared_storage: storage.clone(),
            shared_mode: SharedMode::Legacy,
            smb_group: None,
        };
        let (_, state) = crate::build(legacy.clone(), None).await.unwrap();
        state.pool.close().await;
        crate::cutover::run(&data, &temp.path().join("rollback"), &storage.unwrap())
            .await
            .unwrap();
        let external = Config {
            shared_mode: SharedMode::External,
            ..legacy
        };
        let (_, state) = crate::build(external, None).await.unwrap();

        // What Samba leaves after deleting `public/docs/sub/a.txt` twice and then the folders.
        fs::create_dir(share.join("public/docs")).unwrap();
        let recycled = share.join(RECYCLE).join("20261222_120000/public/docs/sub");
        fs::create_dir_all(&recycled).unwrap();
        fs::write(recycled.join("a.txt"), b"first").unwrap();
        fs::write(recycled.join("Copy #1 of a.txt"), b"second").unwrap();
        assert_eq!(
            import_deleted(&state, Duration::from_secs(3600))
                .await
                .unwrap(),
            0,
            "a folder which may still change is left alone"
        );
        assert_eq!(import_deleted(&state, Duration::ZERO).await.unwrap(), 2);
        assert!(!share.join(RECYCLE).join("20261222_120000").exists());

        let rows = trash::ready_rows(&state).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.original_path == "docs/sub/a.txt"));
        assert_eq!(
            trash::restore(&state, &rows[0].id).await.unwrap(),
            "docs/sub/a.txt"
        );
        assert!(share.join("public/docs/sub/a.txt").is_file());
        assert_eq!(
            trash::restore(&state, &rows[1].id).await.unwrap_err().code,
            "exists"
        );

        // A file right below `public/` is as ordinary as any other.
        let recycled = share.join(RECYCLE).join("20261222_120001/public");
        fs::create_dir_all(&recycled).unwrap();
        fs::write(recycled.join("top.txt"), b"top").unwrap();
        assert_eq!(import_deleted(&state, Duration::ZERO).await.unwrap(), 1);
        let rows = trash::ready_rows(&state).await.unwrap();
        let row = rows.iter().find(|r| r.original_path == "top.txt").unwrap();
        assert_eq!(trash::restore(&state, &row.id).await.unwrap(), "top.txt");
        assert!(share.join("public/top.txt").is_file());
        state.pool.close().await;
    }
}
