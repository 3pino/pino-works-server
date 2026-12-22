//! SQLite の接続と、ID・時刻の生成。

use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use disnans_shared::Timestamp;
use sqlx::SqlitePool;
use ulid::{Generator, Ulid};

/// DB を開き（なければ作り）、マイグレーションを適用する。
/// （開き方は server-kit のもの。他のアプリと同じ）
pub async fn connect(path: &Path) -> Result<SqlitePool, sqlx::Error> {
    open(path, true).await
}

/// For a library on the share: durable commits, and none of the original layout's metadata
/// backfills (they would change attachments that already have a place on disk).
pub(crate) async fn connect_mapped(path: &Path) -> Result<SqlitePool, sqlx::Error> {
    open(path, false).await
}

async fn open(path: &Path, backfill: bool) -> Result<SqlitePool, sqlx::Error> {
    let pool = if backfill {
        server_kit::db::open(path).await?
    } else {
        server_kit::db::open_durable(path).await?
    };

    let migrator = sqlx::migrate!("./migrations");
    // 移行で消えるものがあるかもしれないので、適用の前に DB をまるごと残す（data/backup/）
    // 同じ起動の中で一度残したら、その後の移行の前には残さない（残した時点は、この起動の変更より前）
    let mut backed_up = false;
    if has_pending_migrations(&pool, &migrator).await? {
        backup_before_migrate(&pool, path).await?;
        backed_up = true;
    }
    migrator.run(&pool).await?;
    if !backfill {
        return Ok(pool);
    }
    let mapped: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM files WHERE path IS NOT NULL)
                 OR EXISTS(SELECT 1 FROM attachment_publication)
                 OR EXISTS(SELECT 1 FROM shared_layout)",
    )
    .fetch_one(&pool)
    .await?;
    if mapped {
        return Err(sqlx::Error::Protocol(
            "This database uses mapped attachments; do not start it in legacy mode".into(),
        ));
    }
    // 既存の添付に別名を割り当てる（冪等。割り当てる行が無ければ何もしない）
    let assigned = crate::attachment_names::backfill(&pool).await?;
    if assigned > 0 {
        tracing::info!("添付の別名を {assigned} 件割り当てました");
    }
    // 投稿済みの添付を本文の埋め込みにし、初回投稿の時刻を入れる（冪等。変更が無ければ何もしない）
    let links_plan = crate::links::plan_backfill(&pool).await?;
    if !links_plan.is_empty() {
        if !backed_up {
            backup_before_migrate(&pool, path).await?;
            backed_up = true;
        }
        crate::links::apply_backfill(&pool, &links_plan).await?;
        tracing::info!(
            "本文の添付の埋め込みを {} 件足し、初回投稿の時刻を {} 件入れました",
            links_plan.bodies.len(),
            links_plan.first_posted
        );
    }
    // 禁止の文字を含む既存の別名を直す（一度だけ。直す前に DB を残す）
    let plan = crate::attachment_names::plan_cleanup(&pool).await?;
    if !plan.is_empty() {
        if !backed_up {
            backup_before_migrate(&pool, path).await?;
        }
        let n = crate::attachment_names::apply_cleanup(&pool, &plan).await?;
        tracing::info!("添付の別名を {n} 件直しました（禁止の文字を外す）");
    }
    Ok(pool)
}

/// まだ適用していないマイグレーションがあるか。新しい DB（履歴の表がない）は移すデータがないので `false`。
async fn has_pending_migrations(
    pool: &SqlitePool,
    migrator: &sqlx::migrate::Migrator,
) -> Result<bool, sqlx::Error> {
    let table: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(pool)
    .await?;
    if table.is_none() {
        return Ok(false);
    }
    let applied: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success = 1")
            .fetch_all(pool)
            .await?;
    Ok(migrator.iter().any(|m| !applied.contains(&m.version)))
}

/// 適用の前の DB を `<データ>/backup/pre-migrate-<時刻>.db` にコピーする（VACUUM INTO）。
/// 失敗したら起動を止める（バックアップなしで移行しない）。
async fn backup_before_migrate(pool: &SqlitePool, path: &Path) -> Result<(), sqlx::Error> {
    let dir = path.parent().unwrap_or(Path::new(".")).join("backup");
    std::fs::create_dir_all(&dir).map_err(sqlx::Error::Io)?;
    let file = dir.join(format!("pre-migrate-{}.db", now_ms()));
    // VACUUM INTO は引数に式を取る。パスの ' は二つに直して文字列リテラルにする
    let literal = file.to_string_lossy().replace('\'', "''");
    sqlx::query(&format!("VACUUM INTO '{literal}'"))
        .execute(pool)
        .await?;
    tracing::info!(backup = %file.display(), "マイグレーションの前に DB をバックアップしました");
    Ok(())
}

/// 新しい ULID を作る。
///
/// 同じミリ秒の中でも順番が保たれるよう、単調増加するジェネレーターを使う
/// （メッセージの ID はページングや並べ替えに使うため）。
pub fn new_ulid() -> Ulid {
    static GENERATOR: OnceLock<Mutex<Generator>> = OnceLock::new();
    let mut generator = GENERATOR
        .get_or_init(|| Mutex::new(Generator::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // 同じミリ秒に 2^80 個作るとあふれるが、現実には起きない。念のため普通の ULID にする
    generator.generate().unwrap_or_else(|_| Ulid::new())
}

pub fn new_id() -> String {
    new_ulid().to_string()
}

/// 現在時刻（Unix ミリ秒）。
pub fn now_ms() -> Timestamp {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as Timestamp)
        .unwrap_or_default()
}
