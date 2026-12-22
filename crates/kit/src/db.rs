//! Opening an app's SQLite database. The schema and its migrations stay with each app
//! (`sqlx::migrate!` reads the app's own `migrations/`).

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

/// Opens the database (creates it when missing) the way every app does: WAL, `synchronous=NORMAL`,
/// foreign keys on, a 10-second busy timeout, and at most 8 connections. Migrations are the
/// caller's.
pub async fn open(path: &Path) -> Result<SqlitePool, sqlx::Error> {
    open_with_synchronous(path, SqliteSynchronous::Normal).await
}

/// Use a durable WAL commit before making changes on a separate filesystem.
pub async fn open_durable(path: &Path) -> Result<SqlitePool, sqlx::Error> {
    open_with_synchronous(path, SqliteSynchronous::Full).await
}

async fn open_with_synchronous(
    path: &Path,
    synchronous: SqliteSynchronous,
) -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::from_str("sqlite://")?
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(synchronous)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(10));
    SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn opens_a_new_database_with_the_shared_settings() {
        let dir = std::env::temp_dir().join(format!("server-kit-db-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.db");
        let pool = open(&path).await.unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(fk, 1);
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
