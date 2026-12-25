//! SQLite, ids and time.

use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::SqlitePool;
use ulid::{Generator, Ulid};

/// Opens the DB (server-kit's settings) and applies pinohub's migrations.
///
/// Migrations of a newer version are ignored, so an older binary still starts after a rollback.
/// This relies on every migration only adding (CONTRIBUTING.md, "DB の移行").
pub async fn connect(path: &Path) -> Result<SqlitePool, sqlx::Error> {
    let pool = server_kit::db::open(path).await?;
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_ignore_missing(true);
    migrator.run(&pool).await?;
    Ok(pool)
}

/// A ULID that keeps its order within the same millisecond (clips are listed by id).
pub fn new_id() -> String {
    static GENERATOR: OnceLock<Mutex<Generator>> = OnceLock::new();
    let mut g = GENERATOR
        .get_or_init(|| Mutex::new(Generator::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    g.generate().unwrap_or_else(|_| Ulid::new()).to_string()
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}
