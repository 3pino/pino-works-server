//! SQLite の接続と、ID・時刻の生成。

use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use offsave_core::Ms;
use sqlx::SqlitePool;
use ulid::{Generator, Ulid};

/// Opens the DB (server-kit's settings) and applies offsave's migrations.
pub async fn connect(path: &Path) -> Result<SqlitePool, sqlx::Error> {
    let pool = server_kit::db::open(path).await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

/// 同じミリ秒の中でも順番が保たれる ULID（イベントの並べ替えに使う）。
pub fn new_id() -> String {
    static GENERATOR: OnceLock<Mutex<Generator>> = OnceLock::new();
    let mut g = GENERATOR
        .get_or_init(|| Mutex::new(Generator::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    g.generate().unwrap_or_else(|_| Ulid::new()).to_string()
}

pub fn now_ms() -> Ms {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as Ms)
        .unwrap_or_default()
}
