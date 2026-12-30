//! Pinohub Sync with Disnans' SMB support on a share with ACLs, as in production. There the
//! group bits of a file's mode are the ACL's mask and say nothing about who may run it.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::Cursor;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use pinohub_sync_core::{HttpRemote, Remote};
use pinohub_sync_protocol::api::{
    ChangesQuery, CommitRequest, CreateFolder, NewContent, Op, OpResult,
};
use pinohub_sync_protocol::{Entry, FolderSettings, hash};
use sqlx::{Connection, SqliteConnection};

const SHARE_ID: &str = "sync-smb-test";

fn wait_for<T>(what: &str, log: &Path, mut check: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(
            Instant::now() < end,
            "timed out: {what}\n{}",
            fs::read_to_string(log).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .build()
        .expect("client")
}

fn output(program: &str, args: &[&str]) -> String {
    let out = Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("{program}: {e}"));
    assert!(out.status.success(), "{program} {args:?}: {out:?}");
    String::from_utf8(out.stdout)
        .expect("text")
        .trim()
        .to_owned()
}

/// The server's process.
struct Server {
    child: Child,
    url: String,
    log: PathBuf,
}

impl Server {
    /// `share`: with the external share, Disnans' SMB support and Pinohub Sync.
    fn start(dir: &Path, share: Option<&Path>) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("a free port")
            .port();
        let log = dir.join("server.log");
        let out = fs::File::create(&log).expect("log");
        let mut command = Command::new(env!("CARGO_BIN_EXE_pino-works-server"));
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("PINO_DATA_DIR", dir.join("data"))
            .env("PINO_BIND", format!("127.0.0.1:{port}"))
            .env("PINO_DEV", "1")
            .env("PINO_TAILSCALE_SOCKET", "/nonexistent")
            .env("DISNANS_BACKUP", "0")
            .stdout(Stdio::from(out.try_clone().expect("log")))
            .stderr(Stdio::from(out));
        if let Some(share) = share {
            command
                .env("DISNANS_SHARED_DIR", share)
                .env("DISNANS_SHARED_ID", SHARE_ID)
                .env("DISNANS_SHARED_MODE", "external")
                .env("DISNANS_SMB_GROUP", output("id", &["-gn"]))
                .env("PINOHUB_SYNC", "1");
        }
        let mut server = Self {
            child: command.spawn().expect("start the server"),
            url: format!("http://127.0.0.1:{port}"),
            log,
        };
        let health = format!("{}/api/health", server.url);
        let client = client();
        wait_for("the server", &server.log.clone(), || {
            if let Some(status) = server.child.try_wait().expect("the server") {
                panic!(
                    "the server exited: {status}\n{}",
                    fs::read_to_string(&server.log).unwrap_or_default()
                );
            }
            let answer = client.get(&health).send().ok()?;
            answer.status().is_success().then_some(())
        });
        server
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The share of a server in `dir`, which a server has not yet been started with.
fn make_share(dir: &Path) -> PathBuf {
    let share = dir.join("share");
    for name in ["public", "disnans-attachments", ".trash"] {
        fs::create_dir_all(share.join(name)).expect("share");
    }
    fs::write(share.join(".pino-shared-id"), SHARE_ID).expect("marker");
    // the ACL of the production share: the group may write, and new files inherit it
    let user = output("id", &["-un"]);
    let group = output("id", &["-gn"]);
    let public = share.join("public");
    let public = public.to_str().expect("path");
    let access = format!("u:{user}:rwx,g:{group}:rwx");
    let default = format!("u::rwx,u:{user}:rwx,g::r-x,g:{group}:rwx,o::---");
    output("setfacl", &["-m", &access, public]);
    output("setfacl", &["-d", "-m", &default, public]);

    // the external share is used by a server which has run without it
    drop(Server::start(dir, None));
    let db = dir.join("data/disnans/disnans.db");
    tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(async {
            let url = format!("sqlite:{}", db.display());
            let mut conn = SqliteConnection::connect(&url).await.expect("disnans.db");
            sqlx::query("INSERT INTO shared_layout (slot, shared_id) VALUES (1, ?)")
                .bind(SHARE_ID)
                .execute(&mut conn)
                .await
                .expect("the share");
            conn.close().await.expect("close");
        });
    share
}

/// A device and its sync folder.
struct App {
    remote: HttpRemote,
    folder: String,
}

impl App {
    fn put(&self, path: &str, text: &str, executable: bool, base: Option<&Entry>) -> OpResult {
        let bytes = text.as_bytes().to_vec();
        let content = NewContent {
            hash: hash::hash_bytes(&bytes),
            size: bytes.len() as u64,
            executable,
            modified_ms: 1_700_000_000_000,
            edit_age_ms: Some(0),
        };
        self.remote
            .upload(
                &self.folder,
                &content.hash,
                content.size,
                Box::new(Cursor::new(bytes)),
            )
            .expect("upload");
        let request = CommitRequest {
            device: "laptop".into(),
            ops: vec![Op::Put {
                path: path.into(),
                content,
                base: base.map(|e| e.version.clone()),
            }],
            allow_mass_change: false,
        };
        let mut response = self.remote.commit(&self.folder, &request).expect("commit");
        response.results.remove(0)
    }

    fn applied(&self, path: &str, text: &str, executable: bool, base: Option<&Entry>) -> Entry {
        match self.put(path, text, executable, base) {
            OpResult::Applied { entry } => entry,
            other => panic!("not applied: {other:?}"),
        }
    }

    fn entry(&self, path: &str) -> Option<Entry> {
        let query = ChangesQuery::default();
        let changes = self.remote.changes(&self.folder, &query).expect("changes");
        changes.changes.into_iter().find(|e| e.path == path)
    }
}

#[test]
fn the_other_apps_start_when_the_sync_db_cannot_be_opened() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let share = make_share(dir.path());
    // something else is where the DB belongs
    fs::create_dir_all(dir.path().join("data/pinohub/sync.db")).expect("directory");
    let server = Server::start(dir.path(), Some(&share));
    let status = |path: &str| {
        client()
            .get(format!("{}{path}", server.url))
            .header("x-pino-sync-protocol", "1")
            .header("x-dev-user", "alice@example")
            .send()
            .expect("answer")
            .status()
            .as_u16()
    };
    assert_eq!(status("/api/health"), 200);
    assert_eq!(status("/disnans/api/me"), 200);
    assert_eq!(status("/pinohub/api/me"), 200);
    assert_eq!(status("/pinohub/api/share-index"), 200);
    assert_eq!(status("/pinohub/api/sync/folders"), 503);
}

fn executable(entry: &Entry) -> bool {
    entry.content.as_ref().expect("content").executable
}

#[test]
fn a_share_with_acls_keeps_who_may_run_a_file() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let share = make_share(dir.path());
    let server = Server::start(dir.path(), Some(&share));
    let remote = HttpRemote::new(&server.url, "laptop-device-0001", client());
    let folder = remote
        .create_folder(&CreateFolder {
            path: "notes".into(),
            settings: FolderSettings::default(),
        })
        .expect("register")
        .id;
    let app = App { remote, folder };
    let note = app.applied("note.md", "line 1\n", false, None);
    let script = app.applied("run.sh", "#!/bin/sh\n", true, None);

    // Disnans' SMB support gives the Samba group access to the new files, and the mask of the
    // ACL gets the execute bit
    let root = share.join("public/notes");
    for name in ["note.md", "run.sh"] {
        wait_for("the ACL of the SMB support", &server.log, || {
            let mode = fs::metadata(root.join(name)).ok()?.permissions().mode();
            (mode & 0o010 != 0).then_some(())
        });
    }
    // once this is in the index, the share was read after that
    fs::write(root.join("marker.md"), "marker").expect("write");
    wait_for("the reading of the share", &server.log, || {
        app.entry("marker.md")
    });

    assert_eq!(app.entry("note.md").expect("entry"), note);
    assert_eq!(app.entry("run.sh").expect("entry"), script);
    assert!(!executable(&note));
    assert!(executable(&script));
    // the next edit of a device is an edit, not a conflict
    let edited = app.applied("note.md", "line 1\nline 2\n", false, Some(&note));
    assert!(!executable(&edited));
    assert_eq!(
        fs::read_to_string(root.join("note.md")).expect("read"),
        "line 1\nline 2\n"
    );
    assert_eq!(app.remote.conflicts(&app.folder).expect("conflicts"), []);
}
