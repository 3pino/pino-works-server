//! Permissions of files against this server: the update from an app which synchronises the
//! execute permission only, such an app beside a new one, and what is written on the share.

#![cfg(unix)]

mod common;

use std::any::Any;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{App, client, smb_delete, smb_write};
use pinohub_sync_core::{Engine, EngineConfig, HttpRemote, RemoteError, Status, SyncReport};
use pinohub_sync_core_execute_only as before;
use pinohub_sync_protocol::api::{NewContent, Op, OpResult};
use sync_server::testing::{DevSync, Options};

/// For the devices of the app before.
struct Real(Arc<DevSync>);

impl before::testing::TestServer for Real {
    fn remote(&self, device: &str) -> Arc<dyn before::Remote> {
        Arc::new(before::HttpRemote::new(&self.0.url(), device, client()))
    }

    fn url(&self) -> String {
        self.0.url()
    }

    fn share_write(&self, folder: &str, path: &str, content: &[u8]) {
        self.share_write_unnoticed(folder, path, content);
        self.0.reconcile(folder);
    }

    fn share_write_unnoticed(&self, folder: &str, path: &str, content: &[u8]) {
        smb_write(&self.0.folder(folder), path, content);
    }

    fn share_notice(&self, folder: &str) {
        self.0.reconcile(folder);
    }

    fn share_delete(&self, folder: &str, path: &str) {
        self.share_delete_unnoticed(folder, path);
        self.0.reconcile(folder);
    }

    fn share_delete_unnoticed(&self, folder: &str, path: &str) {
        smb_delete(&self.0.folder(folder), path);
    }

    fn age_history(&self, folder: &str, by_ms: i64) {
        self.0.age_history(folder, by_ms);
    }

    fn snapshot(&self) -> Box<dyn Any> {
        Box::new(self.0.snapshot())
    }

    fn restore(&self, snapshot: Box<dyn Any>) {
        let snapshot = snapshot.downcast::<PathBuf>().expect("a snapshot");
        self.0.restore(&snapshot);
    }

    fn set_storage(&self, available: bool) {
        self.0.set_storage(available);
    }
}

type Rig = before::testing::Rig;
type Old = before::testing::Device;

fn rig() -> (Arc<DevSync>, Rig) {
    let server = Arc::new(DevSync::start(Options::default()));
    let rig = Rig::new(Arc::new(Real(server.clone())));
    (server, rig)
}

/// The same device with the app of now: its folder and its records.
fn updated(server: &DevSync, device: &Old) -> Engine {
    let mut config =
        EngineConfig::new(&device.folder, &device.root, &device.state_db, &device.name);
    config.quiet = Duration::ZERO;
    config.reserve_bytes = 0;
    let remote = HttpRemote::new(&server.url(), &device.name, client());
    Engine::open(config, Arc::new(remote)).expect("open")
}

fn sync(engine: &mut Engine) -> SyncReport {
    engine.sync_once().expect("sync")
}

fn sync_ok(engine: &mut Engine) -> SyncReport {
    let report = sync(engine);
    assert_eq!(report.status, Status::UpToDate, "{report:?}");
    report
}

/// Nothing was sent or received.
fn quiet(engine: &mut Engine) {
    let report = sync_ok(engine);
    assert!(!report.changed(), "{report:?}");
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("permissions");
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

fn write(path: &Path, content: &str, with: u32) {
    if path.exists() {
        set_mode(path, 0o600);
    }
    fs::create_dir_all(path.parent().expect("parent")).expect("folders");
    fs::write(path, content).expect("write");
    set_mode(path, with);
}

/// The shape of a folder which was copied from a drive without permissions, and which each device
/// has under its own umask.
fn mixed(number: usize) -> u32 {
    match number % 40 {
        0 => 0o777,
        1..=10 => 0o666,
        11 => 0o755,
        12..=25 => 0o664,
        26 => 0o600,
        27 => 0o444,
        _ => 0o644,
    }
}

#[test]
fn the_update_changes_nothing() {
    const FILES: usize = 3000;
    let (server, rig) = rig();
    let (mut a, mut b) = (rig.device("a"), rig.device("b"));
    let name = |n: usize| format!("{}/{n}.md", n % 30);
    for n in 0..FILES {
        write(&a.path(&name(n)), &format!("{n}"), mixed(n));
    }
    a.sync_ok();
    b.sync_ok();
    // other permissions than the other device's, but for the execute permission
    for n in (0..FILES).step_by(7) {
        let executes = mode(&b.path(&name(n))) & 0o100;
        set_mode(&b.path(&name(n)), 0o640 | executes);
    }
    b.sync_ok();
    a.sync_ok();

    let modes =
        |device: &Old| -> Vec<u32> { (0..FILES).map(|n| mode(&device.path(&name(n)))).collect() };
    let versions = || -> Vec<(String, String)> {
        let entries = rig.entries().into_iter();
        entries.map(|(path, e)| (path, e.version)).collect()
    };
    let (of_a, of_b, sent) = (modes(&a), modes(&b), versions());
    assert!(of_a != of_b, "the two differ");
    drop((a.take_engine(), b.take_engine()));

    let (mut new_a, mut new_b) = (updated(&server, &a), updated(&server, &b));
    for _ in 0..2 {
        quiet(&mut new_a);
        quiet(&mut new_b);
    }
    assert!(versions() == sent, "nothing was written to the server");
    assert!(
        modes(&a) == of_a && modes(&b) == of_b,
        "no file was changed"
    );

    // what is changed from now on is synchronised, and nothing else with it
    set_mode(&a.path(&name(1)), 0o600);
    assert_eq!(sync_ok(&mut new_a).uploaded, 1);
    sync_ok(&mut new_b);
    assert_eq!(mode(&b.path(&name(1))), 0o600);
    let differs = |x: &[u32], y: &[u32]| x.iter().zip(y).filter(|(x, y)| x != y).count();
    assert_eq!(differs(&modes(&b), &of_b), 1);
    let changed = versions();
    assert_eq!(changed.iter().filter(|v| !sent.contains(v)).count(), 1);
    quiet(&mut new_a);
    quiet(&mut new_b);
}

#[test]
fn a_device_updated_after_a_change_of_permissions_takes_it() {
    let (server, rig) = rig();
    let (mut a, mut b) = (rig.device("a"), rig.device("b"));
    drop(a.take_engine());
    let mut new_a = updated(&server, &a);
    write(&a.path("f"), "v1", 0o644);
    sync_ok(&mut new_a);
    b.sync_ok();

    // the app of before reads the change and takes nothing of it
    set_mode(&a.path("f"), 0o600);
    sync_ok(&mut new_a);
    b.sync_ok();
    assert_eq!(mode(&b.path("f")), 0o644);

    drop(b.take_engine());
    let mut new_b = updated(&server, &b);
    let report = sync_ok(&mut new_b);
    assert_eq!((report.uploaded, report.downloaded), (0, 0), "{report:?}");
    assert_eq!(mode(&b.path("f")), 0o600);

    set_mode(&b.path("f"), 0o700);
    sync_ok(&mut new_b);
    sync_ok(&mut new_a);
    assert_eq!(mode(&a.path("f")), 0o700);
    quiet(&mut new_a);
    quiet(&mut new_b);
}

#[test]
fn an_app_of_before_beside_a_new_one_loses_no_content() {
    let (server, rig) = rig();
    let (mut old, mut device) = (rig.device("old"), rig.device("new"));
    drop(device.take_engine());
    let mut engine = updated(&server, &device);
    let new = &mut engine;
    let both = |old: &Old, content: &str| {
        assert_eq!(old.read("f").as_deref(), Some(content));
        assert_eq!(device.read("f").as_deref(), Some(content));
    };

    write(&device.path("f"), "v1", 0o600);
    sync_ok(new);
    old.sync_ok();

    // the server keeps what the app of before says nothing of
    old.write("f", "from the old one");
    old.sync_ok();
    sync_ok(new);
    both(&old, "from the old one");
    assert_eq!(mode(&device.path("f")), 0o600);

    // the execute permission of the old one is taken, for those who can read; the others stay
    set_mode(&old.path("f"), 0o755);
    old.sync_ok();
    sync_ok(new);
    assert_eq!(mode(&device.path("f")), 0o700);

    // permissions here and content there, either first
    set_mode(&device.path("f"), 0o750);
    old.write("f", "again");
    sync_ok(new);
    old.sync();
    old.sync_ok();
    sync_ok(new);
    old.write("f", "and again");
    set_mode(&device.path("f"), 0o760);
    old.sync_ok();
    sync(new);
    sync_ok(new);
    old.sync_ok();
    both(&old, "and again");
    assert_eq!(mode(&device.path("f")), 0o760);
    assert!(rig.conflicts().is_empty());

    // both edit: both contents stay
    old.write("f", "the old one's");
    write(&device.path("f"), "the new one's", 0o760);
    old.sync_ok();
    sync(new);
    sync_ok(new);
    old.sync_ok();
    assert!(rig.server_has("the old one's") && rig.server_has("the new one's"));
    both(&old, "the old one's");
    assert_eq!(mode(&device.path("f")), 0o760);

    // renamed by the old one: a new file to the server, with its content
    old.rename("f", "g");
    old.sync_ok();
    sync_ok(new);
    assert_eq!(device.read("g"), old.read("g"));
    assert!(!device.exists("f"));
    quiet(new);
    assert!(!old.sync_ok().changed());
}

#[test]
fn a_change_of_permissions_alone_writes_nothing_on_the_share() {
    let server = DevSync::start(Options::default());
    let app = App::new(&server, "notes");
    let put = |app: &App, content: NewContent, base: Option<String>, mode: u32| {
        app.commit(Op::Put {
            path: "run.sh".into(),
            base,
            content: NewContent {
                executable: mode & 0o100 != 0,
                mode: Some(mode),
                ..content
            },
        })
    };
    let applied = |result: Result<OpResult, RemoteError>| match result {
        Ok(OpResult::Applied { entry }) => entry.version,
        other => panic!("{other:?}"),
    };
    let (content, next) = (app.upload("v1"), app.upload("v2"));
    let mut version = applied(put(&app, content.clone(), None, 0o644));
    let shared = server.folder(&app.folder).join("run.sh");
    let file = || fs::metadata(&shared).expect("metadata").ino();
    let (first, before) = (file(), mode(&shared));

    // from here on, the share has no room for anything
    let server = server.restart_with(Options {
        min_free_bytes: u64::MAX / 2,
        ..Options::default()
    });
    let app = app.moved_to(&server.url());
    for with in [0o755, 0o600, 0o700] {
        version = applied(put(&app, content.clone(), Some(version), with));
        assert_eq!(file(), first, "written again");
        assert_eq!(mode(&shared) & 0o100, with & 0o100);
        // what the share has of reading and writing stays
        assert_eq!(mode(&shared) & 0o666, before & 0o666);
    }
    assert_eq!(
        app.entry("run.sh").content.expect("a file").mode,
        Some(0o700)
    );

    // a content does ask for room
    let refused = put(&app, next, Some(version), 0o700);
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(fs::read_to_string(&shared).expect("read"), "v1");
}

#[test]
fn the_share_keeps_permissions() {
    let (server, rig) = rig();
    let mut device = rig.device("a");
    drop(device.take_engine());
    let mut engine = updated(&server, &device);
    write(&device.path("run.sh"), "v1", 0o750);
    sync_ok(&mut engine);
    let share = server.folder(&rig.folder);
    let shared = share.join("run.sh");
    assert_ne!(mode(&shared) & 0o100, 0);
    let on_server = || {
        let entries = rig.entries();
        let (_, entry) = entries
            .iter()
            .find(|(_, e)| e.content.is_some())
            .expect("a file");
        entry.content.clone().expect("a file")
    };

    // saved by writing another file and renaming it over this one, as many apps do
    let other = share.join(".other");
    fs::write(&other, "saved over").expect("write");
    set_mode(&other, 0o660);
    fs::rename(&other, &shared).expect("rename");
    server.reconcile(&rig.folder);
    assert!(on_server().executable);
    assert_ne!(mode(&shared) & 0o100, 0);
    sync_ok(&mut engine);
    assert_eq!(device.read("run.sh").as_deref(), Some("saved over"));
    assert_eq!(mode(&device.path("run.sh")), 0o750);

    // the permissions of the share itself are not read, but for the execute permission
    set_mode(&shared, 0o777);
    server.reconcile(&rig.folder);
    quiet(&mut engine);
    assert_eq!(mode(&device.path("run.sh")), 0o750);

    // written in place, and moved
    fs::write(&shared, "written in place").expect("write");
    server.reconcile(&rig.folder);
    sync_ok(&mut engine);
    assert_eq!(mode(&device.path("run.sh")), 0o750);
    fs::rename(&shared, share.join("moved.sh")).expect("rename");
    server.reconcile(&rig.folder);
    sync_ok(&mut engine);
    assert_eq!(mode(&device.path("moved.sh")), 0o750);
    assert!(!device.exists("run.sh"));

    // taken away on the same file: it is meant
    set_mode(&share.join("moved.sh"), 0o640);
    server.reconcile(&rig.folder);
    sync_ok(&mut engine);
    assert!(!on_server().executable);
    assert_eq!(mode(&device.path("moved.sh")), 0o640);
    quiet(&mut engine);
}
