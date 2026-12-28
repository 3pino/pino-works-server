//! 「アプリの設定」: each user's own, apart from the share and from the others, and only the fixed
//! files of it.

mod common;

use std::fs;
use std::io::Cursor;
use std::path::PathBuf;

use common::{App, DESK, LAPTOP, register, start};
use pinohub_sync_core::{HttpRemote, Remote, RemoteError};
use pinohub_sync_protocol::api::{ChangesQuery, Choice, Op, OpResult, ResolveRequest, code};
use pinohub_sync_protocol::hash;
use sync_server::testing::DevSync;

const ANN: &str = "ann@example.com";
const BOB: &str = "bob@example.com";
const SETTINGS: &str = "fixplor/settings.jsonc";
const ANNS: &str = r#"{"version":1,"showHidden":true}"#;

fn client_of(user: &str) -> reqwest::blocking::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("X-Dev-User", user.parse().expect("header"));
    reqwest::blocking::Client::builder()
        .no_proxy()
        .default_headers(headers)
        .build()
        .expect("client")
}

/// A user's app settings, as one of their devices reaches them.
fn app_settings(server: &DevSync, user: &str, device: &str) -> HttpRemote {
    HttpRemote::app_settings(&server.url(), device, client_of(user))
}

/// A device of a user, with 「アプリの設定」 started.
fn started(server: &DevSync, user: &str) -> App {
    let remote = app_settings(server, user, LAPTOP);
    let folder = register(&remote, "apps").expect("register");
    App { remote, folder }
}

/// Where the server keeps a user's files.
fn kept(server: &DevSync, user: &str) -> PathBuf {
    let user = hash::hash_bytes(user.as_bytes());
    server
        .data()
        .join("private")
        .join(user)
        .join("storage/public/apps")
}

#[test]
fn a_user_reaches_only_their_own() {
    let server = start();
    let ann = started(&server, ANN);
    let entry = ann.applied(SETTINGS, ANNS, None);
    let held = entry.content.expect("content");
    assert_eq!(
        fs::read_to_string(kept(&server, ANN).join(SETTINGS)).unwrap(),
        ANNS
    );

    // another user, knowing the folder's id and the content's hash
    let bob = app_settings(&server, BOB, DESK);
    assert!(bob.folders().expect("folders").is_empty());
    let of_anns = bob.changes(&ann.folder, &ChangesQuery::default());
    assert!(
        matches!(of_anns, Err(RemoteError::FolderNotFound)),
        "{of_anns:?}"
    );
    let mut read = Vec::new();
    assert!(bob.download(&ann.folder, &held.hash, &mut read).is_err());
    let size = ANNS.len() as u64;
    let other = b"{}".to_vec();
    let written = bob.upload(
        &ann.folder,
        &hash::hash_bytes(&other),
        2,
        Box::new(Cursor::new(other)),
    );
    assert!(written.is_err(), "{written:?}");
    assert!(read.is_empty());

    let bobs = started(&server, BOB);
    assert_ne!(bobs.folder, ann.folder);
    assert!(bobs.entries().is_empty());
    // the hash of another user's content does not fetch it
    let mut read = Vec::new();
    let fetched = bobs.remote.download(&bobs.folder, &held.hash, &mut read);
    assert!(fetched.is_err(), "{fetched:?}");
    let wanted = [held.hash.clone()];
    let missing = bobs.remote.missing_content(&bobs.folder, &wanted);
    assert_eq!(missing.expect("missing"), wanted);
    let taken = bobs
        .commit(Op::Put {
            path: SETTINGS.into(),
            content: pinohub_sync_protocol::api::NewContent {
                hash: held.hash.clone(),
                size,
                executable: false,
                modified_ms: 1_700_000_000_000,
                edit_age_ms: Some(0),
            },
            base: None,
        })
        .expect("commit");
    assert!(matches!(taken, OpResult::MissingContent), "{taken:?}");
    assert!(!kept(&server, BOB).join(SETTINGS).exists());

    // what they are is not on the share, which the others and SMB reach
    let shared = HttpRemote::new(&server.url(), LAPTOP, client_of(ANN));
    assert!(shared.folders().expect("folders").is_empty());
    let listed = shared.share_entries("").expect("entries");
    assert!(listed.is_empty(), "{listed:?}");
    assert!(!server.share().join("public/apps").exists());
    let of_private = shared.changes(&ann.folder, &ChangesQuery::default());
    assert!(
        matches!(of_private, Err(RemoteError::FolderNotFound)),
        "{of_private:?}"
    );
}

#[test]
fn only_the_apps_settings_are_taken() {
    let server = start();
    let ann = started(&server, ANN);
    for path in [
        "fixplor/secrets/dav-creds.json",
        "fixplor/local/device.json",
        "fixplor/cache/dir-index.txt",
        "fixplor/logs/app.log",
        "fixplor/settings.jsonc.before-migration-1",
        "pinohub/settings.jsonc",
        "pinohub/secrets/tailscale.json",
        "kakiume/settings.jsonc",
        "offsave/secrets/token",
        "widfull/local/widgets.json",
        "disnans/drafts/notes.txt",
        "notes.md",
    ] {
        let refused = ann.put(path, "not a setting", None);
        assert!(
            matches!(&refused, OpResult::Rejected { code: c, .. } if c == code::EXCLUDED),
            "{path}: {refused:?}"
        );
        assert!(!kept(&server, ANN).join(path).exists(), "{path}");
    }
    assert!(ann.entries().is_empty());

    // one written there by other means is not read
    let dir = kept(&server, ANN).join("fixplor/secrets");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("dav-creds.json"), "not a setting").unwrap();
    server.reconcile_app_settings(ANN, &ann.folder);
    // only the folder of the app, which holds its settings
    let taken: Vec<String> = ann.entries().into_keys().collect();
    assert_eq!(taken, ["fixplor"]);

    let draft = format!("disnans/drafts/{}.json", hash::hash_bytes(b"chat"));
    for path in [
        SETTINGS,
        "offsave/settings.jsonc",
        "disnans/settings.jsonc",
        "widfull/settings.jsonc",
        &draft,
    ] {
        ann.applied(path, "{}", None);
    }
}

#[test]
fn there_is_one_folder_and_it_stays() {
    let server = start();
    let ann = started(&server, ANN);
    let remote = app_settings(&server, ANN, DESK);
    assert_eq!(register(&remote, "apps").expect("again"), ann.folder);
    assert!(register(&remote, "other").is_err());
    assert!(register(&remote, "apps/fixplor").is_err());
    assert!(remote.delete_folder(&ann.folder).is_err());
    let folders = remote.folders().expect("folders");
    assert_eq!(folders.len(), 1);
    // the apps whose files a device may send
    assert_eq!(folders[0].apps, ["fixplor", "offsave", "disnans", "widfull"]);
}

#[test]
fn a_conflict_is_not_kept_under_another_name() {
    let server = start();
    let ann = started(&server, ANN);
    let first = ann.applied(SETTINGS, ANNS, None);
    ann.applied(SETTINGS, "{\"version\":1,\"a\":1}", Some(&first));
    let kept_aside = ann.put(SETTINGS, "{\"version\":1,\"b\":1}", Some(&first));
    let OpResult::Conflict {
        current,
        conflict_id,
    } = kept_aside
    else {
        panic!("no conflict: {kept_aside:?}");
    };
    let resolve = |choice| {
        let request = ResolveRequest {
            choice,
            current_version: Some(current.version.clone()),
        };
        ann.remote.resolve(&ann.folder, &conflict_id, &request)
    };
    assert!(resolve(Choice::Both).is_err());
    resolve(Choice::Conflict).expect("resolve");
    let chosen = ann.entry(SETTINGS).content.expect("content");
    assert_eq!(ann.text(&chosen.hash), "{\"version\":1,\"b\":1}");
    assert_eq!(ann.entries().len(), 2, "the folder of the app and its file");
}

#[test]
fn it_is_there_after_a_restart_and_is_backed_up() {
    let server = start();
    let ann = started(&server, ANN);
    ann.applied(SETTINGS, ANNS, None);
    let server = server.restart();
    server.backup();
    let user = hash::hash_bytes(ANN.as_bytes());
    let backups = server.data().join("private").join(user).join("backup");
    assert_eq!(fs::read_dir(backups).expect("backups").count(), 1);

    let ann = App {
        remote: app_settings(&server, ANN, LAPTOP),
        folder: ann.folder,
    };
    let held = ann.entry(SETTINGS).content.expect("content");
    assert_eq!(ann.text(&held.hash), ANNS);
}
