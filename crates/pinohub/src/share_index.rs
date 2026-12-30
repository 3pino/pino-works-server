//! The names on the share (Pinohub Share), for the Jump search of the devices: `GET /api/share-index`.
//! A device then does not read the share itself over SMB.
//!
//! The list is made when it is asked for, and kept. Adding, removing or renaming writes the folder it
//! happens in, so the next request looks at when each folder was written, and reads the share again
//! after a change. A list as old as [`REMAKE_AFTER`] is made again too, for what this does not show
//! (the hidden attribute). Nothing is watched: the watches of the system are few, and Disnans and
//! Pinohub Sync need theirs.
//!
//! It names what SMB shows under its own name: no dot-names, nothing hidden or linked, no name which
//! SMB would change.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use flate2::Compression;
use flate2::write::GzEncoder;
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
    /// When the reading began.
    made: Instant,
    /// Every folder listed, and when it was last written, taken before it was read.
    folders: Vec<(PathBuf, SystemTime)>,
}

impl Kept {
    /// Whether these are still the names.
    fn current(&self) -> bool {
        self.made.elapsed() < REMAKE_AFTER
            && self
                .folders
                .iter()
                .all(|(folder, then)| written(folder).is_ok_and(|now| now == *then))
    }
}

pub(crate) struct ShareIndex {
    root: PathBuf,
    check: MarkerCheck,
    /// Held while the list is made: the share is read once at a time.
    kept: Arc<tokio::sync::Mutex<Option<Kept>>>,
}

impl ShareIndex {
    pub(crate) fn new(root: PathBuf, check: MarkerCheck) -> Self {
        Self {
            root,
            check,
            kept: Default::default(),
        }
    }

    async fn listing(&self) -> AppResult<Listing> {
        let asked = Instant::now();
        let mut kept = self.kept.clone().lock_owned().await;
        let (root, check) = (self.root.clone(), self.check.clone());
        // Reading the share blocks. The lock goes with it, also when the request is given up
        tokio::task::spawn_blocking(move || {
            if !check(&root) {
                *kept = None;
                return Err(unavailable());
            }
            // A reading which began after this request arrived answers it, also while names keep
            // changing
            if let Some(k) = kept.as_ref()
                && (k.made >= asked || k.current())
            {
                return Ok(k.listing.clone());
            }
            *kept = None;
            let made = read(&root)?;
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

/// When the folder was last written.
fn written(folder: &Path) -> std::io::Result<SystemTime> {
    std::fs::symlink_metadata(folder)?.modified()
}

/// What may be left out of the list: removed meanwhile, or not for the server to read. After another
/// failure there is no list, so that a device does not take a part for the whole.
fn left_out(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
    )
}

fn broken(e: std::io::Error) -> AppError {
    tracing::warn!("pinohub: cannot read the share: {e}");
    unavailable()
}

/// Reads the share.
fn read(root: &Path) -> AppResult<Kept> {
    let made = Instant::now();
    let mut folders = Vec::new();
    let mut paths = Vec::new();
    let mut todo = vec![(root.to_path_buf(), String::new())];
    while let Some((folder, prefix)) = todo.pop() {
        // the time first: what changes while it is read is seen at the next request
        let found = written(&folder).and_then(|then| {
            let entries: std::io::Result<Vec<_>> = std::fs::read_dir(&folder)?.collect();
            Ok((then, entries?))
        });
        let (then, entries) = match found {
            Ok(found) => found,
            Err(e) if !prefix.is_empty() && left_out(&e) => continue,
            Err(e) => return Err(broken(e)),
        };
        folders.push((folder, then));
        for entry in entries {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(e) if left_out(&e) => continue,
                Err(e) => return Err(broken(e)),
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
                todo.push((path, relative));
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
        folders,
    })
}

/// Whether SMB shows the name as it is (`.` hides it, or is the server's own).
fn listed(name: &str) -> bool {
    !name.starts_with('.') && !name.contains(|c: char| c.is_control() || "\\:*?\"<>|".contains(c))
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
