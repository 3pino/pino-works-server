//! `/api/reports` through HTTP, in dev mode.

use pinohub_server::db::now_ms;
use pinohub_server::reports::{MAX_REPORTS, MAX_TEXT_BYTES, MAX_TOTAL_BYTES, MAX_UPLOADS};
use pinohub_server::testing::DevServer;
use reqwest::{Method, RequestBuilder, Response};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

const ALICE: &str = "alice@example";
const BOB: &str = "bob@example";
const DAY: i64 = 24 * 60 * 60 * 1000;

fn req(s: &DevServer, method: Method, user: &str, path: &str) -> RequestBuilder {
    reqwest::Client::new()
        .request(method, s.url(path))
        .header("x-dev-user", user)
}

fn report(text: &str) -> Value {
    json!({
        "schema": 1,
        "app": "disnans",
        "version": "v0.2.98-beta.3",
        "platform": "android",
        "os": "Android 16 (API 36) / Pixel 9",
        "summary": "通知が表示されない",
        "text": text,
    })
}

async fn post(s: &DevServer, user: &str, body: &Value) -> Response {
    req(s, Method::POST, user, "/api/reports")
        .json(body)
        .send()
        .await
        .unwrap()
}

async fn create(s: &DevServer, user: &str, text: &str) -> String {
    let res = post(s, user, &report(text)).await;
    assert_eq!(res.status(), 201);
    let body: Value = res.json().await.unwrap();
    body["id"].as_str().unwrap().to_owned()
}

async fn get(s: &DevServer, user: &str, path: &str) -> Response {
    req(s, Method::GET, user, path).send().await.unwrap()
}

async fn ids(s: &DevServer, user: &str) -> Vec<String> {
    let list: Vec<Value> = get(s, user, "/api/reports?limit=200")
        .await
        .json()
        .await
        .unwrap();
    list.iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect()
}

fn files(s: &DevServer) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(s.dir.path().join("reports"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

async fn rows(s: &DevServer) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM reports")
        .fetch_one(&s.pinohub.state().pool)
        .await
        .unwrap()
}

async fn sql(s: &DevServer, query: &str) {
    sqlx::query(query)
        .execute(&s.pinohub.state().pool)
        .await
        .unwrap();
}

async fn cleanup(s: &DevServer, now: i64) {
    pinohub_server::push::cleanup(s.pinohub.state(), now)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_report_is_kept_listed_read_and_deleted() {
    let s = DevServer::start().await;
    let me: Value = get(&s, ALICE, "/api/me").await.json().await.unwrap();
    assert_eq!(me["reports"], true);

    let text = "===== app =====\n\u{1b}[31mログ\n";
    let res = post(&s, ALICE, &report(text)).await;
    assert_eq!(res.status(), 201);
    let created: Value = res.json().await.unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(
        created["expires_at"].as_i64().unwrap() - created["created_at"].as_i64().unwrap(),
        30 * DAY
    );
    let mut other = report("x");
    other["app"] = json!("pinohub");
    other["device"] = json!("kaz-laptop");
    assert_eq!(post(&s, ALICE, &other).await.status(), 201);

    let list: Vec<Value> = get(&s, ALICE, "/api/reports").await.json().await.unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["device"], "kaz-laptop");
    assert_eq!(list[1]["id"], id.as_str());
    assert_eq!(list[1]["size"], text.len());
    assert_eq!(list[1]["summary"], "通知が表示されない");
    assert!(list[1].get("text").is_none() && list[1].get("device").is_none());
    let one: Vec<Value> = get(&s, ALICE, "/api/reports?app=disnans&limit=5")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(one.len(), 1);

    let full: Value = get(&s, ALICE, &format!("/api/reports/{id}"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(full["text"], text);
    assert_eq!(full["app"], "disnans");

    let raw = get(&s, ALICE, &format!("/api/reports/{id}/raw")).await;
    assert_eq!(raw.status(), 200);
    assert_eq!(raw.headers()["content-type"], "text/plain; charset=utf-8");
    assert_eq!(raw.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        raw.headers()["content-disposition"],
        format!("attachment; filename=\"report-{id}.txt\"").as_str()
    );
    assert_eq!(raw.text().await.unwrap(), text);

    let del = req(&s, Method::DELETE, ALICE, &format!("/api/reports/{id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 204);
    assert_eq!(
        get(&s, ALICE, &format!("/api/reports/{id}")).await.status(),
        404
    );
    assert_eq!(files(&s).len(), 1);
    assert_eq!(rows(&s).await, 1);
}

#[tokio::test]
async fn others_get_the_same_answer_as_for_a_missing_report() {
    let s = DevServer::start().await;
    let id = create(&s, ALICE, "secret").await;
    assert!(ids(&s, BOB).await.is_empty());
    for (method, suffix) in [
        (Method::GET, ""),
        (Method::GET, "/raw"),
        (Method::DELETE, ""),
    ] {
        let mut answers = Vec::new();
        for target in [id.as_str(), "01J00000000000000000000000"] {
            let res = req(
                &s,
                method.clone(),
                BOB,
                &format!("/api/reports/{target}{suffix}"),
            )
            .send()
            .await
            .unwrap();
            answers.push((res.status().as_u16(), res.text().await.unwrap()));
        }
        assert_eq!(answers[0].0, 404);
        assert_eq!(answers[0], answers[1]);
    }
    assert_eq!(ids(&s, ALICE).await, vec![id]);
    assert_eq!(files(&s).len(), 1);
}

#[tokio::test]
async fn web_pages_get_no_cors_permission() {
    let s = DevServer::start().await;
    let id = create(&s, ALICE, "x").await;
    let one = format!("/api/reports/{id}");
    let raw = format!("{one}/raw");
    for (method, path) in [
        (Method::POST, "/api/reports"),
        (Method::GET, "/api/reports"),
        (Method::GET, &one),
        (Method::GET, &raw),
        (Method::DELETE, &one),
        (Method::OPTIONS, "/api/reports"),
        (Method::OPTIONS, &one),
        (Method::OPTIONS, &raw),
    ] {
        let res = req(&s, method.clone(), ALICE, path)
            .header("origin", "https://example.com")
            .header("access-control-request-method", "DELETE")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403, "{method} {path}");
        for header in res.headers().keys() {
            assert!(
                !header.as_str().starts_with("access-control-"),
                "{method} {path}: {header}"
            );
        }
    }
}

#[tokio::test]
async fn bad_requests_are_refused_and_keep_nothing() {
    let s = DevServer::start().await;
    for (field, value, code) in [
        ("schema", json!(2), "unsupported_schema"),
        ("app", json!("../x"), "bad_request"),
        ("app", json!("a".repeat(33)), "bad_request"),
        ("version", json!("1 2"), "bad_request"),
        ("platform", json!("Android"), "bad_request"),
        ("os", json!(""), "bad_request"),
        ("summary", json!("a\nb"), "bad_request"),
        ("summary", json!("あ".repeat(201)), "bad_request"),
        ("device", json!("a".repeat(65)), "bad_request"),
        ("text", json!(""), "bad_request"),
        ("text", json!(1), "bad_request"),
    ] {
        let mut body = report("x");
        body[field] = value;
        let res = post(&s, ALICE, &body).await;
        assert_eq!(res.status(), 400, "{field}");
        let error: Value = res.json().await.unwrap();
        assert_eq!(error["code"], code, "{field}");
    }
    let res = req(&s, Method::POST, ALICE, "/api/reports")
        .header("content-type", "text/plain")
        .body(report("x").to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 415);
    assert_eq!(get(&s, ALICE, "/api/reports?limit=x").await.status(), 400);
    assert_eq!(get(&s, ALICE, "/api/reports?app=A").await.status(), 400);
    assert_eq!(rows(&s).await, 0);
    assert!(files(&s).is_empty());
}

#[tokio::test]
async fn one_report_is_at_most_2_mib() {
    let s = DevServer::start().await;
    create(&s, ALICE, &"a".repeat(MAX_TEXT_BYTES)).await;
    // Escaped in JSON, a text of the full size is still taken
    create(&s, ALICE, &"\u{1}".repeat(MAX_TEXT_BYTES)).await;
    // Counted in bytes, not characters ("あ" is three)
    let japanese = "あ".repeat(MAX_TEXT_BYTES / 3) + &"a".repeat(MAX_TEXT_BYTES % 3);
    assert_eq!(japanese.len(), MAX_TEXT_BYTES);
    create(&s, ALICE, &japanese).await;
    for text in ["a".repeat(MAX_TEXT_BYTES + 1), japanese + "a"] {
        assert_eq!(post(&s, ALICE, &report(&text)).await.status(), 413);
    }
    // Over the request's limit, the server may close before the whole body is sent
    let huge = "a".repeat(pinohub_server::reports::MAX_BODY_BYTES);
    if let Ok(res) = req(&s, Method::POST, ALICE, "/api/reports")
        .json(&report(&huge))
        .send()
        .await
    {
        assert_eq!(res.status(), 413);
    }
    assert_eq!(rows(&s).await, 3);
    assert_eq!(files(&s).len(), 3);
}

#[tokio::test]
async fn only_a_few_uploads_are_received_at_once() {
    let s = DevServer::start().await;
    // Senders that announce a body and never send it
    let mut stalled = Vec::new();
    for _ in 0..MAX_UPLOADS {
        let mut tcp = tokio::net::TcpStream::connect(s.addr).await.unwrap();
        let head = "POST /api/reports HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n";
        tcp.write_all(head.as_bytes()).await.unwrap();
        stalled.push(tcp);
    }
    let slots = &s.pinohub.state().report_uploads;
    wait_for(|| slots.available_permits() == 0).await;
    let res = post(&s, ALICE, &report("x")).await;
    assert_eq!(res.status(), 429);
    assert_eq!(res.json::<Value>().await.unwrap()["code"], "busy");
    // What needs no body is answered as always
    let res = req(&s, Method::POST, ALICE, "/api/reports")
        .header("content-type", "text/plain")
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 415);
    assert_eq!(get(&s, ALICE, "/api/reports").await.status(), 200);
    drop(stalled);
    wait_for(|| slots.available_permits() == MAX_UPLOADS).await;
    create(&s, ALICE, "x").await;
}

async fn wait_for(done: impl Fn() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("in time");
}

#[tokio::test]
async fn concurrent_uploads_stay_within_the_limits() {
    let s = DevServer::start().await;
    for i in 0..MAX_REPORTS - 1 {
        create(&s, ALICE, &i.to_string()).await;
    }
    let body = report("new");
    let (a, b, c, d) = tokio::join!(
        post(&s, ALICE, &body),
        post(&s, ALICE, &body),
        post(&s, ALICE, &body),
        post(&s, ALICE, &body),
    );
    for res in [a, b, c, d] {
        assert_eq!(res.status(), 201);
    }
    assert_eq!(rows(&s).await, MAX_REPORTS);
    assert_eq!(files(&s).len() as i64, MAX_REPORTS);
}

#[tokio::test]
async fn concurrent_uploads_stay_within_the_size_limit() {
    let s = DevServer::start().await;
    let old = create(&s, ALICE, "old").await;
    // Room for two more of 4 bytes
    sql(
        &s,
        &format!("UPDATE reports SET size = {MAX_TOTAL_BYTES} - 8 WHERE id = '{old}'"),
    )
    .await;
    let body = report("new!");
    let (a, b, c) = tokio::join!(
        post(&s, ALICE, &body),
        post(&s, ALICE, &body),
        post(&s, ALICE, &body),
    );
    for res in [a, b, c] {
        assert_eq!(res.status(), 201);
    }
    let total: i64 = sqlx::query_scalar("SELECT SUM(size) FROM reports")
        .fetch_one(&s.pinohub.state().pool)
        .await
        .unwrap();
    assert_eq!(total, 12);
    assert_eq!(files(&s).len(), 3);
}

#[tokio::test]
async fn one_upload_can_take_out_several_old_reports() {
    let s = DevServer::start().await;
    let a = create(&s, ALICE, "a").await;
    let b = create(&s, ALICE, "b").await;
    let c = create(&s, ALICE, "c").await;
    sql(
        &s,
        &format!("UPDATE reports SET size = {MAX_TOTAL_BYTES} - 1 WHERE id = '{c}'"),
    )
    .await;
    let new = create(&s, ALICE, "new").await;
    assert_eq!(ids(&s, ALICE).await, vec![new.clone()]);
    assert_eq!(files(&s), vec![format!("{new}.txt")]);
    for gone in [a, b] {
        assert_eq!(
            get(&s, ALICE, &format!("/api/reports/{gone}"))
                .await
                .status(),
            404
        );
    }
}

#[tokio::test]
async fn a_report_deleted_twice_at_once_is_gone_once() {
    let s = DevServer::start().await;
    for _ in 0..10 {
        let id = create(&s, ALICE, "x").await;
        let path = format!("/api/reports/{id}");
        let delete = || async {
            req(&s, Method::DELETE, ALICE, &path)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        };
        let (a, b) = tokio::join!(delete(), delete());
        let mut got = [a, b];
        got.sort();
        assert_eq!(got, [204, 404]);
    }
}

#[tokio::test]
async fn people_who_cannot_be_told_get_401() {
    let dir = tempfile::tempdir().unwrap();
    let identify: pinohub_server::Identify =
        std::sync::Arc::new(|_, _| Box::pin(async { Ok(None) }));
    let config = pinohub_server::Config {
        data_dir: dir.path().to_path_buf(),
        dev: false,
    };
    let (router, _pinohub) = pinohub_server::build(config, Some(identify)).await.unwrap();
    let server = server_kit::testing::Listening::start(router).await;
    for (method, path) in [
        (Method::POST, "/api/reports"),
        (Method::GET, "/api/reports"),
        (Method::GET, "/api/reports/01J00000000000000000000000"),
        (Method::GET, "/api/reports/01J00000000000000000000000/raw"),
        (Method::DELETE, "/api/reports/01J00000000000000000000000"),
    ] {
        let res = reqwest::Client::new()
            .request(method, server.url(path))
            // Not trusted outside dev mode
            .header("x-dev-user", ALICE)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401, "{path}");
    }
}

#[tokio::test]
async fn errors_do_not_repeat_what_was_sent_or_what_went_wrong() {
    let s = DevServer::start().await;
    let mut bad = report("x");
    bad["app"] = json!("Private-Value");
    for body in [
        bad.to_string(),
        "{\"text\": \"Private-Value\"".to_owned(),
        "{\"schema\": \"Private-Value\"}".to_owned(),
    ] {
        let res = req(&s, Method::POST, ALICE, "/api/reports")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
        assert!(!res.text().await.unwrap().contains("Private"));
    }
    sql(
        &s,
        "CREATE TRIGGER fail BEFORE INSERT ON reports BEGIN SELECT RAISE(ABORT, 'Private-Detail'); END",
    )
    .await;
    let res = post(&s, ALICE, &report("x")).await;
    assert_eq!(res.status(), 500);
    assert!(!res.text().await.unwrap().contains("Private"));
}

#[tokio::test]
async fn an_id_is_never_a_path() {
    let s = DevServer::start().await;
    std::fs::write(s.dir.path().join("outside.txt"), "outside").unwrap();
    for id in [
        "..%2Foutside",
        "..%2Fpinohub.db",
        "..%2F..%2Fpinohub.db",
        "%2Fetc%2Fpasswd",
    ] {
        for (method, suffix) in [
            (Method::GET, ""),
            (Method::GET, "/raw"),
            (Method::DELETE, ""),
        ] {
            let res = req(&s, method, ALICE, &format!("/api/reports/{id}{suffix}"))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 404, "{id}{suffix}");
        }
    }
    assert!(s.dir.path().join("outside.txt").exists());
}

#[tokio::test]
async fn the_oldest_go_over_the_count_limit() {
    let s = DevServer::start().await;
    let bobs = create(&s, BOB, "b").await;
    let first = create(&s, ALICE, "0").await;
    for i in 1..MAX_REPORTS {
        create(&s, ALICE, &i.to_string()).await;
    }
    assert_eq!(ids(&s, ALICE).await.len() as i64, MAX_REPORTS);
    let last = create(&s, ALICE, "last").await;
    let mine = ids(&s, ALICE).await;
    assert_eq!(mine.len() as i64, MAX_REPORTS);
    assert_eq!(mine[0], last);
    assert!(!mine.contains(&first));
    assert!(!files(&s).contains(&format!("{first}.txt")));
    assert_eq!(files(&s).len() as i64, MAX_REPORTS + 1);
    assert_eq!(ids(&s, BOB).await, vec![bobs]);
}

#[tokio::test]
async fn the_oldest_go_over_the_size_limit() {
    let s = DevServer::start().await;
    let old = create(&s, ALICE, "old").await;
    let kept = create(&s, ALICE, "kept").await;
    // As if the older one filled what is left
    sql(
        &s,
        &format!("UPDATE reports SET size = {MAX_TOTAL_BYTES} - 8 WHERE id = '{old}'"),
    )
    .await;
    let new = create(&s, ALICE, "new!").await;
    assert_eq!(ids(&s, ALICE).await.len(), 3);
    let newest = create(&s, ALICE, "x").await;
    assert_eq!(ids(&s, ALICE).await, vec![newest, new, kept]);
    assert!(!files(&s).contains(&format!("{old}.txt")));
}

#[tokio::test]
async fn reports_are_removed_after_30_days() {
    let s = DevServer::start().await;
    let old = create(&s, ALICE, "old").await;
    let new = create(&s, ALICE, "new").await;
    sql(
        &s,
        &format!(
            "UPDATE reports SET created_at = {} WHERE id = '{old}'",
            now_ms() - 30 * DAY - 1
        ),
    )
    .await;
    // Not shown even before the cleanup runs
    assert_eq!(ids(&s, ALICE).await, vec![new.clone()]);
    assert_eq!(
        get(&s, ALICE, &format!("/api/reports/{old}"))
            .await
            .status(),
        404
    );
    cleanup(&s, now_ms()).await;
    assert_eq!(files(&s), vec![format!("{new}.txt")]);
    assert_eq!(rows(&s).await, 1);
    cleanup(&s, now_ms() + 31 * DAY).await;
    assert!(files(&s).is_empty());
    assert_eq!(rows(&s).await, 0);
}

#[tokio::test]
async fn a_newer_versions_migration_does_not_stop_the_db_from_opening() {
    let s = DevServer::start().await;
    sql(
        &s,
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
         VALUES (999, 'from a newer version', 1, x'00', 0)",
    )
    .await;
    // And the rollback to before reports: its record goes, the table stays
    sql(&s, "DELETE FROM _sqlx_migrations WHERE version = 2").await;
    let path = s.pinohub.state().config.db_path();
    pinohub_server::db::connect(&path)
        .await
        .unwrap()
        .close()
        .await;
}

#[tokio::test]
async fn the_db_is_copied_before_an_update_and_old_copies_go() {
    let s = DevServer::start().await;
    create(&s, ALICE, "x").await;
    let mut last = Default::default();
    for _ in 0..pinohub_server::backup::KEEP_BACKUPS + 2 {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        last = pinohub_server::backup::run(s.pinohub.state())
            .await
            .unwrap();
    }
    let copies = std::fs::read_dir(s.dir.path().join("backup"))
        .unwrap()
        .count();
    assert_eq!(copies, pinohub_server::backup::KEEP_BACKUPS);
    let pool = pinohub_server::db::connect(&last).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM reports")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn a_failed_insert_leaves_no_file() {
    let s = DevServer::start().await;
    sql(
        &s,
        "CREATE TRIGGER fail BEFORE INSERT ON reports BEGIN SELECT RAISE(ABORT, 'test'); END",
    )
    .await;
    assert_eq!(post(&s, ALICE, &report("x")).await.status(), 500);
    assert_eq!(rows(&s).await, 0);
    assert!(files(&s).is_empty());
}

#[tokio::test]
async fn a_failed_trim_keeps_the_old_report_and_drops_the_new_one() {
    let s = DevServer::start().await;
    let old = create(&s, ALICE, "old").await;
    sql(&s, &format!("UPDATE reports SET size = {MAX_TOTAL_BYTES}")).await;
    sql(
        &s,
        "CREATE TRIGGER fail BEFORE DELETE ON reports BEGIN SELECT RAISE(ABORT, 'test'); END",
    )
    .await;
    assert_eq!(post(&s, ALICE, &report("x")).await.status(), 500);
    assert_eq!(files(&s), vec![format!("{old}.txt")]);
    assert_eq!(rows(&s).await, 1);
    // A delete that fails keeps both
    let del = req(&s, Method::DELETE, ALICE, &format!("/api/reports/{old}"))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 500);
    assert_eq!(files(&s), vec![format!("{old}.txt")]);
    assert_eq!(rows(&s).await, 1);
}

#[tokio::test]
async fn a_failed_write_leaves_no_row() {
    let s = DevServer::start().await;
    let dir = s.dir.path().join("reports");
    std::fs::remove_dir(&dir).unwrap();
    std::fs::write(&dir, "not a directory").unwrap();
    assert_eq!(post(&s, ALICE, &report("x")).await.status(), 500);
    assert_eq!(rows(&s).await, 0);
}

#[tokio::test]
async fn the_cleanup_removes_what_has_no_counterpart() {
    let s = DevServer::start().await;
    let lost = create(&s, ALICE, "lost").await;
    let kept = create(&s, ALICE, "kept").await;
    let dir = s.dir.path().join("reports");
    std::fs::remove_file(dir.join(format!("{lost}.txt"))).unwrap();
    std::fs::write(dir.join("01J00000000000000000000000.txt"), "orphan").unwrap();
    std::fs::write(dir.join("01J00000000000000000000001.part"), "half").unwrap();
    // Not names the server makes: left alone
    std::fs::write(dir.join("notes.txt"), "mine").unwrap();
    std::fs::write(dir.join("other.part"), "mine").unwrap();
    std::fs::create_dir(dir.join("01J00000000000000000000002.txt")).unwrap();
    cleanup(&s, now_ms()).await;
    assert_eq!(
        files(&s),
        vec![
            "01J00000000000000000000002.txt".to_owned(),
            format!("{kept}.txt"),
            "notes.txt".to_owned(),
            "other.part".to_owned(),
        ]
    );
    assert_eq!(ids(&s, ALICE).await, vec![kept]);
    assert_eq!(rows(&s).await, 1);
}
