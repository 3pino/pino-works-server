//! The name a device has now. What is recorded holds the device's pinohub id beside the name it
//! had then: where pinohub knows the id, the name it was told last is shown. Names are only shown;
//! a device is told apart by its id.

use std::collections::HashMap;

use pinohub_sync_protocol::api::OpResult;
use pinohub_sync_protocol::{Author, Entry};
use sqlx::Row;

use crate::State;

/// pinohub's devices: id -> (login, name).
pub(crate) struct Names(HashMap<String, (String, String)>);

impl Names {
    /// Empty when pinohub's list cannot be read: then the recorded names are shown.
    pub(crate) async fn load(state: &State) -> Self {
        let rows = sqlx::query("SELECT id, login_name, name FROM devices WHERE name != ''")
            .fetch_all(&state.pinohub.state().pool)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("sync: cannot read the names of the devices: {e}");
                Vec::new()
            });
        let found = rows
            .iter()
            .map(|row| (row.get("id"), (row.get("login_name"), row.get("name"))));
        Self(found.collect())
    }

    /// The name of the user's device. None: not one which pinohub knows.
    pub(crate) fn of(&self, id: &str, login: &str) -> Option<&str> {
        let (user, name) = self.0.get(id)?;
        (user == login).then_some(name.as_str())
    }

    pub(crate) fn author(&self, author: &mut Author) {
        if let Some(name) = self.of(&author.device_id, &author.user) {
            author.device = name.to_owned();
        }
    }

    pub(crate) fn entry(&self, entry: &mut Entry) {
        self.author(&mut entry.author);
    }

    /// The entry which an operation is answered with.
    pub(crate) fn result(&self, result: &mut OpResult) {
        match result {
            OpResult::Applied { entry }
            | OpResult::Conflict { current: entry, .. }
            | OpResult::Superseded { current: entry }
            | OpResult::Merged { current: entry, .. }
            | OpResult::Stale {
                current: Some(entry),
            } => self.entry(entry),
            _ => {}
        }
    }
}
