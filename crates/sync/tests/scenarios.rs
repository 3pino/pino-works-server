//! The scenarios of pinohub's sync engine (`pinohub_sync_core::testing`), against this server.

mod common;

use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;

use common::{client, smb_delete, smb_write};
use pinohub_sync_core::testing::TestServer;
use pinohub_sync_core::{HttpRemote, Remote};
use sync_server::testing::{DevSync, Options};

struct Real(DevSync);

impl TestServer for Real {
    fn remote(&self, device: &str) -> Arc<dyn Remote> {
        Arc::new(HttpRemote::new(&self.0.url(), device, client()))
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

fn server() -> Arc<dyn TestServer> {
    // small pages, so that the reading of several is exercised
    Arc::new(Real(DevSync::start(Options {
        changes_page: 7,
        versions_page: 7,
        history_page: 5,
        files_page: 7,
        ..Options::default()
    })))
}

pinohub_sync_core::sync_scenarios!(server());
