//! The journals of 「アプリの設定」 ([`pinohub_sync_protocol::app_settings::JOURNALS`]): Kakiume's learning, lines
//! which are only appended, each in a file of its own beside the DB. They are not files of the sync: no versions,
//! history or notifications. What is in them is what the user typed: none of it is logged.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use pinohub_sync_protocol::api::JournalQuery;
use pinohub_sync_protocol::app_settings::JOURNALS;
use pinohub_sync_protocol::lines;
use server_kit::error::AppResult;

use crate::{State, blocking, error};

fn file(state: &State, folder: &str, path: &str) -> PathBuf {
    state
        .config
        .data_dir
        .join("journals")
        .join(folder)
        .join(path)
}

fn read(file: &Path) -> io::Result<Vec<u8>> {
    match fs::read(file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        read => read,
    }
}

/// Appends the lines which the journal lacks. The server alone writes it: a line which a stop left half written is
/// cut off first, and the device which sent it sends it again.
fn append(file: &Path, sent: &[u8]) -> io::Result<()> {
    let had = read(file)?;
    let whole = lines::whole(&had);
    let added = lines::missing(whole, sent);
    if added.is_empty() {
        return Ok(());
    }
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut to = options.open(file)?;
    to.set_len(whole.len() as u64)?;
    io::Seek::seek(&mut to, io::SeekFrom::End(0))?;
    to.write_all(&added)?;
    to.sync_all()
}

/// The journal from where the device had read it (from the start when it does not hold that there), with the lines
/// which it sends added first. Returns where the bytes begin. `folder`: one which is registered.
pub(crate) async fn take(
    state: &State,
    folder: &str,
    query: JournalQuery,
    sent: Option<Vec<u8>>,
) -> AppResult<(u64, Vec<u8>)> {
    if !state.config.app_settings {
        return Err(error::not_found());
    }
    if !JOURNALS.contains(&query.path.as_str()) {
        return Err(error::bad_request("パスが正しくありません"));
    }
    let _folder = state.lock_folder(folder).await;
    let file = file(state, folder, &query.path);
    blocking(move || {
        if let Some(sent) = sent {
            append(&file, &sent)?;
        }
        let journal = read(&file)?;
        let whole = lines::whole(&journal);
        let from = lines::resume(whole, query.from, &query.last);
        Ok::<_, io::Error>((from, whole[from as usize..].to_vec()))
    })
    .await?
    .map_err(error::io)
}
