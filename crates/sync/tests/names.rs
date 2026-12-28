//! The names of the devices are those which pinohub knows now.

mod common;

use common::{App, DESK, LAPTOP, client, start};
use pinohub_sync_core::{HttpRemote, Remote};
use pinohub_sync_protocol::Author;
use pinohub_sync_protocol::api::{ChangesQuery, DeviceReport, OpResult};
use sync_server::testing::DevSync;

/// What each device's pinohub tells the server.
fn pinohub_names(server: &DevSync, device: &str, name: &str) {
    server
        .block_on(pinohub_server::push::register_device(
            &server.pinohub().state().pool,
            device,
            "dev@local",
            name,
            "linux",
        ))
        .expect("register the device");
}

#[test]
fn what_a_renamed_device_did_is_shown_with_its_name_now() {
    let server = start();
    // the user is known from a first request on
    let app = App::new(&server, "notes");
    pinohub_names(&server, LAPTOP, "old-name");
    pinohub_names(&server, DESK, "desk");
    let desk = App {
        remote: HttpRemote::new(&server.url(), DESK, client()),
        folder: app.folder.clone(),
    };

    // the apps send "laptop" as their name, which pinohub's replaces
    let first = app.applied("note.md", "v1", None);
    assert_eq!(first.author.device, "old-name");
    // not based on what is there: it waits for a person
    let put = desk.put("note.md", "v2", None);
    assert!(matches!(put, OpResult::Conflict { .. }), "{put:?}");
    let report = DeviceReport {
        name: "laptop".into(),
        mobile: false,
        seq: 0,
        syncing: false,
        paused: false,
    };
    app.remote
        .report_device(&app.folder, &report)
        .expect("report");

    pinohub_names(&server, LAPTOP, "kaz-win10");
    let named = |author: &Author| (author.device.clone(), author.device_id.clone());
    let laptop = ("kaz-win10".to_owned(), LAPTOP.to_owned());

    assert_eq!(named(&app.entry("note.md").author), laptop);
    let versions = app
        .remote
        .versions(&app.folder, "note.md")
        .expect("versions");
    assert_eq!(named(&versions.last().expect("the first").author), laptop);
    assert_eq!(versions[0].author.device, "desk");
    let history = app.remote.history(&app.folder, None).expect("history");
    assert_eq!(named(&history.changes[0].author), laptop);
    let change = app
        .remote
        .change(&app.folder, &history.changes[0].id, None)
        .expect("change");
    assert_eq!(named(&change.change.author), laptop);
    let conflicts = app.remote.conflicts(&app.folder).expect("conflicts");
    assert_eq!(conflicts[0].author.device, "desk");
    let current = conflicts[0].current.as_ref().expect("current");
    assert_eq!(named(&current.author), laptop);
    let folder = app
        .remote
        .changes(&app.folder, &ChangesQuery::default())
        .expect("changes")
        .folder;
    assert_eq!(folder.devices[0].name, "kaz-win10");
}
