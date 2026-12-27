//! The history as a person reads it: one entry for what a device sent, or what was read from the
//! share, close in time, and one for each thing a person chose or took back. An entry holds, for
//! each path it changed, its state before the first change and after the last. What an entry did,
//! and what taking it back does, is in `pinohub_sync_protocol::history`.
//!
//! A large send of a device is also kept by itself, beside the entry which holds it: the devices
//! are told send by send, and taking one back returns to right before it.

use std::collections::btree_map::Entry as Slot;
use std::collections::{BTreeMap, HashSet};

use pinohub_sync_protocol::history::{self, Item, Summary};
use pinohub_sync_protocol::{Author, Change, ChangeKind, Entry, Via};
use serde::de::DeserializeOwned;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};

use crate::aside::share_author;
use crate::db;

/// Who records a change, and in which entry of the history it goes.
pub(crate) struct Log {
    /// The author of what is recorded.
    pub by: Author,
    /// None: the change is not listed.
    kind: Option<ChangeKind>,
    /// The id of the device; empty: none, or not known.
    device: String,
    target_ms: Option<i64>,
    /// The entry (its row and id), once something was recorded.
    at: Option<(i64, String)>,
    /// Whether what is recorded is also kept by itself: a send which may be large.
    by_itself: bool,
    /// The row and id of that.
    send: Option<(i64, String)>,
}

impl Log {
    pub(crate) fn new(kind: ChangeKind, device: Option<&str>, by: Author) -> Self {
        Self {
            by,
            kind: Some(kind),
            device: device.unwrap_or_default().to_owned(),
            target_ms: None,
            at: None,
            by_itself: false,
            send: None,
        }
    }

    /// What is written to the share itself.
    pub(crate) fn share() -> Self {
        Self::new(ChangeKind::Share, None, share_author())
    }

    /// For records which are not part of the history.
    pub(crate) fn unlisted() -> Self {
        Self {
            kind: None,
            ..Self::share()
        }
    }

    /// What a device sends is kept by itself too, when it may be large. [`Log::finish`] after it.
    pub(crate) fn keeping_send(mut self, may_be_large: bool) -> Self {
        self.by_itself = may_be_large;
        self
    }

    /// The change takes back an entry which was made at `target_ms`.
    pub(crate) fn taking_back(mut self, target_ms: i64) -> Self {
        self.target_ms = Some(target_ms);
        self
    }

    /// The device which has what is recorded: the one which sent it. What a person chose or took
    /// back is not on the device which asked yet.
    pub(crate) fn maker(&self) -> Option<&str> {
        let sent = self.kind == Some(ChangeKind::Sync) && !self.device.is_empty();
        sent.then_some(self.device.as_str())
    }

    /// Adds a new state of a path to the history. `was`: what was there. Call it in the
    /// transaction which records the state.
    pub(crate) async fn note(
        &mut self,
        conn: &mut SqliteConnection,
        folder: &str,
        was: Option<Entry>,
        became: &Entry,
    ) -> Result<(), sqlx::Error> {
        let Some(kind) = self.kind else {
            return Ok(());
        };
        let n = self.entry(conn, folder, kind).await?;
        add(conn, n, was.clone(), became).await?;
        if self.by_itself {
            let send = self.send_row(conn, folder, n).await?;
            add(conn, send, was, became).await?;
        }
        Ok(())
    }

    /// The row of the entry which the change goes into, marked as added to now.
    async fn entry(
        &mut self,
        conn: &mut SqliteConnection,
        folder: &str,
        kind: ChangeKind,
    ) -> Result<i64, sqlx::Error> {
        let now = db::now_ms();
        if let Some((n, id)) = &self.at
            // it is not there when the transaction which made it was not committed
            && touch(conn, *n, id, now).await?
        {
            return Ok(*n);
        }
        // one which changes of no entry follow is not added to
        let last = sqlx::query(
            "SELECT n, id, kind, device, at_ms, reverted FROM changes
             WHERE folder = ? AND part_of IS NULL
             AND n > (SELECT history_gap FROM folders WHERE id = ?)
             ORDER BY n DESC LIMIT 1",
        )
        .bind(folder)
        .bind(folder)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(last) = last {
            let device: String = last.try_get("device")?;
            let appends = history::appends(
                kind,
                kind_of(&last.try_get::<String, _>("kind")?),
                !self.device.is_empty() && device == self.device,
                now - last.try_get::<i64, _>("at_ms")?,
                last.try_get("reverted")?,
            );
            let (n, id): (i64, String) = (last.try_get("n")?, last.try_get("id")?);
            if appends && touch(conn, n, &id, now).await? {
                self.at = Some((n, id));
                return Ok(n);
            }
        }
        let (n, id) = self.insert(conn, folder, None, kind, now).await?;
        self.at = Some((n, id));
        Ok(n)
    }

    /// The row which keeps this send by itself, in the entry at row `entry`.
    async fn send_row(
        &mut self,
        conn: &mut SqliteConnection,
        folder: &str,
        entry: i64,
    ) -> Result<i64, sqlx::Error> {
        let now = db::now_ms();
        if let Some((n, id)) = &self.send
            && touch(conn, *n, id, now).await?
        {
            return Ok(*n);
        }
        let kind = ChangeKind::Sync;
        let (n, id) = self.insert(conn, folder, Some(entry), kind, now).await?;
        self.send = Some((n, id));
        Ok(n)
    }

    async fn insert(
        &self,
        conn: &mut SqliteConnection,
        folder: &str,
        part_of: Option<i64>,
        kind: ChangeKind,
        now: i64,
    ) -> Result<(i64, String), sqlx::Error> {
        let id = db::new_id();
        let n: i64 = sqlx::query_scalar(
            "INSERT INTO changes
             (id, folder, part_of, kind, device, name, login, via, at_ms, target_ms)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING n",
        )
        .bind(&id)
        .bind(folder)
        .bind(part_of)
        .bind(kind_text(kind))
        .bind(&self.device)
        .bind(&self.by.device)
        .bind(&self.by.user)
        .bind(db::via_text(self.by.via))
        .bind(now)
        .bind(self.target_ms)
        .fetch_one(conn)
        .await?;
        Ok((n, id))
    }

    /// Ends a send: what it did is kept by itself only when that is large. One which did not get
    /// here (the server was stopped) stays, and counts as what it had done.
    pub(crate) async fn finish(&mut self, conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
        let Some((n, id)) = self.send.take() else {
            return Ok(());
        };
        let mut tx = db::write(conn).await?;
        let summary = history::summary(&items(&mut tx, n).await?);
        if summary.large {
            sqlx::query("UPDATE changes SET summary = ?, large = 1 WHERE n = ? AND id = ?")
                .bind(to_json(&summary)?)
                .bind(n)
                .bind(&id)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query(
                "DELETE FROM change_items
                 WHERE change_n = (SELECT n FROM changes WHERE n = ? AND id = ?)",
            )
            .bind(n)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM changes WHERE n = ? AND id = ?")
                .bind(n)
                .bind(&id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await
    }
}

/// Adds a new state of a path to a row of the history.
async fn add(
    conn: &mut SqliteConnection,
    n: i64,
    was: Option<Entry>,
    became: &Entry,
) -> Result<(), sqlx::Error> {
    let old: Option<String> =
        sqlx::query_scalar("SELECT item FROM change_items WHERE change_n = ? AND path = ?")
            .bind(n)
            .bind(&became.path)
            .fetch_optional(&mut *conn)
            .await?;
    let item = match old {
        Some(old) => {
            let mut item: Item = from_json(&old)?;
            item.then(became.clone());
            item
        }
        None => Item::new(was.filter(Entry::is_live), became.clone()),
    };
    sqlx::query("INSERT OR REPLACE INTO change_items (change_n, path, item) VALUES (?, ?, ?)")
        .bind(n)
        .bind(&became.path)
        .bind(to_json(&item)?)
        .execute(conn)
        .await?;
    Ok(())
}

/// Marks an entry as added to. False: it is not there.
async fn touch(
    conn: &mut SqliteConnection,
    n: i64,
    id: &str,
    now: i64,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE changes SET at_ms = ?, summary = NULL, large = NULL WHERE n = ? AND id = ?",
    )
    .bind(now)
    .bind(n)
    .bind(id)
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

fn kind_text(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Sync => "sync",
        ChangeKind::Share => "share",
        ChangeKind::Resolve => "resolve",
        ChangeKind::Version => "version",
        ChangeKind::Undo => "undo",
        ChangeKind::Point => "point",
        ChangeKind::File => "file",
        ChangeKind::Unknown => "unknown",
    }
}

fn kind_of(text: &str) -> ChangeKind {
    ChangeKind::from(text.to_owned())
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<String, sqlx::Error> {
    serde_json::to_string(value).map_err(|e| sqlx::Error::Encode(Box::new(e)))
}

fn from_json<T: DeserializeOwned>(text: &str) -> Result<T, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

/// An entry of the history, or a send kept by itself, as it is stored.
pub(crate) struct Record {
    pub n: i64,
    /// For a send: the row of the entry which holds it.
    pub part_of: Option<i64>,
    pub id: String,
    pub kind: ChangeKind,
    author: Author,
    pub at_ms: i64,
    target_ms: Option<i64>,
    summary: Option<Summary>,
    /// Whether changes which are in no entry were made after it.
    pub gap_after: bool,
}

impl Record {
    fn of(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let via: String = row.try_get("via")?;
        let summary: Option<String> = row.try_get("summary")?;
        Ok(Self {
            n: row.try_get("n")?,
            part_of: row.try_get("part_of")?,
            id: row.try_get("id")?,
            kind: kind_of(&row.try_get::<String, _>("kind")?),
            author: Author {
                device: row.try_get("name")?,
                user: row.try_get("login")?,
                via: if via == "share" {
                    Via::Share
                } else {
                    Via::Device
                },
            },
            at_ms: row.try_get("at_ms")?,
            target_ms: row.try_get("target_ms")?,
            summary: summary.as_deref().map(from_json).transpose()?,
            gap_after: false,
        })
    }

    /// What the list shows. None: it did nothing in the end, or its summary is not made.
    pub(crate) fn change(&self) -> Option<Change> {
        let summary = self.summary.as_ref().filter(|s| s.files > 0)?;
        Some(Change {
            id: self.id.clone(),
            kind: self.kind,
            author: self.author.clone(),
            at_ms: self.at_ms,
            counts: summary.counts,
            path: summary.path.clone(),
            files: summary.files,
            target_ms: self.target_ms,
            gap_after: self.gap_after,
        })
    }
}

/// Marks the entries which changes of no entry follow: an older server recorded them, and the
/// folder cannot be put back to right after such an entry.
async fn mark_gap(
    conn: &mut SqliteConnection,
    folder: &str,
    records: &mut [Record],
) -> Result<(), sqlx::Error> {
    // the second half: changes since this server recorded one
    let gap: Option<i64> = sqlx::query_scalar(
        "SELECT CASE WHEN seq > history_seq THEN
             (SELECT COALESCE(MAX(n), 0) FROM changes
              WHERE folder = folders.id AND part_of IS NULL)
         ELSE history_gap END
         FROM folders WHERE id = ?",
    )
    .bind(folder)
    .fetch_optional(conn)
    .await?;
    let gap = gap.unwrap_or_default();
    for record in records {
        record.gap_after = record.part_of.is_none() && record.n <= gap;
    }
    Ok(())
}

/// Makes the summaries which are not made. In one transaction, so that none is stored over a later
/// change of its entry.
async fn summarise(conn: &mut SqliteConnection, records: &mut [Record]) -> Result<(), sqlx::Error> {
    if records.iter().all(|r| r.summary.is_some()) {
        return Ok(());
    }
    let mut tx = db::write(conn).await?;
    for record in records.iter_mut().filter(|r| r.summary.is_none()) {
        let summary = history::summary(&items(&mut tx, record.n).await?);
        sqlx::query("UPDATE changes SET summary = ?, large = ? WHERE n = ?")
            .bind(to_json(&summary)?)
            .bind(summary.large)
            .bind(record.n)
            .execute(&mut *tx)
            .await?;
        record.summary = Some(summary);
    }
    tx.commit().await
}

pub(crate) async fn record(
    conn: &mut SqliteConnection,
    folder: &str,
    id: &str,
) -> Result<Option<Record>, sqlx::Error> {
    let found = sqlx::query("SELECT * FROM changes WHERE folder = ? AND id = ?")
        .bind(folder)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(row) = found else {
        return Ok(None);
    };
    let mut records = [Record::of(&row)?];
    summarise(conn, &mut records).await?;
    mark_gap(conn, folder, &mut records).await?;
    let [record] = records;
    Ok(Some(record))
}

/// The newest entries before the row `before`, at most `size`, and whether there are more.
pub(crate) async fn page(
    conn: &mut SqliteConnection,
    folder: &str,
    mut before: i64,
    size: usize,
) -> Result<(Vec<Change>, bool), sqlx::Error> {
    let mut found = Vec::new();
    loop {
        let rows = sqlx::query(
            "SELECT * FROM changes WHERE folder = ? AND n < ? AND part_of IS NULL
             ORDER BY n DESC LIMIT ?",
        )
        .bind(folder)
        .bind(before)
        .bind(i64::try_from(size + 1).unwrap_or(i64::MAX))
        .fetch_all(&mut *conn)
        .await?;
        let read = rows.len();
        let mut records: Vec<Record> = rows.iter().map(Record::of).collect::<Result<_, _>>()?;
        summarise(conn, &mut records).await?;
        mark_gap(conn, folder, &mut records).await?;
        found.extend(records.iter().filter_map(Record::change));
        match records.last() {
            Some(last) if read > size && found.len() <= size => before = last.n,
            _ => break,
        }
    }
    let more = found.len() > size;
    found.truncate(size);
    Ok((found, more))
}

/// What is told to the devices: the recent large sends, large entries of the share and of
/// restores, and entries of a device which are large as a whole while none of their sends is.
/// Without those which were taken back.
pub(crate) async fn large(
    conn: &mut SqliteConnection,
    folder: &str,
) -> Result<Vec<Change>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT * FROM changes WHERE folder = ? AND at_ms >= ? AND reverted = 0
         AND (large IS NULL OR large = 1) ORDER BY n DESC",
    )
    .bind(folder)
    .bind(db::now_ms().saturating_sub(history::NOTICE_MS))
    .fetch_all(&mut *conn)
    .await?;
    let mut records: Vec<Record> = rows.iter().map(Record::of).collect::<Result<_, _>>()?;
    summarise(conn, &mut records).await?;
    // every large send, also an old one or one taken back: the entry which holds it is not told
    let rows = sqlx::query(
        "SELECT * FROM changes WHERE folder = ? AND part_of IS NOT NULL
         AND (large IS NULL OR large = 1)",
    )
    .bind(folder)
    .fetch_all(&mut *conn)
    .await?;
    let mut sends: Vec<Record> = rows.iter().map(Record::of).collect::<Result<_, _>>()?;
    summarise(conn, &mut sends).await?;
    let large = |r: &Record| r.summary.as_ref().is_some_and(|s| s.large);
    let sent: HashSet<i64> = sends
        .iter()
        .filter(|r| large(r))
        .filter_map(|r| r.part_of)
        .collect();
    Ok(records
        .iter()
        .filter(|r| r.part_of.is_some() || history::told(r.kind, sent.contains(&r.n)))
        .filter(|r| large(r))
        .filter_map(Record::change)
        .collect())
}

/// What an entry did to each of its paths.
pub(crate) async fn items(conn: &mut SqliteConnection, n: i64) -> Result<Vec<Item>, sqlx::Error> {
    let items: Vec<String> =
        sqlx::query_scalar("SELECT item FROM change_items WHERE change_n = ? ORDER BY path")
            .bind(n)
            .fetch_all(conn)
            .await?;
    items.iter().map(|item| from_json(item)).collect()
}

/// For each path changed after the entry at row `n`, what the first such entry did to it.
pub(crate) async fn items_after(
    conn: &mut SqliteConnection,
    folder: &str,
    n: i64,
) -> Result<Vec<Item>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT i.path AS path, i.item AS item FROM changes c
         JOIN change_items i ON i.change_n = c.n
         WHERE c.folder = ? AND c.n > ? AND c.part_of IS NULL ORDER BY c.n",
    )
    .bind(folder)
    .bind(n)
    .fetch_all(conn)
    .await?;
    let mut first = BTreeMap::new();
    for row in rows {
        if let Slot::Vacant(slot) = first.entry(row.try_get::<String, _>("path")?) {
            let item: Item = from_json(&row.try_get::<String, _>("item")?)?;
            slot.insert(item);
        }
    }
    Ok(first.into_values().collect())
}

/// The entry or the send was taken back, and with an entry the sends which it holds.
pub(crate) async fn set_reverted(conn: &mut SqliteConnection, n: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE changes SET reverted = 1 WHERE n = ? OR part_of = ?")
        .bind(n)
        .bind(n)
        .execute(conn)
        .await?;
    Ok(())
}

/// The row of an entry, for the pages of the list.
pub(crate) async fn row_of(
    conn: &mut SqliteConnection,
    folder: &str,
    id: &str,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT n FROM changes WHERE folder = ? AND id = ?")
        .bind(folder)
        .bind(id)
        .fetch_optional(conn)
        .await
}
