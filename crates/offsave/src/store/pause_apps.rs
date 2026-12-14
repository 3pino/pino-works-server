//! 監視を一時停止するアプリ（Accessibility を拒むアプリ。決済アプリなど）の一覧。全員で 1 つ。

use sqlx::SqlitePool;

use crate::db::now_ms;

pub async fn list(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT key FROM pause_apps_shared ORDER BY key")
        .fetch_all(pool)
        .await
}

/// `add` を足し、`remove` を外す。実際に足したものと外したものを返す（すでにあるもの・無いものは数えない）。
pub async fn change(
    pool: &SqlitePool,
    author_id: &str,
    add: &[String],
    remove: &[String],
) -> Result<(Vec<String>, Vec<String>), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let now = now_ms();
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    for key in add {
        let r = sqlx::query(
            "INSERT OR IGNORE INTO pause_apps_shared (key, author_id, created_at) VALUES (?, ?, ?)",
        )
        .bind(key)
        .bind(author_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if r.rows_affected() > 0 {
            added.push(key.clone());
        }
    }
    for key in remove {
        let r = sqlx::query("DELETE FROM pause_apps_shared WHERE key = ?")
            .bind(key)
            .execute(&mut *tx)
            .await?;
        if r.rows_affected() > 0 {
            removed.push(key.clone());
        }
    }
    tx.commit().await?;
    Ok((added, removed))
}
