use std::collections::BTreeMap;

use offsave_core::Ms;
use offsave_core::intervals::{Segment, union_len};
use offsave_core::protocol::{PageSegment, PageUsage};
use sqlx::SqlitePool;

pub async fn insert_segments(
    pool: &SqlitePool,
    device_id: &str,
    user_id: &str,
    segments: &[Segment],
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    for s in segments {
        // 同じ開始の区間が再送されたら、終わりを延ばす
        sqlx::query(
            "INSERT INTO usage_segments (device_id, user_id, key, start, \"end\") VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(device_id, key, start) DO UPDATE SET \"end\" = MAX(\"end\", excluded.\"end\")",
        )
        .bind(device_id)
        .bind(user_id)
        .bind(&s.key)
        .bind(s.start)
        .bind(s.end)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// このデバイスに、`[lo, hi)` に重なる利用の記録があるか。
pub async fn used_between(pool: &SqlitePool, device_id: &str, lo: Ms, hi: Ms) -> Result<bool, sqlx::Error> {
    if lo >= hi {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM usage_segments WHERE device_id = ? AND \"end\" > ? AND start < ?)",
    )
    .bind(device_id)
    .bind(lo)
    .bind(hi)
    .fetch_one(pool)
    .await
}

pub async fn insert_pages(
    pool: &SqlitePool,
    device_id: &str,
    user_id: &str,
    pages: &[PageSegment],
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    for p in pages {
        // 同じ開始の区間が再送されたら、終わりを延ばす
        sqlx::query(
            "INSERT INTO page_segments (device_id, user_id, key, title, start, \"end\") VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(device_id, key, start) DO UPDATE SET \"end\" = MAX(\"end\", excluded.\"end\"), title = excluded.title",
        )
        .bind(device_id)
        .bind(user_id)
        .bind(&p.key)
        .bind(&p.title)
        .bind(p.start)
        .bind(p.end)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// `[lo, hi)` に重なる、このサイトのページ。題名ごとの秒数（同じ題名の重なりは 1 回だけ）。長い順。
pub async fn page_usage(
    pool: &SqlitePool,
    user_id: &str,
    key: &str,
    lo: Ms,
    hi: Ms,
) -> Result<Vec<PageUsage>, sqlx::Error> {
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT title, start, \"end\" FROM page_segments
         WHERE user_id = ? AND key = ? AND \"end\" > ? AND start < ?",
    )
    .bind(user_id)
    .bind(key)
    .bind(lo)
    .bind(hi)
    .fetch_all(pool)
    .await?;
    let mut by_title: BTreeMap<String, Vec<(Ms, Ms)>> = BTreeMap::new();
    for (title, start, end) in rows {
        by_title.entry(title).or_default().push((start, end));
    }
    let mut pages: Vec<PageUsage> = by_title
        .into_iter()
        .filter_map(|(title, ranges)| {
            let seconds = (union_len(ranges, lo, hi) / 1000) as u32;
            (seconds > 0).then_some(PageUsage { title, seconds })
        })
        .collect();
    pages.sort_by(|a, b| b.seconds.cmp(&a.seconds).then_with(|| a.title.cmp(&b.title)));
    Ok(pages)
}

pub async fn upsert_labels(
    pool: &SqlitePool,
    user_id: &str,
    labels: &[offsave_core::protocol::KeyLabel],
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    for l in labels {
        sqlx::query(
            "INSERT INTO app_labels (user_id, key, label) VALUES (?, ?, ?)
             ON CONFLICT(user_id, key) DO UPDATE SET label = excluded.label",
        )
        .bind(user_id)
        .bind(&l.key)
        .bind(&l.label)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

pub async fn labels_of_user(
    pool: &SqlitePool,
    user_id: &str,
) -> Result<Vec<offsave_core::protocol::KeyLabel>, sqlx::Error> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, label FROM app_labels WHERE user_id = ? ORDER BY key")
            .bind(user_id)
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(key, label)| offsave_core::protocol::KeyLabel { key, label })
        .collect())
}

/// 識別子の表示名（誰かのデバイスが送ってきたもの）。無ければ `None`。
pub async fn label_of_key(pool: &SqlitePool, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT label FROM app_labels WHERE key = ? AND label != '' ORDER BY label LIMIT 1")
        .bind(key)
        .fetch_optional(pool)
        .await
}

/// `[lo, hi)` に重なるユーザーの区間。`exclude_device` のものは除く。
pub async fn segments_of_user(
    pool: &SqlitePool,
    user_id: &str,
    exclude_device: Option<&str>,
    lo: Ms,
    hi: Ms,
) -> Result<Vec<Segment>, sqlx::Error> {
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT key, start, \"end\" FROM usage_segments
         WHERE user_id = ? AND \"end\" > ? AND start < ? AND (? IS NULL OR device_id <> ?)",
    )
    .bind(user_id)
    .bind(lo)
    .bind(hi)
    .bind(exclude_device)
    .bind(exclude_device)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(key, start, end)| Segment { key, start, end })
        .collect())
}
