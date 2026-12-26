//! What stops, failures and writers which do not rest do to a server.
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use common::{App, confirmation, start, wait_for};
use pinohub_sync_core::Remote;
use pinohub_sync_protocol::api::{Op, OpResult, PendingAction, RestoreRequest};
use pinohub_sync_protocol::{Entry, EntryKind, Failure, FolderState, hash};
use sync_server::testing::{DevSync, Options};

const TEMP: &str = ".disnans-tmp-sync-";

/// The server's temporary files left in a folder of the share.
fn temporary_files(folder: &Path) -> Vec<String> {
    fs::read_dir(folder)
        .expect("read the folder")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(TEMP))
        .collect()
}

/// Makes the stored content other than it says, so that writing it to the share fails.
fn damage(server: &DevSync, content: &str) {
    let hash = hash::hash_bytes(content.as_bytes());
    let object = server
        .share()
        .join(".disnans-sync/objects")
        .join(&hash[..2])
        .join(&hash);
    fs::write(object, "x".repeat(content.len())).expect("damage");
}

#[test]
fn what_a_failed_write_leaves_is_not_published() {
    let server = start();
    let app = App::new(&server, "notes");
    let first = app.applied("note.md", "v1", None);
    let root = server.folder(&app.folder);

    // a new file, and the replacement of one
    for (path, text, base) in [
        ("new.md", "brand new", None),
        ("note.md", "v2", Some(&first)),
    ] {
        let content = app.upload(text);
        damage(&server, text);
        let put = app.commit(Op::Put {
            path: path.into(),
            content,
            base: base.map(|e: &Entry| e.version.clone()),
        });
        let other = matches!(
            put,
            Ok(OpResult::Failed {
                reason: Failure::Other,
                ..
            })
        );
        assert!(other, "{put:?}");
    }
    server.check_asides();
    server.check_asides();
    server.reconcile(&app.folder);

    assert!(!root.join("new.md").exists());
    assert_eq!(fs::read_to_string(root.join("note.md")).unwrap(), "v1");
    assert_eq!(temporary_files(&root), Vec::<String>::new());
    assert_eq!(app.remote.conflicts(&app.folder).unwrap(), []);
    assert_eq!(app.entries().keys().collect::<Vec<_>>(), ["note.md"]);
}

#[test]
fn an_operation_which_cannot_be_carried_out_says_why() {
    let server = start();
    let app = App::new(&server, "notes");
    let first = app.applied("z/a.md", "v1", None);
    let root = server.folder(&app.folder);
    let closed = ReadOnly::new(root.join("z"));

    let put = app.put("z/a.md", "v2", Some(&first));
    let not_permitted = matches!(
        put,
        OpResult::Failed {
            reason: Failure::Permission,
            ..
        }
    );
    assert!(not_permitted, "{put:?}");
    assert_eq!(app.entry("z/a.md"), first);
    // the others are not held back
    app.applied("b.md", "b", None);
    drop(closed);
    app.applied("z/a.md", "v2", Some(&first));
}

#[test]
fn a_new_file_which_cannot_be_read_does_not_hold_back_deletions() {
    let server = start();
    let app = App::new(&server, "notes");
    let root = server.folder(&app.folder);
    for name in ["a.md", "b.md"] {
        fs::write(root.join(name), name).unwrap();
    }
    server.reconcile(&app.folder);

    let closed = root.join("closed.md");
    fs::write(&closed, "closed").unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    fs::remove_file(root.join("a.md")).unwrap();
    server.reconcile(&app.folder);

    assert_eq!(app.entry("a.md").kind, EntryKind::Deleted);
    assert!(!app.entries().contains_key("closed.md"));
}

/// The directory of a server which is to run in a process of its own.
const SERVE_IN: &str = "SYNC_TEST_SERVE_IN";

/// Not a test by itself: a server in a process of its own, for the test which kills one.
#[test]
fn a_server_to_be_killed() {
    let Some(dir) = env::var_os(SERVE_IN).map(PathBuf::from) else {
        return;
    };
    let server = DevSync::start_in(&dir, Options::default());
    fs::write(dir.join("url.new"), server.url()).expect("url");
    fs::rename(dir.join("url.new"), dir.join("url")).expect("url");
    loop {
        thread::park();
    }
}

struct Process(Child);

impl Process {
    /// Starts [`a_server_to_be_killed`] on `dir` and returns it with its address.
    fn serve(dir: &Path) -> (Self, String) {
        let _ = fs::remove_file(dir.join("url"));
        let child = Command::new(env::current_exe().expect("this test"))
            .args(["--exact", "a_server_to_be_killed", "--nocapture"])
            .env(SERVE_IN, dir)
            .spawn()
            .expect("start a server");
        let server = Self(child);
        let url = wait_for("the server", || fs::read_to_string(dir.join("url")).ok());
        (server, url)
    }

    /// SIGKILL.
    fn kill(mut self) {
        self.0.kill().expect("kill");
        self.0.wait().expect("wait");
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_write_cut_off_by_a_stop_is_not_published() {
    const SIZE: usize = 32 << 20;
    let dir = tempfile::tempdir().expect("temporary directory");
    let (mut server, mut url) = Process::serve(dir.path());
    let mut app = App::at(&url, "notes");
    let old = app.applied("old.bin", "old content", None);
    let root = dir.path().join("share/public/notes");
    let new_hash = hash::hash_bytes(&vec![1; SIZE]);
    let replacing_hash = hash::hash_bytes(&vec![2; SIZE]);
    let old_hash = hash::hash_bytes(b"old content");

    // stopped while a new file is written, then while one is replaced
    for (path, byte, base) in [("new.bin", 1, None), ("old.bin", 2, Some(old.version))] {
        let content = app.upload_bytes(vec![byte; SIZE]);
        let sender = app.moved_to(&url);
        let commit = thread::spawn(move || {
            // no answer comes from a server which is killed
            let _ = sender.commit(Op::Put {
                path: path.into(),
                content,
                base,
            });
        });
        let end = Instant::now() + Duration::from_secs(60);
        while !commit.is_finished() && Instant::now() < end {
            let half_written = temporary_files(&root).iter().any(|name| {
                fs::metadata(root.join(name)).is_ok_and(|m| m.len() > 0 && m.len() < SIZE as u64)
            });
            if half_written {
                break;
            }
            thread::sleep(Duration::from_micros(200));
        }
        server.kill();
        commit.join().expect("commit");
        (server, url) = Process::serve(dir.path());
        app = app.moved_to(&url);

        let entries = app.entries();
        let hash_of = |path: &str| {
            entries
                .get(path)
                .filter(|e| e.kind == EntryKind::File)
                .and_then(|e| e.content.as_ref())
                .map(|c| c.hash.clone())
        };
        let on_share = |path: &str| fs::read(root.join(path)).ok().map(|b| hash::hash_bytes(&b));
        let new = on_share("new.bin");
        assert!(
            new.is_none() || new.as_ref() == Some(&new_hash),
            "new.bin is cut off"
        );
        assert_eq!(hash_of("new.bin"), new);
        let replaced = on_share("old.bin");
        assert!(
            replaced.as_ref() == Some(&old_hash) || replaced.as_ref() == Some(&replacing_hash),
            "old.bin is cut off"
        );
        assert_eq!(hash_of("old.bin"), replaced);
        for conflict in app.remote.conflicts(&app.folder).unwrap() {
            let kept = conflict.content.hash;
            assert!(
                [&new_hash, &replacing_hash, &old_hash].contains(&&kept),
                "a cut off content is kept as a conflict"
            );
        }
        assert_eq!(temporary_files(&root), Vec::<String>::new());
    }
    drop(server);
}

/// 100 files in two folders, then all of them rewritten on the share: a large change which waits.
/// `z/` holds few enough that what is left of an undo there would not be a large change by itself.
fn rewritten(server: &DevSync) -> (App, PathBuf, BTreeMap<String, Entry>) {
    rewritten_with(server, &[])
}

/// As [`rewritten`], where the change also adds files under new names.
fn rewritten_with(server: &DevSync, added: &[&str]) -> (App, PathBuf, BTreeMap<String, Entry>) {
    let app = App::new(server, "notes");
    let root = server.folder(&app.folder);
    let write = |text: &str| {
        for (dir, count) in [("a", 80), ("z", 20)] {
            fs::create_dir_all(root.join(dir)).unwrap();
            for i in 0..count {
                let name = format!("{dir}/{i:02}");
                fs::write(root.join(&name), format!("{text} {name}")).unwrap();
            }
        }
    };
    write("content");
    server.reconcile(&app.folder);
    let before = app.entries();
    assert_eq!(before.len(), 102);
    write("encrypted");
    for name in added {
        fs::write(root.join(name), "pay").unwrap();
    }
    server.reconcile(&app.folder);
    assert_eq!(confirmation(&app).1, 100);
    (app, root, before)
}

fn assert_all_content(app: &App, root: &Path, before: &BTreeMap<String, Entry>) {
    for (path, entry) in before {
        if entry.kind == EntryKind::File {
            let text = fs::read_to_string(root.join(path)).unwrap();
            assert_eq!(text, format!("content {path}"));
        }
    }
    assert_eq!(&app.entries(), before, "the index has not changed");
}

/// Keeps a folder from being written while it lives.
struct ReadOnly(PathBuf);

impl ReadOnly {
    fn new(path: PathBuf) -> Self {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o555)).unwrap();
        Self(path)
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn an_undo_which_fails_half_way_keeps_waiting_and_is_finished_later() {
    let server = start();
    let (app, root, before) = rewritten(&server);
    let token = confirmation(&app).2;
    let closed = ReadOnly::new(root.join("z"));
    let undo = app.answer(&token, PendingAction::Restore);
    assert!(undo.is_err(), "{undo:?}");

    server.reconcile(&app.folder);
    assert_eq!(confirmation(&app).1, 20);
    assert_eq!(app.entries(), before, "nothing of it is in the index");

    // also after a restart
    let server = server.restart();
    let app = app.moved_to(&server.url());
    assert_eq!(confirmation(&app).1, 20);
    assert_eq!(app.entries(), before);

    drop(closed);
    server.reconcile(&app.folder);
    assert_eq!(app.status(), FolderState::Ok);
    assert_all_content(&app, &root, &before);
    assert_eq!(app.history("z/07"), ["encrypted z/07", "content z/07"]);
}

#[test]
fn a_write_during_an_undo_is_taken_in() {
    let server = start();
    let (app, root, before) = rewritten(&server);
    let token = confirmation(&app).2;

    // the undo begins and waits for the share
    let held = server.hold_share();
    let sender = app.moved_to(&server.url());
    let shown = token.clone();
    let undo = thread::spawn(move || sender.answer(&shown, PendingAction::Restore));
    thread::sleep(Duration::from_secs(5));
    fs::write(root.join("z/15"), "written meanwhile").unwrap();
    drop(held);
    undo.join().expect("answer").expect("undo");

    server.reconcile(&app.folder);
    assert_eq!(app.status(), FolderState::Ok);
    assert_saved(&app, &root, "z/15", "written meanwhile");
    assert_saved(&app, &root, "z/16", "content z/16");
    assert_eq!(app.entry("z/16"), before["z/16"]);
    assert_eq!(
        app.history("z/15"),
        ["written meanwhile", "encrypted z/15", "content z/15"]
    );
}

/// The share and the index both have `text` at `path`.
fn assert_saved(app: &App, root: &Path, path: &str, text: &str) {
    assert_eq!(fs::read_to_string(root.join(path)).unwrap(), text, "{path}");
    let content = app.entry(path).content.expect("content");
    assert_eq!(app.text(&content.hash), text, "{path}");
}

/// A program which was not done yet writes many files while the undo runs.
#[test]
fn many_files_written_during_an_undo_wait_again() {
    let server = start();
    let (app, root, before) = rewritten(&server);
    let token = confirmation(&app).2;

    let held = server.hold_share();
    let sender = app.moved_to(&server.url());
    let undo = thread::spawn(move || sender.answer(&token, PendingAction::Restore));
    thread::sleep(Duration::from_secs(5));
    for i in 0..50 {
        fs::write(root.join(format!("a/{i:02}")), format!("again {i}")).unwrap();
    }
    drop(held);
    undo.join().expect("answer").expect("undo");

    server.reconcile(&app.folder);
    assert_eq!(confirmation(&app).1, 50);
    assert_eq!(app.entries(), before, "the new writes wait too");
    assert_eq!(fs::read_to_string(root.join("a/07")).unwrap(), "again 7");
    assert_eq!(
        fs::read_to_string(root.join("a/70")).unwrap(),
        "content a/70"
    );
}

#[test]
fn a_file_saved_after_an_undo_stopped_is_taken_in() {
    let server = start();
    let (app, root, _) = rewritten(&server);
    let token = confirmation(&app).2;
    let closed = ReadOnly::new(root.join("z"));
    assert!(app.answer(&token, PendingAction::Restore).is_err());

    // a person saves over a file which the undo has not put back yet
    fs::write(root.join("z/05"), "saved by hand").unwrap();
    drop(closed);
    server.reconcile(&app.folder);

    assert_eq!(app.status(), FolderState::Ok);
    assert_saved(&app, &root, "z/05", "saved by hand");
    assert_saved(&app, &root, "z/06", "content z/06");
    assert_eq!(
        app.history("z/05"),
        ["saved by hand", "encrypted z/05", "content z/05"]
    );
}

/// The same for a file which the undo would take away.
#[test]
fn an_added_file_saved_after_an_undo_stopped_stays() {
    let server = start();
    let (app, root, _) = rewritten_with(&server, &["z/ransom"]);
    let token = confirmation(&app).2;
    let closed = ReadOnly::new(root.join("z"));
    assert!(app.answer(&token, PendingAction::Restore).is_err());

    fs::write(root.join("z/ransom"), "my notes").unwrap();
    drop(closed);
    server.reconcile(&app.folder);

    assert_eq!(app.status(), FolderState::Ok);
    assert_saved(&app, &root, "z/ransom", "my notes");
    assert_saved(&app, &root, "z/05", "content z/05");
}

#[test]
fn files_added_while_a_change_waits_are_not_taken_away() {
    let server = start();
    let (app, root, _) = rewritten_with(&server, &["a/ransom"]);
    // saved over SMB while the change waits: a new file, and one in a new folder
    fs::write(root.join("new.md"), "new work").unwrap();
    fs::create_dir(root.join("work")).unwrap();
    fs::write(root.join("work/plan.md"), "plan").unwrap();
    server.reconcile(&app.folder);
    // what was added with the change stays known over a restart
    let server = server.restart();
    let app = app.moved_to(&server.url());
    let (_, changed, token) = confirmation(&app);
    assert_eq!(changed, 100);
    app.answer(&token, PendingAction::Restore).expect("undo");

    assert_eq!(app.status(), FolderState::Ok);
    assert_saved(&app, &root, "new.md", "new work");
    assert_saved(&app, &root, "work/plan.md", "plan");
    assert_saved(&app, &root, "a/05", "content a/05");

    // what the change added is taken away, and can be brought back from its history
    assert!(!root.join("a/ransom").exists());
    let gone = app.entry("a/ransom");
    assert_eq!(gone.kind, EntryKind::Deleted);
    assert_eq!(app.history("a/ransom"), ["pay"]);
    let versions = app
        .remote
        .versions(&app.folder, "a/ransom")
        .expect("versions");
    let kept = versions.iter().find(|v| v.content.is_some()).expect("kept");
    let request = RestoreRequest {
        path: "a/ransom".into(),
        version: kept.version.clone(),
        current_version: None,
    };
    app.remote.restore(&app.folder, &request).expect("restore");
    assert_saved(&app, &root, "a/ransom", "pay");
}

/// Ten files in a folder, all of them deleted on the share: a change which waits as it empties it.
fn emptied(server: &DevSync) -> (App, PathBuf, String) {
    let app = App::new(server, "notes");
    let root = server.folder(&app.folder);
    for i in 0..10 {
        fs::write(root.join(format!("f{i}")), format!("content {i}")).unwrap();
    }
    server.reconcile(&app.folder);
    for i in 0..10 {
        fs::remove_file(root.join(format!("f{i}"))).unwrap();
    }
    server.reconcile(&app.folder);
    let (deleted, _, token) = confirmation(&app);
    assert_eq!(deleted, 10);
    (app, root, token)
}

#[test]
fn a_new_file_does_not_let_a_waiting_deletion_through() {
    let server = start();
    let (app, root, token) = emptied(&server);
    fs::write(root.join("new.md"), "new work").unwrap();
    server.reconcile(&app.folder);
    assert_eq!(confirmation(&app), (10, 0, token.clone()), "it still waits");

    app.answer(&token, PendingAction::Restore).expect("undo");
    assert_eq!(app.status(), FolderState::Ok);
    assert_saved(&app, &root, "new.md", "new work");
    assert_saved(&app, &root, "f3", "content 3");
}

#[test]
fn a_file_saved_under_a_deleted_name_while_it_waits_is_kept() {
    let server = start();
    let (app, root, token) = emptied(&server);
    fs::write(root.join("f3"), "new work").unwrap();
    server.reconcile(&app.folder);
    assert_eq!(confirmation(&app), (10, 0, token.clone()), "it still waits");

    app.answer(&token, PendingAction::Restore).expect("undo");
    assert_eq!(app.status(), FolderState::Ok);
    assert_saved(&app, &root, "f3", "new work");
    assert_saved(&app, &root, "f4", "content 4");
    assert_eq!(app.history("f3"), ["new work", "content 3"]);
}

#[test]
fn an_undo_which_did_not_finish_can_be_given_up() {
    let server = start();
    let (app, root, _) = rewritten(&server);
    let token = confirmation(&app).2;
    let closed = ReadOnly::new(root.join("z"));
    assert!(app.answer(&token, PendingAction::Restore).is_err());

    let token = confirmation(&app).2;
    app.answer(&token, PendingAction::Apply).expect("apply");
    assert_eq!(app.status(), FolderState::Ok);
    let z = app.entry("z/07").content.expect("content");
    assert_eq!(app.text(&z.hash), "encrypted z/07");
    drop(closed);
    server.reconcile(&app.folder);
    assert_eq!(
        fs::read_to_string(root.join("z/07")).unwrap(),
        "encrypted z/07"
    );
}

/// Appends to a log and makes files which are excluded, until told to stop.
fn keep_writing(root: PathBuf, stop: Arc<AtomicBool>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut n = 0;
        while !stop.load(Ordering::Relaxed) {
            let mut log = fs::File::options()
                .create(true)
                .append(true)
                .open(root.join("log.txt"))
                .unwrap();
            writeln!(log, "line {n}").unwrap();
            drop(log);
            fs::write(root.join(format!("scratch-{n}.tmp")), "scratch").unwrap();
            n += 1;
            thread::sleep(Duration::from_millis(500));
        }
    })
}

#[test]
fn a_file_which_keeps_being_written_does_not_hold_back_the_others() {
    let server = DevSync::start(Options {
        settle: Duration::from_secs(2),
        watch: true,
        ..Options::default()
    });
    let app = App::new(&server, "notes");
    let root = server.folder(&app.folder);
    // long enough for the watch to begin
    thread::sleep(Duration::from_secs(3));
    for name in ["old.md", "b.md", "c.md"] {
        fs::write(root.join(name), name).unwrap();
    }
    wait_for("the first files", || {
        (app.entries().len() == 3).then_some(())
    });

    let stop = Arc::new(AtomicBool::new(false));
    let writer = keep_writing(root.clone(), stop.clone());
    thread::sleep(Duration::from_secs(2));
    fs::write(root.join("new.md"), "new").unwrap();
    fs::remove_file(root.join("old.md")).unwrap();
    wait_for("the other changes", || {
        let entries = app.entries();
        let added = entries.contains_key("new.md");
        let deleted = entries["old.md"].kind == EntryKind::Deleted;
        (added && deleted).then_some(())
    });
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
}

#[test]
fn a_large_change_which_is_still_going_on_is_not_recorded_in_parts() {
    let settle = Duration::from_secs(3);
    let server = DevSync::start(Options {
        settle,
        ..Options::default()
    });
    let app = App::new(&server, "notes");
    let root = server.folder(&app.folder);
    let write = |range: std::ops::Range<u32>, text: &str| {
        for i in range {
            fs::write(root.join(format!("f{i:02}")), format!("{text} {i}")).unwrap();
        }
    };
    let still = || thread::sleep(settle + Duration::from_millis(500));
    write(0..100, "one");
    still();
    server.reconcile(&app.folder);
    let before = app.entries();
    assert_eq!(before.len(), 100);

    write(0..100, "two");
    still();
    // most are being written again when the share is read
    write(0..80, "three");
    server.reconcile(&app.folder);
    assert_eq!(app.entries(), before, "a part of the change is recorded");

    still();
    server.reconcile(&app.folder);
    assert_eq!(confirmation(&app).1, 100);
    assert_eq!(app.entries(), before);
}
