//! What only the real server has: a share which others write to.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Write};
use std::thread;
use std::time::{Duration, Instant};

use pinohub_sync_core::{HttpRemote, Remote, RemoteError};
use pinohub_sync_protocol::api::{
    ChangesQuery, Choice, CommitRequest, CreateFolder, NewContent, Op, OpResult, PendingAction,
    PendingRequest, ResolveRequest, RestoreRequest,
};
use pinohub_sync_protocol::{Entry, EntryKind, FolderSettings, FolderState, Via, hash};
use sync_server::testing::{DevSync, Options};

const LAPTOP: &str = "laptop-device-0001";
const DESK: &str = "desk-device-000001";

fn start() -> DevSync {
    DevSync::start(Options::default())
}

fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .build()
        .expect("client")
}

/// A device and one sync folder.
struct App {
    remote: HttpRemote,
    folder: String,
}

fn register(remote: &HttpRemote, path: &str) -> Result<String, RemoteError> {
    let request = CreateFolder {
        path: path.into(),
        settings: FolderSettings::default(),
    };
    remote.create_folder(&request).map(|f| f.id)
}

impl App {
    fn new(server: &DevSync, path: &str) -> Self {
        let remote = HttpRemote::new(&server.url(), LAPTOP, client());
        let folder = register(&remote, path).expect("register");
        Self { remote, folder }
    }

    fn upload(&self, text: &str) -> NewContent {
        let hash = hash::hash_bytes(text.as_bytes());
        let bytes = text.as_bytes().to_vec();
        let size = bytes.len() as u64;
        self.remote
            .upload(&self.folder, &hash, size, Box::new(Cursor::new(bytes)))
            .expect("upload");
        NewContent {
            hash,
            size,
            executable: false,
            modified_ms: 1_700_000_000_000,
            edit_age_ms: Some(0),
        }
    }

    fn commit(&self, op: Op) -> Result<OpResult, RemoteError> {
        let request = CommitRequest {
            device: "laptop".into(),
            ops: vec![op],
            // these folders are tiny: one deletion would empty them
            allow_mass_change: true,
        };
        let mut response = self.remote.commit(&self.folder, &request)?;
        Ok(response.results.remove(0))
    }

    fn put(&self, path: &str, text: &str, base: Option<&Entry>) -> OpResult {
        let content = self.upload(text);
        self.commit(Op::Put {
            path: path.into(),
            content,
            base: base.map(|e| e.version.clone()),
        })
        .expect("commit")
    }

    fn applied(&self, path: &str, text: &str, base: Option<&Entry>) -> Entry {
        match self.put(path, text, base) {
            OpResult::Applied { entry } => entry,
            other => panic!("not applied: {other:?}"),
        }
    }

    fn delete(&self, entry: &Entry) -> OpResult {
        self.commit(Op::Delete {
            path: entry.path.clone(),
            base: entry.version.clone(),
        })
        .expect("commit")
    }

    fn entries(&self) -> BTreeMap<String, Entry> {
        let mut entries = BTreeMap::new();
        let mut since = 0;
        loop {
            let query = ChangesQuery {
                since,
                ..ChangesQuery::default()
            };
            let response = self.remote.changes(&self.folder, &query).expect("changes");
            entries.extend(response.changes.into_iter().map(|e| (e.path.clone(), e)));
            if !response.more {
                return entries;
            }
            since = response.next;
        }
    }

    fn entry(&self, path: &str) -> Entry {
        self.entries().remove(path).expect("an entry")
    }

    fn status(&self) -> FolderState {
        let query = ChangesQuery::default();
        self.remote
            .changes(&self.folder, &query)
            .expect("changes")
            .folder
            .status
    }

    fn text(&self, hash: &str) -> String {
        let mut bytes = Vec::new();
        self.remote
            .download(&self.folder, hash, &mut bytes)
            .expect("download");
        String::from_utf8(bytes).expect("text")
    }

    /// The contents a path had.
    fn history(&self, path: &str) -> Vec<String> {
        self.remote
            .versions(&self.folder, path)
            .expect("versions")
            .into_iter()
            .filter_map(|v| v.content)
            .map(|c| self.text(&c.hash))
            .collect()
    }
}

#[test]
fn a_write_to_the_share_which_is_not_read_yet_is_not_lost() {
    let server = start();
    let app = App::new(&server, "notes");
    let first = app.applied("note.md", "v1", None);
    let file = server.folder(&app.folder).join("note.md");
    // over SMB, and the server has not noticed
    fs::write(&file, "written over smb").unwrap();

    let put = app.put("note.md", "v2", Some(&first));
    assert!(matches!(put, OpResult::Stale { .. }), "{put:?}");
    let delete = app.delete(&first);
    assert!(matches!(delete, OpResult::Stale { .. }), "{delete:?}");
    let restore = app.remote.restore(
        &app.folder,
        &RestoreRequest {
            path: "note.md".into(),
            version: first.version.clone(),
            current_version: Some(first.version.clone()),
        },
    );
    assert!(matches!(restore, Err(RemoteError::Stale)), "{restore:?}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "written over smb");

    server.reconcile(&app.folder);
    let read = app.entry("note.md");
    assert_eq!(read.author.via, Via::Share);
    assert_eq!(app.history("note.md"), ["written over smb", "v1"]);
    let delete = app.delete(&read);
    assert!(matches!(delete, OpResult::Applied { .. }), "{delete:?}");
    assert!(!file.exists());
}

#[test]
fn a_version_is_not_restored_beside_another_spelling_of_its_name() {
    let server = start();
    let app = App::new(&server, "notes");
    let first = app.applied("Note.md", "v1", None);
    let delete = app.delete(&first);
    assert!(matches!(delete, OpResult::Applied { .. }), "{delete:?}");
    app.applied("note.md", "v2", None);

    let restore = app.remote.restore(
        &app.folder,
        &RestoreRequest {
            path: "Note.md".into(),
            version: first.version.clone(),
            current_version: None,
        },
    );
    assert!(
        matches!(&restore, Err(RemoteError::Api { code, .. }) if code == "name_taken"),
        "{restore:?}"
    );
    assert!(!server.folder(&app.folder).join("Note.md").exists());
}

#[test]
fn choosing_a_conflict_does_not_replace_an_unread_write() {
    let server = start();
    let app = App::new(&server, "notes");
    let first = app.applied("note.md", "v1", None);
    let second = app.applied("note.md", "v2", Some(&first));
    let put = app.put("note.md", "other", Some(&first));
    let OpResult::Conflict { conflict_id, .. } = put else {
        panic!("not a conflict: {put:?}");
    };
    let file = server.folder(&app.folder).join("note.md");
    fs::write(&file, "written over smb").unwrap();

    let request = ResolveRequest {
        choice: Choice::Conflict,
        current_version: Some(second.version),
    };
    let resolve = app.remote.resolve(&app.folder, &conflict_id, &request);
    assert!(matches!(resolve, Err(RemoteError::Stale)), "{resolve:?}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "written over smb");
    assert_eq!(app.remote.conflicts(&app.folder).unwrap().len(), 1);
}

#[test]
fn a_folder_with_an_unread_file_is_not_removed() {
    let server = start();
    let app = App::new(&server, "notes");
    let made = app.commit(Op::Mkdir { path: "sub".into() }).unwrap();
    let OpResult::Applied { entry } = made else {
        panic!("not made: {made:?}");
    };
    let file = server.folder(&app.folder).join("sub/new.md");
    fs::write(&file, "new").unwrap();
    let delete = app.delete(&entry);
    assert!(matches!(delete, OpResult::Stale { .. }), "{delete:?}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "new");
}

#[test]
fn a_sync_folder_which_is_gone_is_not_made_again() {
    let server = start();
    let app = App::new(&server, "work/notes");
    let first = app.applied("note.md", "v1", None);
    let root = server.folder(&app.folder);
    let away = root.with_file_name("renamed");
    fs::rename(&root, &away).unwrap();

    let content = app.upload("v2");
    let put = app.commit(Op::Put {
        path: "note.md".into(),
        content,
        base: Some(first.version.clone()),
    });
    assert!(matches!(put, Err(RemoteError::FolderMissing)), "{put:?}");
    server.reconcile(&app.folder);
    assert!(!root.exists());
    assert_eq!(app.status(), FolderState::Missing);
    assert_eq!(app.entry("note.md").version, first.version);

    fs::rename(&away, &root).unwrap();
    app.applied("note.md", "v2", Some(&first));
    assert_eq!(app.status(), FolderState::Ok);
}

fn confirmation(app: &App) -> (u64, u64, String) {
    match app.status() {
        FolderState::NeedsConfirm { counts, token } => (counts.deleted, counts.changed, token),
        other => panic!("no confirmation: {other:?}"),
    }
}

#[test]
fn undoing_a_large_change_of_the_share_keeps_what_was_there() {
    let server = start();
    let app = App::new(&server, "notes");
    let root = server.folder(&app.folder);
    for i in 0..40 {
        fs::write(root.join(format!("f{i:02}.md")), format!("content {i}")).unwrap();
    }
    server.reconcile(&app.folder);
    assert_eq!(app.entries().len(), 40);

    for i in 0..40 {
        fs::write(root.join(format!("f{i:02}.md")), format!("encrypted {i}")).unwrap();
    }
    fs::create_dir(root.join("added")).unwrap();
    fs::write(root.join("added/ransom.txt"), "pay").unwrap();
    server.reconcile(&app.folder);
    let (deleted, changed, token) = confirmation(&app);
    assert_eq!((deleted, changed), (0, 40));
    assert_eq!(
        app.entries().len(),
        40,
        "nothing is recorded while it waits"
    );

    let answer = |token: &str, action| {
        let request = PendingRequest {
            action,
            token: token.into(),
        };
        app.remote.pending(&app.folder, &request)
    };
    let other = answer("another", PendingAction::Apply);
    assert!(matches!(other, Err(RemoteError::Stale)), "{other:?}");
    answer(&token, PendingAction::Restore).expect("undo");

    assert_eq!(app.status(), FolderState::Ok);
    assert_eq!(
        fs::read_to_string(root.join("f07.md")).unwrap(),
        "content 7"
    );
    assert!(!root.join("added").exists());
    assert_eq!(app.history("f07.md"), ["encrypted 7", "content 7"]);
    assert_eq!(app.history("added/ransom.txt"), ["pay"]);
}

#[test]
fn a_large_deletion_on_the_share_waits_until_it_is_applied() {
    let server = start();
    let app = App::new(&server, "notes");
    let root = server.folder(&app.folder);
    fs::write(root.join("a.md"), "a").unwrap();
    fs::write(root.join("b.md"), "b").unwrap();
    server.reconcile(&app.folder);
    fs::remove_file(root.join("a.md")).unwrap();
    fs::remove_file(root.join("b.md")).unwrap();
    server.reconcile(&app.folder);
    let (deleted, _, token) = confirmation(&app);
    assert_eq!(deleted, 2);
    assert_eq!(app.entry("a.md").kind, EntryKind::File);

    let request = PendingRequest {
        action: PendingAction::Apply,
        token,
    };
    app.remote.pending(&app.folder, &request).expect("apply");
    assert_eq!(app.entry("a.md").kind, EntryKind::Deleted);
    assert_eq!(app.history("a.md"), ["a"]);
}

#[test]
fn a_late_write_to_a_replaced_file_is_kept() {
    let server = start();
    let app = App::new(&server, "notes");
    let first = app.applied("log.md", "v1", None);
    let file = server.folder(&app.folder).join("log.md");
    // a program which has the file open while it is replaced
    let mut open = fs::File::options().append(true).open(&file).unwrap();
    app.applied("log.md", "v2", Some(&first));
    open.write_all(b" and a late line").unwrap();

    let kept = || -> Vec<String> {
        let conflicts = app.remote.conflicts(&app.folder).unwrap();
        conflicts
            .iter()
            .map(|c| app.text(&c.content.hash))
            .collect()
    };
    server.check_asides();
    server.check_asides();
    assert_eq!(kept(), ["v1 and a late line"]);
    // it is still open after the first look
    open.write_all(b" and another").unwrap();
    drop(open);
    server.check_asides();
    assert_eq!(
        kept(),
        ["v1 and a late line", "v1 and a late line and another"]
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "v2");
}

#[test]
fn after_an_older_db_is_put_back_the_share_is_read_before_answering() {
    let server = start();
    let app = App::new(&server, "notes");
    let first = app.applied("note.md", "v1", None);
    let old = server.snapshot();
    app.applied("note.md", "v2", Some(&first));
    server.restore(&old);
    assert_eq!(app.text(&app.entry("note.md").content.unwrap().hash), "v1");

    let server = server.restart();
    let app = App {
        remote: HttpRemote::new(&server.url(), LAPTOP, client()),
        folder: app.folder,
    };
    assert_eq!(app.text(&app.entry("note.md").content.unwrap().hash), "v2");
}

#[test]
fn nothing_is_received_when_the_space_is_short() {
    let server = DevSync::start(Options {
        min_free_bytes: u64::MAX / 2,
        ..Options::default()
    });
    let app = App::new(&server, "notes");
    let hash = hash::hash_bytes(b"ok");
    let upload = app
        .remote
        .upload(&app.folder, &hash, 2, Box::new(Cursor::new(b"ok".to_vec())));
    assert!(
        matches!(upload, Err(RemoteError::InsufficientStorage)),
        "{upload:?}"
    );
}

#[test]
fn what_is_received_is_checked() {
    let server = start();
    let app = App::new(&server, "notes");
    let wrong = hash::hash_bytes(b"something else");
    let upload = app.remote.upload(
        &app.folder,
        &wrong,
        2,
        Box::new(Cursor::new(b"ok".to_vec())),
    );
    assert!(
        matches!(upload, Err(RemoteError::HashMismatch)),
        "{upload:?}"
    );
    let download = app.remote.download(&app.folder, &wrong, &mut Vec::new());
    assert!(
        matches!(download, Err(RemoteError::NotFound)),
        "{download:?}"
    );
    let missing = app
        .remote
        .missing_content(&app.folder, std::slice::from_ref(&wrong))
        .unwrap();
    assert_eq!(missing, [wrong]);
}

fn code(result: Result<String, RemoteError>) -> String {
    match result {
        Err(RemoteError::Api { code, .. }) => code,
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn which_folders_can_be_registered() {
    let server = start();
    let app = App::new(&server, "a/b");
    let remote = &app.remote;
    assert_eq!(register(remote, "a/b").unwrap(), app.folder);
    assert_eq!(code(register(remote, "a")), "folder_overlap");
    assert_eq!(code(register(remote, "a/b/c")), "folder_overlap");
    assert_eq!(code(register(remote, "A/B")), "folder_overlap");
    assert_eq!(code(register(remote, "A/x")), "name_taken");
    assert_eq!(code(register(remote, "Attachments/x")), "invalid_path");
    assert_eq!(code(register(remote, "../out")), "invalid_path");
    assert_eq!(code(register(remote, ".disnans-sync")), "invalid_path");
    // unregistering leaves the files
    app.applied("note.md", "kept", None);
    let file = server.folder(&app.folder).join("note.md");
    remote.delete_folder(&app.folder).unwrap();
    assert_eq!(fs::read_to_string(file).unwrap(), "kept");
    assert_ne!(register(remote, "a/b").unwrap(), app.folder);
}

#[test]
fn a_device_of_another_protocol_is_told_to_update() {
    let server = start();
    let url = format!("{}/pinohub/api/sync/folders", server.url());
    for version in [Some("0"), None] {
        let mut request = client().post(&url).body("{}");
        if let Some(version) = version {
            request = request.header("x-pino-sync-protocol", version);
        }
        let response = request.send().unwrap();
        assert_eq!(response.status().as_u16(), 426);
        assert!(response.text().unwrap().contains("upgrade_required"));
    }
}

#[test]
fn a_value_the_server_does_not_know_is_a_bad_request() {
    let server = start();
    let url = format!("{}/pinohub/api/sync/folders", server.url());
    for body in [
        r#"{"path":"notes","settings":{"conflict":"ask_later","excludes":[]}}"#,
        r#"{"path":1}"#,
    ] {
        let response = client()
            .post(&url)
            .header("x-pino-sync-protocol", "1")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .unwrap();
        assert_eq!(response.status().as_u16(), 400, "{body}");
        assert!(response.text().unwrap().contains("bad_request"));
    }
    assert!(!server.share().join("public/notes").exists());
}

/// The data of the messages which wait for a device.
fn told(server: &DevSync, device: &str) -> Vec<serde_json::Value> {
    let pool = &server.pinohub().state().pool;
    server
        .block_on(pinohub_server::push::pending(pool, "dev@local", device, 0))
        .unwrap()
        .into_iter()
        .map(|m| m.data)
        .collect()
}

#[test]
fn devices_which_read_a_folder_are_told_about_changes() {
    let server = start();
    // the user is known from a first request on; then pinohub's devices can be recorded
    let app = App::new(&server, "notes");
    let pool = &server.pinohub().state().pool;
    for device in [LAPTOP, DESK] {
        let registered = server.block_on(pinohub_server::push::register_device(
            pool,
            device,
            "dev@local",
            device,
            "linux",
        ));
        assert!(registered.is_ok());
    }
    let desk = App {
        remote: HttpRemote::new(&server.url(), DESK, client()),
        folder: app.folder.clone(),
    };
    app.entries();
    desk.entries();

    app.applied("note.md", "from the laptop", None);
    let notice = serde_json::json!({ "type": "sync", "folder": app.folder });
    assert_eq!(told(&server, DESK), std::slice::from_ref(&notice));
    assert!(told(&server, LAPTOP).is_empty());

    fs::write(server.folder(&app.folder).join("smb.md"), "over smb").unwrap();
    server.reconcile(&app.folder);
    assert_eq!(told(&server, LAPTOP), [notice]);
}

fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(Instant::now() < end, "timed out: {what}");
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn the_share_is_watched() {
    let server = DevSync::start(Options {
        settle: Duration::from_millis(500),
        watch: true,
        ..Options::default()
    });
    let app = App::new(&server, "notes");
    let root = server.folder(&app.folder);
    let text = |path: &str| {
        let entry = app.entries().remove(path)?;
        entry.content.map(|c| app.text(&c.hash))
    };
    // long enough for the watch to begin
    thread::sleep(Duration::from_secs(3));
    fs::write(root.join("kept.md"), "kept").unwrap();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("sub/a.md"), "over smb").unwrap();
    wait_for("the new file", || text("sub/a.md"));

    // a file which is still open is not read, however long it is still
    let mut open = fs::File::create(root.join("big.bin")).unwrap();
    open.write_all(b"half").unwrap();
    thread::sleep(Duration::from_secs(3));
    assert!(text("big.bin").is_none());
    open.write_all(b" and the rest").unwrap();
    drop(open);
    let found = wait_for("the closed file", || text("big.bin"));
    assert_eq!(found, "half and the rest");

    fs::remove_file(root.join("sub/a.md")).unwrap();
    wait_for("the deletion", || {
        (app.entry("sub/a.md").kind == EntryKind::Deleted).then_some(())
    });
}
