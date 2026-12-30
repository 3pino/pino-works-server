//! `/api/share-index` through HTTP, in dev mode.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use flate2::read::GzDecoder;
use pinohub_server::testing::DevServer;
use reqwest::{RequestBuilder, Response};
use tempfile::TempDir;

const MARKER: &str = ".marker";

/// A share with a marker, served by the server.
async fn start() -> (DevServer, TempDir) {
    let server = DevServer::start().await;
    let share = tempfile::tempdir().unwrap();
    fs::write(share.path().join(MARKER), "id").unwrap();
    server.pinohub.serve_share_index(
        share.path().to_owned(),
        Arc::new(|dir: &Path| dir.join(MARKER).is_file()),
    );
    (server, share)
}

fn request(s: &DevServer) -> RequestBuilder {
    reqwest::Client::new()
        .get(s.url("/api/share-index"))
        .header("x-dev-user", "alice@example")
}

async fn get(s: &DevServer) -> Response {
    request(s).send().await.unwrap()
}

/// The names and the ETag.
async fn list(s: &DevServer) -> (Vec<String>, String) {
    let res = get(s).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "application/gzip");
    let etag = res.headers()["etag"].to_str().unwrap().to_owned();
    let mut text = String::new();
    GzDecoder::new(&res.bytes().await.unwrap()[..])
        .read_to_string(&mut text)
        .unwrap();
    (text.lines().map(str::to_owned).collect(), etag)
}

/// Asks once: the names are these. Gives the ETag.
async fn expect(s: &DevServer, expected: &[&str]) -> String {
    let (names, etag) = list(s).await;
    assert_eq!(names, expected);
    etag
}

async fn status_with(s: &DevServer, etag: &str) -> u16 {
    request(s)
        .header("if-none-match", etag)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn without_a_share_there_is_no_list() {
    let server = DevServer::start().await;
    assert_eq!(get(&server).await.status(), 404);
}

#[tokio::test]
async fn the_list_follows_the_names_on_the_share() {
    let (server, share) = start().await;
    let root = share.path();
    for dir in [
        "public/dir",
        "public/empty",
        "public/.dot",
        "disnans-attachments",
        ".trash",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for file in [
        "public/a.txt",
        "public/dir/inner.txt",
        "public/.hidden",
        "public/.dot/in",
        "public/a:b",
        "disnans-attachments/写真 1.png",
        ".trash/old",
    ] {
        fs::write(root.join(file), "x").unwrap();
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("public/a.txt"), root.join("public/link")).unwrap();
        std::os::unix::fs::symlink(root.join("public/dir"), root.join("public/linked")).unwrap();
    }
    let etag = expect(
        &server,
        &[
            "disnans-attachments/",
            "disnans-attachments/写真 1.png",
            "public/",
            "public/a.txt",
            "public/dir/",
            "public/dir/inner.txt",
            "public/empty/",
        ],
    )
    .await;
    assert_eq!(status_with(&server, &etag).await, 304);

    // the content of a file is not in the list
    fs::write(root.join("public/a.txt"), "changed").unwrap();
    assert_eq!(status_with(&server, &etag).await, 304);

    fs::remove_file(root.join("public/a.txt")).unwrap();
    fs::rename(root.join("public/dir"), root.join("public/moved")).unwrap();
    fs::create_dir(root.join("public/new")).unwrap();
    expect(
        &server,
        &[
            "disnans-attachments/",
            "disnans-attachments/写真 1.png",
            "public/",
            "public/empty/",
            "public/moved/",
            "public/moved/inner.txt",
            "public/new/",
        ],
    )
    .await;

    // a folder made after the first reading is looked at too
    fs::write(root.join("public/new/deep.txt"), "x").unwrap();
    expect(
        &server,
        &[
            "disnans-attachments/",
            "disnans-attachments/写真 1.png",
            "public/",
            "public/empty/",
            "public/moved/",
            "public/moved/inner.txt",
            "public/new/",
            "public/new/deep.txt",
        ],
    )
    .await;
    fs::remove_dir_all(root.join("disnans-attachments")).unwrap();
    expect(
        &server,
        &[
            "public/",
            "public/empty/",
            "public/moved/",
            "public/moved/inner.txt",
            "public/new/",
            "public/new/deep.txt",
        ],
    )
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn what_smb_hides_is_not_listed() {
    use rustix::fs::{XattrFlags, setxattr};

    // as Samba writes it (version 5): the attributes are at byte 12
    fn set_attributes(path: &Path, attributes: u32) {
        let mut value = vec![0, 0, 5, 0, 5, 0, 0, 0, 0x11, 0, 0, 0];
        value.extend(attributes.to_le_bytes());
        value.extend([0; 8]);
        setxattr(path, "user.DOSATTRIB", &value, XattrFlags::empty()).unwrap();
    }

    let (server, share) = start().await;
    let root = share.path();
    fs::create_dir_all(root.join("public/secret")).unwrap();
    for file in ["public/shown", "public/kept", "public/secret/in"] {
        fs::write(root.join(file), "x").unwrap();
    }
    set_attributes(&root.join("public/shown"), 0x20);
    set_attributes(&root.join("public/kept"), 0x22);
    set_attributes(&root.join("public/secret"), 0x12);
    expect(&server, &["public/", "public/shown"]).await;

    // shown again: seen with the next change of names (or when the list is made again)
    set_attributes(&root.join("public/kept"), 0x20);
    fs::write(root.join("public/added"), "x").unwrap();
    expect(
        &server,
        &["public/", "public/added", "public/kept", "public/shown"],
    )
    .await;
}

#[tokio::test]
async fn no_list_while_the_share_is_away() {
    let (server, share) = start().await;
    fs::create_dir(share.path().join("public")).unwrap();
    expect(&server, &["public/"]).await;
    fs::remove_file(share.path().join(MARKER)).unwrap();
    assert_eq!(get(&server).await.status(), 503);
    fs::write(share.path().join(MARKER), "id").unwrap();
    expect(&server, &["public/"]).await;
}
