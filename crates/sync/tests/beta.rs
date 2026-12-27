//! The engine of Pinohub v0.3.19-beta.1 against this server: an app which is not updated yet goes
//! on synchronising. Left out are its scenarios of a change of the share which waits for a person,
//! as the server now applies such a change unless it empties the folder.

mod common;

use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;

use common::{client, smb_delete, smb_write};
use pinohub_sync_core_beta::testing::{TestServer, scenarios};
use pinohub_sync_core_beta::{HttpRemote, Remote};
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
        smb_delete(&self.0.folder(folder), path);
        self.0.reconcile(folder);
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

macro_rules! beta_scenarios {
    ($($name:ident,)*) => {
        $(
            #[test]
            fn $name() {
                scenarios::$name(Arc::new(Real(DevSync::start(Options::default()))));
            }
        )*
    };
}

beta_scenarios!(
    half_deleted_stops_and_can_be_undone,
    half_deleted_can_be_applied,
    incoming_deletions_can_be_refused,
    folder_gone_or_emptied_stops,
    storage_gone_stops,
    offline_edits_keep_both,
    offline_edits_latest_wins,
    edits_during_a_cycle_are_kept,
    lost_state_deletes_nothing,
    server_rollback_deletes_nothing,
    unusable_names_are_listed,
    first_sync_of_different_folders,
    no_space,
    file_being_written,
    share_overwrite_keeps_the_previous,
    clocks_do_not_matter,
    links_are_not_followed,
    bad_paths_are_refused,
    renames_are_not_resent,
    files_and_folders_swap,
    folders_and_excluded_leftovers,
    conflicts_can_be_resolved,
    obsidian_settings_do_not_conflict,
    excluding_does_not_delete,
    pause_and_preview,
    confirmation_covers_only_what_was_shown,
    runner_follows_its_triggers,
    interrupted_undo_is_finished,
    undo_keeps_later_edits,
    leftovers_do_not_stop_sync,
    case_renames_meet_edits,
    old_copies_do_not_win,
    folder_emptied_during_a_cycle,
    lost_requests_and_answers,
    choices_keep_names_apart,
    permissions_are_kept,
    joining_is_told_apart,
    undo_leaves_later_edits,
    cycles_end_between_files,
    server_failures_have_a_reason,
    share_is_counted_without_registering,
    preview_tells_the_differences,
    permission_alone_makes_no_conflict,
    versions_come_in_pages,
);
