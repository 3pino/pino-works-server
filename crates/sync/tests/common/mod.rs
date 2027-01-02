//! A device and one sync folder, for the tests of this server.

// each test file uses its own part
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use pinohub_sync_core::{HttpRemote, Remote, RemoteError};
use pinohub_sync_protocol::api::{
    ChangesQuery, CommitRequest, CreateFolder, NewContent, Op, OpResult, PendingAction,
    PendingRequest,
};
use pinohub_sync_protocol::{Entry, FolderSettings, FolderState, hash, path as names};
use sync_server::testing::{DevSync, Options};

pub const LAPTOP: &str = "laptop-device-0001";
pub const DESK: &str = "desk-device-000001";

pub fn start() -> DevSync {
    DevSync::start(Options::default())
}

/// Writes a file of the share as over SMB.
pub fn smb_write(root: &Path, path: &str, content: &[u8]) {
    // what is in the way is removed first
    for dir in names::ancestors(path) {
        let dir = root.join(dir);
        if dir.is_file() {
            fs::remove_file(dir).expect("remove the file in the way");
        }
    }
    let file = root.join(path);
    if file.is_dir() {
        fs::remove_dir_all(&file).expect("remove the folder in the way");
    }
    fs::create_dir_all(file.parent().expect("parent")).expect("folders");
    fs::write(file, content).expect("write");
}

pub fn smb_delete(root: &Path, path: &str) {
    let target = root.join(path);
    let _ = if target.is_dir() {
        fs::remove_dir_all(target)
    } else {
        fs::remove_file(target)
    };
}

pub fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .build()
        .expect("client")
}

/// A device and one sync folder.
pub struct App {
    pub remote: HttpRemote,
    pub folder: String,
}

pub fn register(remote: &HttpRemote, path: &str) -> Result<String, RemoteError> {
    let request = CreateFolder {
        path: path.into(),
        settings: FolderSettings::default(),
    };
    remote.create_folder(&request).map(|f| f.id)
}

impl App {
    pub fn new(server: &DevSync, path: &str) -> Self {
        Self::at(&server.url(), path)
    }

    pub fn at(url: &str, path: &str) -> Self {
        let remote = HttpRemote::new(url, LAPTOP, client());
        let folder = register(&remote, path).expect("register");
        Self { remote, folder }
    }

    /// The same device and folder at another address (the server was started again).
    pub fn moved_to(&self, url: &str) -> Self {
        Self {
            remote: HttpRemote::new(url, LAPTOP, client()),
            folder: self.folder.clone(),
        }
    }

    pub fn upload(&self, text: &str) -> NewContent {
        self.upload_bytes(text.as_bytes().to_vec())
    }

    pub fn upload_bytes(&self, bytes: Vec<u8>) -> NewContent {
        let hash = hash::hash_bytes(&bytes);
        let size = bytes.len() as u64;
        self.remote
            .upload(&self.folder, &hash, size, Box::new(Cursor::new(bytes)))
            .expect("upload");
        NewContent {
            hash,
            size,
            executable: false,
            mode: None,
            modified_ms: 1_700_000_000_000,
            edit_age_ms: Some(0),
        }
    }

    pub fn commit(&self, op: Op) -> Result<OpResult, RemoteError> {
        let request = CommitRequest {
            device: "laptop".into(),
            ops: vec![op],
            // these folders are tiny: one deletion would empty them
            allow_mass_change: true,
        };
        let mut response = self.remote.commit(&self.folder, &request)?;
        Ok(response.results.remove(0))
    }

    pub fn put(&self, path: &str, text: &str, base: Option<&Entry>) -> OpResult {
        let content = self.upload(text);
        self.commit(Op::Put {
            path: path.into(),
            content,
            base: base.map(|e| e.version.clone()),
        })
        .expect("commit")
    }

    pub fn applied(&self, path: &str, text: &str, base: Option<&Entry>) -> Entry {
        match self.put(path, text, base) {
            OpResult::Applied { entry } => entry,
            other => panic!("not applied: {other:?}"),
        }
    }

    pub fn delete(&self, entry: &Entry) -> OpResult {
        self.commit(Op::Delete {
            path: entry.path.clone(),
            base: entry.version.clone(),
        })
        .expect("commit")
    }

    pub fn entries(&self) -> BTreeMap<String, Entry> {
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

    pub fn entry(&self, path: &str) -> Entry {
        self.entries().remove(path).expect("an entry")
    }

    pub fn status(&self) -> FolderState {
        let query = ChangesQuery::default();
        self.remote
            .changes(&self.folder, &query)
            .expect("changes")
            .folder
            .status
    }

    pub fn text(&self, hash: &str) -> String {
        let mut bytes = Vec::new();
        self.remote
            .download(&self.folder, hash, &mut bytes)
            .expect("download");
        String::from_utf8(bytes).expect("text")
    }

    /// The contents a path had.
    pub fn history(&self, path: &str) -> Vec<String> {
        self.remote
            .versions(&self.folder, path)
            .expect("versions")
            .into_iter()
            .filter_map(|v| v.content)
            .map(|c| self.text(&c.hash))
            .collect()
    }

    pub fn answer(&self, token: &str, action: PendingAction) -> Result<(), RemoteError> {
        let request = PendingRequest {
            action,
            token: token.into(),
        };
        self.remote.pending(&self.folder, &request)
    }
}

/// (deleted, changed, token) of the large change which waits.
pub fn confirmation(app: &App) -> (u64, u64, String) {
    match app.status() {
        FolderState::NeedsConfirm { counts, token } => (counts.deleted, counts.changed, token),
        other => panic!("no confirmation: {other:?}"),
    }
}

pub fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(Instant::now() < end, "timed out: {what}");
        thread::sleep(Duration::from_millis(100));
    }
}
