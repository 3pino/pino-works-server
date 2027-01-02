//! The index (`<data>/pinohub/sync.db`). Every function works on the caller's connection, so that
//! one piece of work holds one connection.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use pinohub_sync_protocol::path as names;
use pinohub_sync_protocol::{
    Author, Conflict, Content, Cursor, Entry, EntryKind, FolderSettings, Version, Via,
};
use sqlx::sqlite::SqliteRow;
use sqlx::{Connection, Row, SqliteConnection, SqlitePool};

use crate::history::Log;
use crate::scan::FirstSeen;
use crate::share::Stat;

/// How long after a change a file is read once more: a second change within the same moment may
/// look the same.
pub(crate) const RACY_MS: i64 = 2_000;

pub(crate) async fn connect(path: &Path) -> Result<SqlitePool, sqlx::Error> {
    // The files change on another disk right after a commit here: it has to last.
    let pool = server_kit::db::open_durable(path).await?;
    let mut migrator = sqlx::migrate!("./migrations");
    // An older binary still starts after a rollback (migrations only add; CONTRIBUTING.md).
    migrator.set_ignore_missing(true);
    migrator.run(&pool).await?;
    Ok(pool)
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// A new random id, which does not repeat even when the DB goes back to an older copy.
pub(crate) fn new_id() -> String {
    ulid::Ulid::new().to_string()
}

/// Starts a transaction which writes (waits for other writers instead of failing later).
pub(crate) async fn write(
    conn: &mut SqliteConnection,
) -> Result<sqlx::Transaction<'_, sqlx::Sqlite>, sqlx::Error> {
    conn.begin_with("BEGIN IMMEDIATE").await
}

#[derive(Debug, Clone)]
pub(crate) struct Folder {
    pub id: String,
    /// Relative to `public/`.
    pub path: String,
    pub settings: FolderSettings,
}

fn folder_of(row: &SqliteRow) -> Result<Folder, sqlx::Error> {
    let settings: String = row.try_get("settings")?;
    Ok(Folder {
        id: row.try_get("id")?,
        path: row.try_get("path")?,
        settings: serde_json::from_str(&settings).map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
    })
}

pub(crate) async fn folder(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<Option<Folder>, sqlx::Error> {
    sqlx::query("SELECT id, path, settings FROM folders WHERE id = ? AND removed_at IS NULL")
        .bind(id)
        .fetch_optional(conn)
        .await?
        .map(|row| folder_of(&row))
        .transpose()
}

pub(crate) async fn folders(conn: &mut SqliteConnection) -> Result<Vec<Folder>, sqlx::Error> {
    sqlx::query("SELECT id, path, settings FROM folders WHERE removed_at IS NULL ORDER BY id")
        .fetch_all(conn)
        .await?
        .iter()
        .map(folder_of)
        .collect()
}

pub(crate) async fn removed_folders(
    conn: &mut SqliteConnection,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM folders WHERE removed_at IS NOT NULL ORDER BY id")
        .fetch_all(conn)
        .await
}

fn settings_json(settings: &FolderSettings) -> String {
    serde_json::to_string(settings).unwrap_or_default()
}

pub(crate) async fn add_folder(
    conn: &mut SqliteConnection,
    folder: &Folder,
) -> Result<(), sqlx::Error> {
    let mut tx = write(conn).await?;
    sqlx::query("INSERT INTO folders (id, path, settings, created_at) VALUES (?, ?, ?, ?)")
        .bind(&folder.id)
        .bind(&folder.path)
        .bind(settings_json(&folder.settings))
        .bind(now_ms())
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO positions (folder, seq, nonce) VALUES (?, 0, ?)")
        .bind(&folder.id)
        .bind(new_id())
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

pub(crate) async fn set_settings(
    conn: &mut SqliteConnection,
    id: &str,
    settings: &FolderSettings,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE folders SET settings = ? WHERE id = ?")
        .bind(settings_json(settings))
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Unregisters; the history stays in the DB.
pub(crate) async fn remove_folder(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = write(conn).await?;
    sqlx::query("UPDATE folders SET removed_at = ? WHERE id = ?")
        .bind(now_ms())
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM watchers WHERE folder = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM reports WHERE folder = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM kept WHERE folder = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM undos WHERE folder = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM waiting_paths WHERE folder = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

pub(crate) async fn head(conn: &mut SqliteConnection, folder: &str) -> Result<Cursor, sqlx::Error> {
    let row =
        sqlx::query("SELECT seq, nonce FROM positions WHERE folder = ? ORDER BY seq DESC LIMIT 1")
            .bind(folder)
            .fetch_one(conn)
            .await?;
    Ok(Cursor {
        seq: row.try_get::<i64, _>("seq")? as u64,
        nonce: row.try_get("nonce")?,
    })
}

pub(crate) async fn nonce_at(
    conn: &mut SqliteConnection,
    folder: &str,
    seq: u64,
) -> Result<Option<String>, sqlx::Error> {
    let Ok(seq) = i64::try_from(seq) else {
        return Ok(None);
    };
    sqlx::query_scalar("SELECT nonce FROM positions WHERE folder = ? AND seq = ?")
        .bind(folder)
        .bind(seq)
        .fetch_optional(conn)
        .await
}

/// An entry with what its file looked like.
#[derive(Debug, Clone)]
pub(crate) struct Indexed {
    pub entry: Entry,
    /// [`Stat::signature`] of the file when it was read.
    pub disk: Option<String>,
    pub checked_ms: i64,
}

impl Indexed {
    /// The hash of a live file.
    pub(crate) fn file_hash(&self) -> Option<&str> {
        match (&self.entry.kind, &self.entry.content) {
            (EntryKind::File, Some(content)) => Some(&content.hash),
            _ => None,
        }
    }

    /// Whether the file which looks like `stat` is surely the one which was read.
    pub(crate) fn read_as(&self, stat: &Stat) -> bool {
        self.disk.as_deref() == Some(stat.signature.as_str())
            && self.checked_ms >= stat.changed_ms.saturating_add(RACY_MS)
    }
}

// The server records no `Unknown`: it is only what an app reads from a later server.
fn kind_text(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::File => "file",
        EntryKind::Dir => "dir",
        EntryKind::Deleted | EntryKind::Unknown => "deleted",
    }
}

pub(crate) fn via_text(via: Via) -> &'static str {
    match via {
        Via::Device => "device",
        Via::Share | Via::Unknown => "share",
    }
}

fn author_of(row: &SqliteRow) -> Result<Author, sqlx::Error> {
    let via: String = row.try_get("via")?;
    Ok(Author {
        device: row.try_get("device")?,
        device_id: row.try_get("device_id")?,
        user: row.try_get("login")?,
        via: if via == "share" {
            Via::Share
        } else {
            Via::Device
        },
    })
}

fn content_of(row: &SqliteRow) -> Result<Option<Content>, sqlx::Error> {
    let Some(hash) = row.try_get::<Option<String>, _>("hash")? else {
        return Ok(None);
    };
    Ok(Some(Content {
        hash,
        size: row.try_get::<i64, _>("size")? as u64,
        executable: row.try_get("executable")?,
        mode: row.try_get("mode")?,
        modified_ms: row.try_get("modified_ms")?,
        edited_ms: row.try_get("edited_ms")?,
    }))
}

fn indexed(row: &SqliteRow) -> Result<Indexed, sqlx::Error> {
    let kind: String = row.try_get("kind")?;
    let kind = match kind.as_str() {
        "file" => EntryKind::File,
        "dir" => EntryKind::Dir,
        _ => EntryKind::Deleted,
    };
    Ok(Indexed {
        entry: Entry {
            path: row.try_get("path")?,
            kind,
            content: content_of(row)?,
            version: row.try_get("version")?,
            seq: row.try_get::<i64, _>("seq")? as u64,
            at_ms: row.try_get("at_ms")?,
            author: author_of(row)?,
        },
        disk: row.try_get("disk")?,
        checked_ms: row.try_get("checked_ms")?,
    })
}

pub(crate) async fn entry(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
) -> Result<Option<Indexed>, sqlx::Error> {
    sqlx::query("SELECT * FROM entries WHERE folder = ? AND path = ?")
        .bind(folder)
        .bind(path)
        .fetch_optional(conn)
        .await?
        .map(|row| indexed(&row))
        .transpose()
}

/// Every entry which is not a deletion record.
pub(crate) async fn live(
    conn: &mut SqliteConnection,
    folder: &str,
) -> Result<BTreeMap<String, Indexed>, sqlx::Error> {
    sqlx::query("SELECT * FROM entries WHERE folder = ? AND kind != 'deleted'")
        .bind(folder)
        .fetch_all(conn)
        .await?
        .iter()
        .map(|row| indexed(row).map(|i| (i.entry.path.clone(), i)))
        .collect()
}

pub(crate) async fn changes(
    conn: &mut SqliteConnection,
    folder: &str,
    since: u64,
    limit: usize,
) -> Result<Vec<Entry>, sqlx::Error> {
    sqlx::query("SELECT * FROM entries WHERE folder = ? AND seq > ? ORDER BY seq LIMIT ?")
        .bind(folder)
        .bind(i64::try_from(since).unwrap_or(i64::MAX))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(conn)
        .await?
        .iter()
        .map(|row| indexed(row).map(|i| i.entry))
        .collect()
}

/// The number and the bytes of the files.
pub(crate) async fn totals(
    conn: &mut SqliteConnection,
    folder: &str,
) -> Result<(u64, u64), sqlx::Error> {
    let row = sqlx::query(
        "SELECT COUNT(*) AS files, COALESCE(SUM(size), 0) AS bytes FROM entries
         WHERE folder = ? AND kind = 'file'",
    )
    .bind(folder)
    .fetch_one(conn)
    .await?;
    Ok((
        row.try_get::<i64, _>("files")? as u64,
        row.try_get::<i64, _>("bytes")? as u64,
    ))
}

pub(crate) async fn has_children(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
) -> Result<bool, sqlx::Error> {
    // '0' follows '/': everything below `path`
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM entries
         WHERE folder = ? AND path > ? AND path < ? AND kind != 'deleted' LIMIT 1",
    )
    .bind(folder)
    .bind(format!("{path}/"))
    .bind(format!("{path}0"))
    .fetch_optional(conn)
    .await?;
    Ok(found.is_some())
}

/// Whether a file is where a folder above `path` should be.
pub(crate) async fn file_above(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
) -> Result<bool, sqlx::Error> {
    for dir in names::ancestors(path) {
        if entry(conn, folder, dir)
            .await?
            .is_some_and(|i| i.entry.kind == EntryKind::File)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a name differing only by case is there, at the path or above it.
pub(crate) async fn clashes(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
) -> Result<bool, sqlx::Error> {
    for wanted in names::ancestors(path).chain([path]) {
        let found: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM entries
             WHERE folder = ? AND key = ? AND path != ? AND kind != 'deleted' LIMIT 1",
        )
        .bind(folder)
        .bind(names::path_key(wanted))
        .bind(wanted)
        .fetch_optional(&mut *conn)
        .await?;
        if found.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Records a new state of a path, with its position, its version and its place in the history.
/// `seen`: the file on the share and when it was looked at. Call it in a transaction.
pub(crate) async fn record(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
    kind: EntryKind,
    content: Option<&Content>,
    log: &mut Log,
    seen: Option<(&Stat, i64)>,
) -> Result<Entry, sqlx::Error> {
    let was = entry(conn, folder, path).await?.map(|i| i.entry);
    // Also notes that changes of an older server, in no entry, come before this one (see the
    // migration which adds the columns). The right sides see the row as it was.
    let seq: i64 = sqlx::query_scalar(
        "UPDATE folders SET
             history_gap = CASE WHEN seq > history_seq THEN
                 (SELECT COALESCE(MAX(n), 0) FROM changes
                  WHERE folder = folders.id AND part_of IS NULL)
                 ELSE history_gap END,
             seq = seq + 1,
             history_seq = seq + 1
         WHERE id = ? RETURNING seq",
    )
    .bind(folder)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query("INSERT INTO positions (folder, seq, nonce) VALUES (?, ?, ?)")
        .bind(folder)
        .bind(seq)
        .bind(new_id())
        .execute(&mut *conn)
        .await?;
    let by = &log.by;
    let new = Entry {
        path: path.to_owned(),
        kind,
        content: content.cloned(),
        version: new_id(),
        seq: seq as u64,
        at_ms: now_ms(),
        author: by.clone(),
    };
    sqlx::query(
        "INSERT OR REPLACE INTO entries (folder, path, key, kind, hash, size, executable,
             modified_ms, edited_ms, version, seq, at_ms, device, login, via, disk, checked_ms,
             maker, device_id, mode)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(folder)
    .bind(path)
    .bind(names::path_key(path))
    .bind(kind_text(kind))
    .bind(content.map(|c| c.hash.as_str()))
    .bind(content.map(|c| c.size as i64))
    .bind(content.map(|c| c.executable))
    .bind(content.map(|c| c.modified_ms))
    .bind(content.and_then(|c| c.edited_ms))
    .bind(&new.version)
    .bind(seq)
    .bind(new.at_ms)
    .bind(&by.device)
    .bind(&by.user)
    .bind(via_text(by.via))
    .bind(seen.map(|(stat, _)| stat.signature.as_str()))
    .bind(seen.map(|(_, at)| at).unwrap_or_default())
    .bind(log.maker())
    .bind(&by.device_id)
    .bind(content.and_then(|c| c.mode))
    .execute(&mut *conn)
    .await?;
    add_version(conn, folder, path, &new.version, content, by, false).await?;
    log.note(conn, folder, was, &new).await?;
    Ok(new)
}

/// Records what the file of an entry looks like now (its content is the same).
pub(crate) async fn seen(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
    stat: &Stat,
    checked_ms: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE entries SET disk = ?, checked_ms = ? WHERE folder = ? AND path = ?")
        .bind(&stat.signature)
        .bind(checked_ms)
        .bind(folder)
        .bind(path)
        .execute(conn)
        .await?;
    Ok(())
}

/// Records the folders above a path which are not recorded yet. False: a file is in the way.
pub(crate) async fn make_parents(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
    log: &mut Log,
) -> Result<bool, sqlx::Error> {
    for dir in names::ancestors(path) {
        match entry(conn, folder, dir).await?.map(|i| i.entry.kind) {
            Some(EntryKind::Dir) => {}
            Some(EntryKind::File | EntryKind::Unknown) => return Ok(false),
            Some(EntryKind::Deleted) | None => {
                record(conn, folder, dir, EntryKind::Dir, None, log, None).await?;
            }
        }
    }
    Ok(true)
}

async fn add_version(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
    version: &str,
    content: Option<&Content>,
    by: &Author,
    lost: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO versions (folder, path, version, hash, size, executable, modified_ms,
             edited_ms, at_ms, device, login, via, lost, device_id, mode)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(folder)
    .bind(path)
    .bind(version)
    .bind(content.map(|c| c.hash.as_str()))
    .bind(content.map(|c| c.size as i64))
    .bind(content.map(|c| c.executable))
    .bind(content.map(|c| c.modified_ms))
    .bind(content.and_then(|c| c.edited_ms))
    .bind(now_ms())
    .bind(&by.device)
    .bind(&by.user)
    .bind(via_text(by.via))
    .bind(lost)
    .bind(&by.device_id)
    .bind(content.and_then(|c| c.mode))
    .execute(conn)
    .await?;
    Ok(())
}

/// Records content in the history of a path without making it current.
pub(crate) async fn keep_version(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
    content: &Content,
    by: &Author,
) -> Result<(), sqlx::Error> {
    let marked =
        sqlx::query("UPDATE versions SET lost = 1 WHERE folder = ? AND path = ? AND hash = ?")
            .bind(folder)
            .bind(path)
            .bind(&content.hash)
            .execute(&mut *conn)
            .await?
            .rows_affected();
    if marked == 0 {
        add_version(conn, folder, path, &new_id(), Some(content), by, true).await?;
    }
    Ok(())
}

/// The version which has a content which a device sent and keeps, while the file has it merged with another's: made
/// when there is none.
pub(crate) async fn sent_version(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
    content: &Content,
    by: &Author,
) -> Result<String, sqlx::Error> {
    let there: Option<String> = sqlx::query_scalar(
        "SELECT version FROM versions WHERE folder = ? AND path = ? AND hash = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(folder)
    .bind(path)
    .bind(&content.hash)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(version) = there {
        return Ok(version);
    }
    let version = new_id();
    add_version(conn, folder, path, &version, Some(content), by, false).await?;
    Ok(version)
}

/// The version was replaced by a change which was not based on it.
pub(crate) async fn mark_lost(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
    version: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE versions SET lost = 1 WHERE folder = ? AND path = ? AND version = ?")
        .bind(folder)
        .bind(path)
        .bind(version)
        .execute(conn)
        .await?;
    Ok(())
}

/// The newest first, each with its place in the history: those before `before`, at most `limit`.
pub(crate) async fn versions(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
    before: i64,
    limit: usize,
) -> Result<Vec<(i64, Version)>, sqlx::Error> {
    sqlx::query(
        "SELECT * FROM versions WHERE folder = ? AND path = ? AND id < ? ORDER BY id DESC LIMIT ?",
    )
    .bind(folder)
    .bind(path)
    .bind(before)
    .bind(i64::try_from(limit).unwrap_or(i64::MAX))
    .fetch_all(conn)
    .await?
    .iter()
    .map(|row| {
        let version = Version {
            version: row.try_get("version")?,
            content: content_of(row)?,
            at_ms: row.try_get("at_ms")?,
            author: author_of(row)?,
            current: false,
        };
        Ok((row.try_get("id")?, version))
    })
    .collect()
}

pub(crate) async fn version_content(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
    version: &str,
) -> Result<Option<Content>, sqlx::Error> {
    let row =
        sqlx::query("SELECT * FROM versions WHERE folder = ? AND path = ? AND version = ? LIMIT 1")
            .bind(folder)
            .bind(path)
            .bind(version)
            .fetch_optional(conn)
            .await?;
    match row {
        Some(row) => content_of(&row),
        None => Ok(None),
    }
}

fn conflict_of(row: &SqliteRow) -> Result<Conflict, sqlx::Error> {
    let content = content_of(row)?.ok_or_else(|| sqlx::Error::ColumnNotFound("hash".into()))?;
    Ok(Conflict {
        id: row.try_get("id")?,
        path: row.try_get("path")?,
        content,
        author: author_of(row)?,
        at_ms: row.try_get("at_ms")?,
        current: None,
    })
}

pub(crate) async fn conflicts(
    conn: &mut SqliteConnection,
    folder: &str,
) -> Result<Vec<Conflict>, sqlx::Error> {
    sqlx::query("SELECT * FROM conflicts WHERE folder = ? ORDER BY at_ms, id")
        .bind(folder)
        .fetch_all(conn)
        .await?
        .iter()
        .map(conflict_of)
        .collect()
}

pub(crate) async fn conflict(
    conn: &mut SqliteConnection,
    folder: &str,
    id: &str,
) -> Result<Option<Conflict>, sqlx::Error> {
    sqlx::query("SELECT * FROM conflicts WHERE folder = ? AND id = ?")
        .bind(folder)
        .bind(id)
        .fetch_optional(conn)
        .await?
        .map(|row| conflict_of(&row))
        .transpose()
}

/// Keeps a content waiting for a person, once: the id of the conflict.
pub(crate) async fn add_conflict(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
    content: &Content,
    by: &Author,
) -> Result<String, sqlx::Error> {
    let known: Option<String> =
        sqlx::query_scalar("SELECT id FROM conflicts WHERE folder = ? AND path = ? AND hash = ?")
            .bind(folder)
            .bind(path)
            .bind(&content.hash)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(id) = known {
        return Ok(id);
    }
    keep_version(conn, folder, path, content, by).await?;
    let id = new_id();
    sqlx::query(
        "INSERT INTO conflicts (id, folder, path, hash, size, executable, modified_ms, edited_ms,
             at_ms, device, login, via, device_id, mode)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(folder)
    .bind(path)
    .bind(&content.hash)
    .bind(content.size as i64)
    .bind(content.executable)
    .bind(content.modified_ms)
    .bind(content.edited_ms)
    .bind(now_ms())
    .bind(&by.device)
    .bind(&by.user)
    .bind(via_text(by.via))
    .bind(&by.device_id)
    .bind(content.mode)
    .execute(conn)
    .await?;
    Ok(id)
}

pub(crate) async fn remove_conflict(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM conflicts WHERE id = ?")
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) async fn conflict_count(
    conn: &mut SqliteConnection,
    folder: &str,
) -> Result<u64, sqlx::Error> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM conflicts WHERE folder = ?")
        .bind(folder)
        .fetch_one(conn)
        .await?;
    Ok(count as u64)
}

pub(crate) async fn kept(
    conn: &mut SqliteConnection,
    folder: &str,
) -> Result<HashSet<String>, sqlx::Error> {
    let paths: Vec<String> = sqlx::query_scalar("SELECT path FROM kept WHERE folder = ?")
        .bind(folder)
        .fetch_all(conn)
        .await?;
    Ok(paths.into_iter().collect())
}

pub(crate) async fn keep_folder(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT OR IGNORE INTO kept (folder, path) VALUES (?, ?)")
        .bind(folder)
        .bind(path)
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) async fn forget_kept(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM kept WHERE folder = ? AND path = ?")
        .bind(folder)
        .bind(path)
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) async fn add_watcher(
    conn: &mut SqliteConnection,
    folder: &str,
    device: &str,
    login: &str,
    since: u64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT OR REPLACE INTO watchers (folder, device, login, since, seen_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(folder)
    .bind(device)
    .bind(login)
    .bind(i64::try_from(since).unwrap_or(i64::MAX))
    .bind(now_ms())
    .execute(conn)
    .await?;
    Ok(())
}

/// (device, login) of the devices which asked for the folder's changes since `newer_than`.
pub(crate) async fn watchers(
    conn: &mut SqliteConnection,
    folder: &str,
    newer_than: i64,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query("SELECT device, login FROM watchers WHERE folder = ? AND seen_at >= ?")
        .bind(folder)
        .bind(newer_than)
        .fetch_all(conn)
        .await?
        .iter()
        .map(|row| Ok((row.try_get("device")?, row.try_get("login")?)))
        .collect()
}

pub(crate) async fn add_undo(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
    found: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT OR REPLACE INTO undos (folder, path, found) VALUES (?, ?, ?)")
        .bind(folder)
        .bind(path)
        .bind(found)
        .execute(conn)
        .await?;
    Ok(())
}

/// (path, found) of a folder's unfinished undo, by path.
pub(crate) async fn undos(
    conn: &mut SqliteConnection,
    folder: &str,
) -> Result<Vec<(String, Option<String>)>, sqlx::Error> {
    sqlx::query("SELECT path, found FROM undos WHERE folder = ? ORDER BY path")
        .bind(folder)
        .fetch_all(conn)
        .await?
        .iter()
        .map(|row| Ok((row.try_get("path")?, row.try_get("found")?)))
        .collect()
}

pub(crate) async fn remove_undo(
    conn: &mut SqliteConnection,
    folder: &str,
    path: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM undos WHERE folder = ? AND path = ?")
        .bind(folder)
        .bind(path)
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) async fn clear_undos(
    conn: &mut SqliteConnection,
    folder: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM undos WHERE folder = ?")
        .bind(folder)
        .execute(conn)
        .await?;
    Ok(())
}

/// What the waiting large change of the share held when it was first seen. None: none waits.
pub(crate) async fn first_seen(
    conn: &mut SqliteConnection,
    folder: &str,
) -> Result<Option<FirstSeen>, sqlx::Error> {
    let waiting: Option<bool> = sqlx::query_scalar("SELECT waiting FROM folders WHERE id = ?")
        .bind(folder)
        .fetch_optional(&mut *conn)
        .await?;
    if waiting != Some(true) {
        return Ok(None);
    }
    let mut first = FirstSeen::default();
    let rows = sqlx::query("SELECT path, added, hash FROM waiting_paths WHERE folder = ?")
        .bind(folder)
        .fetch_all(conn)
        .await?;
    for row in rows {
        let path: String = row.try_get("path")?;
        if row.try_get("added")? {
            first.added.insert(path, row.try_get("hash")?);
        } else {
            first.deleted.insert(path);
        }
    }
    Ok(Some(first))
}

pub(crate) async fn set_first_seen(
    conn: &mut SqliteConnection,
    folder: &str,
    first: &FirstSeen,
) -> Result<(), sqlx::Error> {
    forget_first_seen(conn, folder).await?;
    let mut tx = write(conn).await?;
    let added = first.added.iter().map(|(path, hash)| (path, true, hash));
    let none = None;
    let deleted = first.deleted.iter().map(|path| (path, false, &none));
    for (path, added, hash) in added.chain(deleted) {
        sqlx::query("INSERT INTO waiting_paths (folder, path, added, hash) VALUES (?, ?, ?, ?)")
            .bind(folder)
            .bind(path)
            .bind(added)
            .bind(hash)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("UPDATE folders SET waiting = 1 WHERE id = ?")
        .bind(folder)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// The large change was answered, or is no more.
pub(crate) async fn forget_first_seen(
    conn: &mut SqliteConnection,
    folder: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = write(conn).await?;
    sqlx::query("UPDATE folders SET waiting = 0 WHERE id = ?")
        .bind(folder)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM waiting_paths WHERE folder = ?")
        .bind(folder)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// A file taken off the share (or about to be).
#[derive(Debug, Clone)]
pub(crate) struct Aside {
    pub id: String,
    pub folder: String,
    pub path: String,
    /// What it held as far as the index knows, or when it was last looked at.
    pub hash: String,
    pub at_ms: i64,
    /// [`Stat::signature`] when it was last looked at.
    pub disk: Option<String>,
}

pub(crate) async fn add_aside(
    conn: &mut SqliteConnection,
    aside: &Aside,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO asides (id, folder, path, hash, at_ms) VALUES (?, ?, ?, ?, ?)")
        .bind(&aside.id)
        .bind(&aside.folder)
        .bind(&aside.path)
        .bind(&aside.hash)
        .bind(aside.at_ms)
        .execute(conn)
        .await?;
    Ok(())
}

/// Records what a file kept aside holds now.
pub(crate) async fn saw_aside(
    conn: &mut SqliteConnection,
    id: &str,
    hash: &str,
    disk: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE asides SET hash = ?, disk = ? WHERE id = ?")
        .bind(hash)
        .bind(disk)
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) async fn remove_aside(conn: &mut SqliteConnection, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM asides WHERE id = ?")
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Those made at or before `until`.
pub(crate) async fn asides(
    conn: &mut SqliteConnection,
    until: i64,
) -> Result<Vec<Aside>, sqlx::Error> {
    sqlx::query("SELECT * FROM asides WHERE at_ms <= ? ORDER BY at_ms, id")
        .bind(until)
        .fetch_all(conn)
        .await?
        .iter()
        .map(|row| {
            Ok(Aside {
                id: row.try_get("id")?,
                folder: row.try_get("folder")?,
                path: row.try_get("path")?,
                hash: row.try_get("hash")?,
                at_ms: row.try_get("at_ms")?,
                disk: row.try_get("disk")?,
            })
        })
        .collect()
}
