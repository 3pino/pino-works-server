//! 内蔵のバックアップの結合テスト（`backup/generations/<時刻>/` に、`data/` と `share/` の全体をコピーする）。

mod common;

use std::path::PathBuf;

use common::TestServer;
use disnans_server::backup;

const ALICE: &str = "alice@test";

fn generation(server: &TestServer, ts: &str) -> PathBuf {
    server.state.config.backup_dir().join("generations").join(ts)
}

#[tokio::test]
async fn a_generation_copies_the_db_and_the_shared_folder() {
    let server = TestServer::start().await;
    common::seed_root_file(&server, "a.txt", b"old");

    let ts = backup::run(&server.state).await.unwrap();
    let set = generation(&server, &ts);
    assert!(std::fs::metadata(set.join("data/disnans.db")).unwrap().len() > 0, "DB の複製がある");
    for folder in ["data/files", "data/avatars", "data/plugins", "share/disnans-attachments", "share/.trash"] {
        assert!(set.join(folder).is_dir(), "{folder} がある");
    }

    // コピーなので、上書き・削除をしても、バックアップの中身は古いまま
    let live = server.state.config.shared_dir().join("a.txt");
    let snap = set.join("share/public/a.txt");
    common::seed_root_file(&server, "a.txt", b"new");
    assert_eq!(std::fs::read_to_string(&snap).unwrap(), "old");
    std::fs::remove_file(&live).unwrap();
    assert_eq!(std::fs::read_to_string(&snap).unwrap(), "old");
}

#[tokio::test]
async fn attachments_are_in_the_backup() {
    let server = TestServer::start().await;
    let part = reqwest::multipart::Part::bytes(b"blob".to_vec())
        .file_name("p.txt".to_owned())
        .mime_str("text/plain")
        .unwrap();
    let form = reqwest::multipart::Form::new().part("file", part);
    let a: disnans_shared::Attachment = server
        .http
        .post(server.url("/api/files"))
        .header("X-Dev-User", ALICE)
        .multipart(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ts = backup::run(&server.state).await.unwrap();
    let snap = generation(&server, &ts).join("data/files").join(&a.id);
    assert_eq!(std::fs::read(snap).unwrap(), b"blob");
}

#[tokio::test]
async fn each_run_gets_its_own_generation() {
    let server = TestServer::start().await;
    let first = backup::run(&server.state).await.unwrap();
    let second = backup::run(&server.state).await.unwrap();
    assert_ne!(first, second);
    assert!(generation(&server, &first).is_dir());
    assert!(generation(&server, &second).is_dir());
}
