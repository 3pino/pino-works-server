//! The names on the share (Pinohub Share), for the Jump search of the devices: `GET /api/share-index`.
//! A device then does not read the share itself over SMB.
//!
//! The list is made when it is asked for, and kept. The folders are watched, so that a change of names
//! makes it again at the next request. A list as old as [`REMAKE_AFTER`] is made again too, for what a
//! watch misses (as Pinohub Sync compares its folders).
//!
//! It names what SMB shows under its own name: no dot-names, nothing hidden or linked, no name which
//! SMB would change.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use flate2::Compression;
use flate2::write::GzEncoder;
use notify::event::ModifyKind;
use notify::{Event, EventKind, EventKindMask, RecursiveMode, Watcher};
use sha2::{Digest, Sha256};

use crate::SharedState;
use crate::error::{AppError, AppResult};

/// Whether the directory is the share (its marker), as Disnans and Pinohub Sync ask.
pub type MarkerCheck = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

const REMAKE_AFTER: Duration = Duration::from_secs(5 * 60);

/// What a device receives: the paths, one a line (a folder ends with `/`), in gzip.
#[derive(Clone)]
struct Listing {
    etag: String,
    gz: Bytes,
}

struct Kept {
    listing: Listing,
    made: Instant,
    /// Watches every folder listed. None: not every one is watched, so the next request reads again.
    watch: Option<notify::RecommendedWatcher>,
}

pub(crate) struct ShareIndex {
    root: PathBuf,
    check: MarkerCheck,
    /// A name changed since the list was made.
    changed: Arc<AtomicBool>,
    /// Held while the list is made: the share is read once at a time.
    kept: Arc<tokio::sync::Mutex<Option<Kept>>>,
}

impl ShareIndex {
    pub(crate) fn new(root: PathBuf, check: MarkerCheck) -> Self {
        Self {
            root,
            check,
            changed: Default::default(),
            kept: Default::default(),
        }
    }

    async fn listing(&self) -> AppResult<Listing> {
        let mut kept = self.kept.clone().lock_owned().await;
        let (root, check, changed) = (self.root.clone(), self.check.clone(), self.changed.clone());
        // Reading the share blocks. The lock goes with it, also when the request is given up
        tokio::task::spawn_blocking(move || {
            if !check(&root) {
                *kept = None;
                return Err(unavailable());
            }
            if !changed.swap(false, Ordering::SeqCst)
                && let Some(k) = kept.as_ref()
                && k.watch.is_some()
                && k.made.elapsed() < REMAKE_AFTER
            {
                return Ok(k.listing.clone());
            }
            // the old watches go first, so that there are not two of each
            *kept = None;
            let made = read(&root, &changed)?;
            // gone while it was read: what was found is not the share's list
            if !check(&root) {
                return Err(unavailable());
            }
            let listing = made.listing.clone();
            *kept = Some(made);
            Ok(listing)
        })
        .await
        .map_err(AppError::internal)?
    }
}

fn unavailable() -> AppError {
    AppError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "shared_storage_unavailable",
        "共有フォルダに接続できません",
    )
}

/// Reads the share. Each folder is watched before it is read: what changes while reading is noticed.
fn read(root: &Path, changed: &Arc<AtomicBool>) -> AppResult<Kept> {
    let made = Instant::now();
    let flag = changed.clone();
    let mut watch = notify::RecommendedWatcher::new(
        move |event| {
            if renames(&event) {
                flag.store(true, Ordering::SeqCst);
            }
        },
        notify::Config::default().with_event_kinds(EventKindMask::CORE),
    )
    .inspect_err(|e| tracing::warn!("pinohub: the share is not watched: {e}"))
    .ok();
    let mut paths = Vec::new();
    let mut folders = vec![(root.to_path_buf(), String::new())];
    while let Some((folder, prefix)) = folders.pop() {
        let watched = watch
            .as_mut()
            .map(|w| w.watch(&folder, RecursiveMode::NonRecursive));
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) if prefix.is_empty() => {
                tracing::warn!("pinohub: cannot read the share: {e}");
                return Err(unavailable());
            }
            // removed meanwhile, or not for the server to read
            Err(_) => continue,
        };
        if let Some(Err(e)) = watched {
            tracing::warn!("pinohub: a folder of the share is not watched: {e}");
            watch = None;
        }
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            // a link is neither: SMB does not follow one
            if !listed(&name) || !(kind.is_dir() || kind.is_file()) {
                continue;
            }
            let path = entry.path();
            if hidden(&path) {
                continue;
            }
            if kind.is_dir() {
                let relative = format!("{prefix}{name}/");
                paths.push(relative.clone());
                folders.push((path, relative));
            } else {
                paths.push(format!("{prefix}{name}"));
            }
        }
    }
    paths.sort_unstable();
    let mut text = paths.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    let etag = format!("\"{:x}\"", Sha256::digest(text.as_bytes()));
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(text.as_bytes())?;
    Ok(Kept {
        listing: Listing {
            etag,
            gz: gz.finish()?.into(),
        },
        made,
        watch,
    })
}

/// Whether SMB shows the name as it is (`.` hides it, or is the server's own).
fn listed(name: &str) -> bool {
    !name.starts_with('.') && !name.contains(|c: char| c.is_control() || "\\:*?\"<>|".contains(c))
}

/// Whether the event may change which names are listed (not the contents of a file).
fn renames(event: &notify::Result<Event>) -> bool {
    let Ok(event) = event else {
        return true;
    };
    if event.need_rescan() {
        return true;
    }
    // metadata: the hidden attribute
    matches!(
        event.kind,
        EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Modify(ModifyKind::Name(_) | ModifyKind::Metadata(_))
    ) && event.paths.iter().any(|path| {
        path.file_name()
            .is_none_or(|name| !name.as_encoded_bytes().starts_with(b"."))
    })
}

/// Whether SMB keeps it as hidden: Samba stores the DOS attributes in `user.DOSATTRIB`.
fn hidden(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut value = [0u8; 256];
        rustix::fs::lgetxattr(path, "user.DOSATTRIB", &mut value[..])
            .is_ok_and(|n| dos_hidden(&value[..n]))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, dos_hidden);
        false
    }
}

/// The hidden bit of a `user.DOSATTRIB` value. Samba writes a version 5: an empty string, the version
/// (twice), and at byte 12 the attributes. Older ones begin with the attributes as text (`0x22`).
fn dos_hidden(value: &[u8]) -> bool {
    const HIDDEN: u32 = 0x2;
    let text = value.split(|b| *b == 0).next().unwrap_or_default();
    let attributes = if text.is_empty() {
        match (value.get(2..4), value.get(12..16)) {
            (Some([3..=5, 0]), Some(bytes)) => bytes.try_into().ok().map(u32::from_le_bytes),
            _ => None,
        }
    } else {
        std::str::from_utf8(text)
            .ok()
            .and_then(|text| text.strip_prefix("0x"))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
    };
    attributes.is_some_and(|a| a & HIDDEN != 0)
}

/// 404 without a share (the host gives none), 503 while it is not there.
pub(crate) async fn get(
    State(state): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let index = state
        .share_index
        .get()
        .ok_or_else(|| AppError::not_found("共有フォルダがありません"))?;
    let Listing { etag, gz } = index.listing().await?;
    if headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|v| v.as_bytes() == etag.as_bytes())
    {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response());
    }
    Ok((
        [
            (header::CONTENT_TYPE, "application/gzip".to_owned()),
            (header::ETAG, etag),
        ],
        gz,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A version 5 value as Samba writes it.
    fn v5(attributes: u32) -> Vec<u8> {
        let mut value = vec![0, 0, 5, 0, 5, 0, 0, 0, 0x11, 0, 0, 0];
        value.extend(attributes.to_le_bytes());
        value.extend([0; 8]);
        value
    }

    #[test]
    fn the_hidden_bit_of_samba_s_attributes() {
        // the value of a folder on the production share
        assert!(!dos_hidden(&v5(0x10)));
        assert!(dos_hidden(&v5(0x12)));
        assert!(dos_hidden(&v5(0x22)));
        assert!(dos_hidden(b"0x22\0"));
        assert!(!dos_hidden(b"0x20\0"));
        assert!(!dos_hidden(b""));
        assert!(!dos_hidden(&[0, 0, 5, 0]));
        assert!(!dos_hidden(b"nonsense"));
    }

    #[test]
    fn a_name_smb_would_change_is_not_listed() {
        for name in ["a.txt", "写真 1", "a~b", "a.tar.gz"] {
            assert!(listed(name), "{name}");
        }
        for name in [".a", "a:b", "a\\b", "a?b", "a\nb", "a|b"] {
            assert!(!listed(name), "{name}");
        }
    }
}
