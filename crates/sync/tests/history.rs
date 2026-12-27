//! What the history and taking back must not get wrong on this server.

mod common;

use common::{App, smb_delete, smb_write, start};
use pinohub_sync_core::Remote;
use pinohub_sync_protocol::api::{
    CommitRequest, Op, RevertMode, RevertRequest, RevertResponse, UpdateFolder,
};
use pinohub_sync_protocol::{Change, Entry, FolderSettings, FolderState};
use sync_server::testing::DevSync;

const SIX_MINUTES: i64 = 6 * 60_000;

fn entries(app: &App) -> Vec<Change> {
    let page = app.remote.history(&app.folder, None).expect("history");
    page.changes
}

fn newest(app: &App) -> String {
    entries(app).remove(0).id
}

fn commit(app: &App, ops: Vec<Op>) {
    let request = CommitRequest {
        device: "laptop".into(),
        ops,
        allow_mass_change: false,
    };
    app.remote.commit(&app.folder, &request).expect("commit");
}

fn put(app: &App, path: &str, text: &str, base: Option<&Entry>) -> Op {
    Op::Put {
        path: path.into(),
        content: app.upload(text),
        base: base.map(|e| e.version.clone()),
    }
}

fn revert(
    app: &App,
    change: &str,
    mode: RevertMode,
    path: Option<&str>,
    preview: bool,
) -> RevertResponse {
    let request = RevertRequest {
        mode,
        path: path.map(str::to_owned),
        preview,
    };
    app.remote
        .revert_change(&app.folder, change, &request)
        .expect("revert")
}

fn exclude(app: &App, line: &str) {
    let settings = FolderSettings {
        excludes: vec![line.into()],
        ..FolderSettings::default()
    };
    app.remote
        .update_folder(&app.folder, &UpdateFolder { settings })
        .expect("settings");
}

#[test]
fn an_emptied_share_waits_also_with_a_file_which_is_left_out() {
    let server = start();
    let app = App::new(&server, "notes");
    let root = server.folder(&app.folder);
    for i in 0..5 {
        smb_write(&root, &format!("n{i}.md"), format!("note {i}").as_bytes());
    }
    smb_write(&root, "attachments/x.bin", b"big");
    server.reconcile(&app.folder);
    exclude(&app, "attachments/");
    for i in 0..5 {
        smb_delete(&root, &format!("n{i}.md"));
    }
    server.reconcile(&app.folder);
    let status = app.status();
    assert!(
        matches!(status, FolderState::NeedsConfirm { .. }),
        "{status:?}"
    );
    assert_eq!(app.entry("n0.md").content.map(|c| c.size), Some(6));
}

#[test]
fn restoring_one_file_says_that_it_goes_and_that_later_changes_do() {
    let server = start();
    let app = App::new(&server, "notes");
    let v1 = app.applied("note.md", "first line", None);
    let added = newest(&app);
    server.age_history(&app.folder, SIX_MINUTES);
    app.applied("note.md", "first line, and hours of work", Some(&v1));
    let counted = revert(&app, &added, RevertMode::File, Some("note.md"), true);
    assert_eq!(
        (counted.reverted, counted.removed, counted.later),
        (1, 1, 1)
    );

    // one side of a move: the new path goes, with what was written there since
    server.age_history(&app.folder, SIX_MINUTES);
    let old = app.applied("old.md", "template", None);
    server.age_history(&app.folder, SIX_MINUTES);
    let delete = Op::Delete {
        path: "old.md".into(),
        base: old.version.clone(),
    };
    let add = put(&app, "new.md", "template", None);
    commit(&app, vec![delete, add]);
    let moved = newest(&app);
    let counted = revert(&app, &moved, RevertMode::File, Some("new.md"), true);
    assert_eq!((counted.removed, counted.later), (0, 0));
    server.age_history(&app.folder, SIX_MINUTES);
    let new = app.entry("new.md");
    app.applied("new.md", "template, and my diary", Some(&new));
    let counted = revert(&app, &moved, RevertMode::File, Some("new.md"), true);
    assert_eq!(
        (counted.reverted, counted.removed, counted.later),
        (1, 1, 1)
    );
}

/// How many large changes are told after 40 files are rewritten in `sends` sends, one entry.
fn told_after_rewriting(sends: usize) -> usize {
    let server = start();
    let app = App::new(&server, "notes");
    let root = server.folder(&app.folder);
    for i in 0..40 {
        smb_write(
            &root,
            &format!("f{i:02}.md"),
            format!("content {i}").as_bytes(),
        );
    }
    server.reconcile(&app.folder);
    let all: Vec<(String, Entry)> = app.entries().into_iter().collect();
    for chunk in all.chunks(40 / sends) {
        let ops = chunk
            .iter()
            .map(|(path, e)| put(&app, path, &format!("locked {path}"), Some(e)))
            .collect();
        commit(&app, ops);
    }
    assert_eq!(entries(&app)[0].counts.changed, 40);
    let folders = app.remote.folders().expect("folders");
    folders[0].large_changes.len()
}

#[test]
fn a_large_rewrite_is_told_however_it_is_sent() {
    assert_eq!(told_after_rewriting(1), 1);
    assert_eq!(told_after_rewriting(2), 1);
}

#[test]
fn a_point_restore_leaves_what_is_left_out() {
    let server = start();
    let app = App::new(&server, "notes");
    app.applied("a.md", "a", None);
    let point = newest(&app);
    server.age_history(&app.folder, SIX_MINUTES);
    app.applied("private/diary.md", "secret", None);
    exclude(&app, "private/");
    let done = revert(&app, &point, RevertMode::Point, None, false);
    let file = server.folder(&app.folder).join("private/diary.md");
    assert!(file.exists(), "{done:?}");
    assert_eq!(done.reverted, 0);
}

fn gaps(server: &DevSync, app: &App) -> Vec<bool> {
    let listed = entries(app);
    // as the list says, so says the entry itself
    for change in &listed {
        let detail = app
            .remote
            .change(&app.folder, &change.id, None)
            .expect("change");
        assert_eq!(detail.change.gap_after, change.gap_after);
    }
    let _ = server;
    listed.iter().map(|c| c.gap_after).collect()
}

/// An older server records changes without the history: the folder is not put back to before
/// them, as what they did is not known.
#[test]
fn a_point_before_changes_of_an_older_server_is_not_restored() {
    let server = start();
    let app = App::new(&server, "notes");
    app.applied("a.md", "a", None);
    server.age_history(&app.folder, SIX_MINUTES);
    app.applied("b.md", "b", None);
    assert_eq!(gaps(&server, &app), [false, false]);

    server.change_without_history(&app.folder);
    // known also before this server records anything
    assert_eq!(gaps(&server, &app), [true, true]);

    // close in time, and yet not added to the entry before the gap
    app.applied("c.md", "c", None);
    assert_eq!(gaps(&server, &app), [false, true, true]);
    let listed = entries(&app);
    for old in &listed[1..] {
        let request = RevertRequest {
            mode: RevertMode::Point,
            path: None,
            preview: true,
        };
        let refused = app.remote.revert_change(&app.folder, &old.id, &request);
        assert!(refused.is_err(), "{refused:?}");
    }
    // the entry itself is still taken back
    assert_eq!(
        revert(&app, &listed[1].id, RevertMode::Undo, None, true).reverted,
        1
    );
    app.applied("d.md", "d", None);
    assert_eq!(gaps(&server, &app), [false, true, true]);
    assert_eq!(
        revert(&app, &newest(&app), RevertMode::Point, None, true).reverted,
        0
    );
}
