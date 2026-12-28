//! 「アプリの設定」: each user's own, apart from the share and from the others, and only the fixed
//! files of it.

mod common;

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{App, DESK, LAPTOP, register, start};
use pinohub_sync_core::{Engine, EngineConfig, HttpRemote, Remote, RemoteError, Status};
use pinohub_sync_protocol::api::{
    ChangesQuery, Choice, JournalQuery, Op, OpResult, ResolveRequest, code,
};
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
        "kakiume/app/models/zenz.gguf",
        "kakiume/app/local/migration-state.json",
        "kakiume/app/old/diag/keys.log",
        // the learning is not a file of the sync
        "kakiume/app/learning.tsv",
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
    assert_eq!(
        folders[0].apps,
        ["fixplor", "offsave", "disnans", "widfull", "kakiume"]
    );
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

const LEARNING: &str = "kakiume/app/learning.tsv";
const WORDS: &str = "kakiume/user/user_dictionary.tsv";

fn journal(from: u64, last: &str) -> JournalQuery {
    JournalQuery {
        path: LEARNING.into(),
        from,
        last: last.into(),
    }
}

#[test]
fn the_learning_of_all_devices_is_joined_line_by_line() {
    let server = start();
    let ann = started(&server, ANN);
    let desk = app_settings(&server, ANN, DESK);
    let add = |remote: &HttpRemote, from: u64, last: &str, lines: &str| {
        let query = journal(from, last);
        let part = remote.append_journal(&ann.folder, &query, lines.as_bytes().to_vec());
        let part = part.expect("append");
        (part.from, String::from_utf8(part.bytes).unwrap())
    };
    assert_eq!(add(&ann.remote, 0, "", "# h\na\n"), (0, "# h\na\n".into()));
    // the other device's, and what the two have in common once
    assert_eq!(add(&desk, 0, "", "# h\nb\n"), (0, "# h\na\nb\n".into()));
    // read on from where it was left
    let at = pinohub_sync_protocol::lines::last_line_hash(b"# h\na\n");
    let part = ann.remote.journal(&ann.folder, &journal(6, &at));
    assert_eq!(part.expect("journal").bytes, b"b\n");
    // one which does not have what was read is answered from the start
    let part = ann.remote.journal(&ann.folder, &journal(6, "other"));
    assert_eq!(part.expect("journal").from, 0);
    // only the listed journals, and only of the app settings
    let other = JournalQuery {
        path: "kakiume/app/local/x.tsv".into(),
        from: 0,
        last: String::new(),
    };
    assert!(ann.remote.journal(&ann.folder, &other).is_err());
    let shared = HttpRemote::new(&server.url(), LAPTOP, client_of(ANN));
    assert!(shared.journal(&ann.folder, &journal(0, "")).is_err());
    let bob = app_settings(&server, BOB, DESK);
    assert!(bob.journal(&ann.folder, &journal(0, "")).is_err());
    // it is not an entry of the folder, and it is there after a restart
    assert!(ann.entries().is_empty());
    let server = server.restart();
    let remote = app_settings(&server, ANN, LAPTOP);
    let part = remote.journal(&ann.folder, &journal(0, ""));
    assert_eq!(part.expect("journal").bytes, b"# h\na\nb\n");
}

#[test]
fn a_word_removed_on_one_device_does_not_come_back_with_anothers_change() {
    let server = start();
    let ann = started(&server, ANN);
    let first = ann.applied(WORDS, "x\ny\n", None);
    ann.applied(WORDS, "y\n", Some(&first));
    // made from the first too
    let merged = ann.put(WORDS, "x\ny\nz\n", Some(&first));
    let OpResult::Merged { current, kept } = merged else {
        panic!("not merged: {merged:?}");
    };
    let hash = current.content.expect("content").hash;
    assert_eq!(ann.text(&hash), "y\nz\n");
    assert_eq!(
        fs::read_to_string(kept_file(&server, WORDS)).unwrap(),
        "y\nz\n"
    );
    // a later change of that device, before it has the merged one: the word it takes out again stays out
    let sent = ann
        .remote
        .versions(&ann.folder, WORDS)
        .expect("versions")
        .into_iter()
        .find(|v| v.version == kept)
        .expect("the version which was sent");
    assert_eq!(ann.text(&sent.content.expect("content").hash), "x\ny\nz\n");
    let again = ann.put(
        WORDS,
        "y\n",
        Some(&pinohub_sync_protocol::Entry {
            version: kept,
            ..ann.entry(WORDS)
        }),
    );
    let OpResult::Merged { current, .. } = again else {
        panic!("not merged: {again:?}");
    };
    assert_eq!(ann.text(&current.content.expect("content").hash), "y\n");
}

fn kept_file(server: &DevSync, path: &str) -> PathBuf {
    kept(server, ANN).join(path)
}

/// A PC of Ann's with 「アプリの設定」 started, synchronised by Pinohub's engine. Kakiume has run there in a version
/// which takes what arrives.
fn pc(server: &DevSync, folder: &str, dir: &Path, name: &str) -> Engine {
    let root = dir.join(name);
    write(
        &root,
        "kakiume/app/local/migration-state.json",
        r#"{"schemaVersion":1,"migratedIds":["sync"]}"#,
    );
    let state = dir.join(format!("{name}.db"));
    let mut config = EngineConfig::new(folder, &root, &state, name);
    config.app_settings = true;
    config.quiet = Duration::ZERO;
    config.reserve_bytes = 0;
    Engine::add(config, Arc::new(app_settings(server, ANN, name))).expect("add")
}

fn write(root: &Path, path: &str, text: &str) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().expect("a folder")).unwrap();
    fs::write(file, text).unwrap();
}

fn sync(engine: &mut Engine) {
    let report = engine.sync_once().expect("sync");
    assert_eq!(report.status, Status::UpToDate, "{:?}", report.problems);
}

fn lines_of(root: &Path, path: &str) -> Vec<String> {
    let text = fs::read_to_string(root.join(path)).expect("read");
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    lines.sort();
    lines
}

#[test]
fn two_pcs_keep_what_both_learned_apart_and_not_a_removed_word() {
    let server = start();
    let ann = started(&server, ANN);
    let dir = tempfile::tempdir().expect("temporary folder");
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    let mut on_a = pc(&server, &ann.folder, dir.path(), "a");
    write(&a, WORDS, "x\ny\n");
    write(&a, LEARNING, "# h\nR\ta1\n");
    sync(&mut on_a);
    let mut on_b = pc(&server, &ann.folder, dir.path(), "b");
    sync(&mut on_b);
    assert_eq!(lines_of(&b, WORDS), ["x", "y"]);

    // both type and change the words before either synchronises again
    write(&a, LEARNING, "# h\nR\ta1\nR\ta2\n");
    write(&a, WORDS, "y\n");
    write(&b, LEARNING, "# h\nR\ta1\nR\tb1\n");
    write(&b, WORDS, "x\ny\nz\n");
    sync(&mut on_a);
    sync(&mut on_b);
    sync(&mut on_a);

    for root in [&a, &b] {
        assert_eq!(lines_of(root, LEARNING), ["# h", "R\ta1", "R\ta2", "R\tb1"]);
        assert_eq!(lines_of(root, WORDS), ["y", "z"]);
    }
    assert!(
        ann.remote
            .conflicts(&ann.folder)
            .expect("conflicts")
            .is_empty()
    );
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
