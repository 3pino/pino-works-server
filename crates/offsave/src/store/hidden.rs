//! 「今日の利用」で初めは隠すアプリ・サイトの一覧。全員で 1 つ。

use sqlx::SqlitePool;

use crate::db::now_ms;

pub async fn list(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT key FROM hidden_shared ORDER BY key")
        .fetch_all(pool)
        .await
}

/// `add` を足し（すでにあるものは、そのまま。和集合）、`remove` を外す。
pub async fn change(pool: &SqlitePool, author_id: &str, add: &[String], remove: &[String]) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let now = now_ms();
    for key in add {
        sqlx::query("INSERT OR IGNORE INTO hidden_shared (key, author_id, created_at) VALUES (?, ?, ?)")
            .bind(key)
            .bind(author_id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
    }
    for key in remove {
        sqlx::query("DELETE FROM hidden_shared WHERE key = ?")
            .bind(key)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}
