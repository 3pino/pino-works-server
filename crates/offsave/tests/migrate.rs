//! 前の版の DB からの移り変わり。

use sqlx::sqlite::SqlitePoolOptions;
use sqlx::{Executor, Row};

/// ユーザーごとだった「監視を一時停止するアプリ」は、全員の和集合で 1 つになる。
#[tokio::test]
async fn pause_apps_of_every_user_become_one_union() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let migrator = sqlx::migrate!("./migrations");
    for m in migrator.iter().filter(|m| m.version <= 10) {
        pool.execute(&*m.sql).await.unwrap();
    }
    pool.execute(
        "INSERT INTO users (id, login_name, display_name, timezone, created_at) VALUES
            ('a', 'a@t', 'a', 'Asia/Tokyo', 0), ('b', 'b@t', 'b', 'Asia/Tokyo', 0);
         INSERT INTO pause_apps (owner_id, key, author_id, created_at) VALUES
            ('a', 'android:pay', 'b', 5), ('a', 'android:bank', 'b', 6),
            ('b', 'android:pay', 'a', 3), ('b', 'android:wallet', 'a', 7);",
    )
    .await
    .unwrap();
    let m11 = migrator.iter().find(|m| m.version == 11).unwrap();
    pool.execute(&*m11.sql).await.unwrap();

    let rows = sqlx::query("SELECT key, created_at FROM pause_apps_shared ORDER BY key")
        .fetch_all(&pool)
        .await
        .unwrap();
    let got: Vec<(String, i64)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    assert_eq!(
        got,
        vec![
            ("android:bank".into(), 6),
            ("android:pay".into(), 3),
            ("android:wallet".into(), 7)
        ]
    );
}
