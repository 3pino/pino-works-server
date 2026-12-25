//! DB backups (`<data_dir>/backup/pinohub-<ms>.db`). The host takes one right before the
//! automatic update swaps the binary. Only the newest [`KEEP_BACKUPS`] are kept. The files of
//! the clips and the reports are not copied.

use std::path::PathBuf;

use crate::SharedState;

/// How many DB backups to keep.
pub const KEEP_BACKUPS: usize = 5;

/// Copies the DB into the backup directory and drops the oldest copies.
pub async fn run(state: &SharedState) -> Result<PathBuf, String> {
    let dir = state.config.data_dir.join("backup");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create the backup directory: {e}"))?;
    let path = dir.join(format!("pinohub-{}.db", crate::db::now_ms()));
    // VACUUM INTO makes a consistent copy even while other connections write
    sqlx::query("VACUUM INTO ?")
        .bind(path.to_string_lossy().into_owned())
        .execute(&state.pool)
        .await
        .map_err(|e| format!("cannot copy the DB: {e}"))?;
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("pinohub-") && n.ends_with(".db"))
        })
        .collect();
    files.sort();
    while files.len() > KEEP_BACKUPS {
        let _ = std::fs::remove_file(files.remove(0));
    }
    Ok(path)
}
