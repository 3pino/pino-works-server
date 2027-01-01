//! The connected devices: each WebSocket task gets what is for its device through its channel.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::mpsc;

use crate::push::Delivered;

/// What a connection sends to its device.
#[derive(Debug, Clone)]
pub enum Out {
    /// A kept message ([`crate::push`]).
    Msg(Delivered),
    /// What another device of the same user sends to this one now ([`Hub::relay`]).
    Peer {
        from: String,
        name: String,
        data: serde_json::Value,
    },
}

struct Conn {
    conn_id: u64,
    login_name: String,
    name: String,
    tx: mpsc::UnboundedSender<Out>,
}

#[derive(Default)]
pub struct Hub {
    next: AtomicU64,
    conns: Mutex<HashMap<String, Conn>>,
}

impl Hub {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Conn>> {
        self.conns.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers a device's connection. An older connection of the same device is replaced
    /// (its channel closes, so its task ends).
    pub fn register(
        &self,
        device: &str,
        login_name: &str,
        name: &str,
        tx: mpsc::UnboundedSender<Out>,
    ) -> u64 {
        let conn_id = self.next.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(
            device.to_owned(),
            Conn {
                conn_id,
                login_name: login_name.to_owned(),
                name: name.to_owned(),
                tx,
            },
        );
        conn_id
    }

    pub fn unregister(&self, device: &str, conn_id: u64) {
        let mut conns = self.lock();
        if conns.get(device).is_some_and(|c| c.conn_id == conn_id) {
            conns.remove(device);
        }
    }

    /// Hands a message to the connected devices of the user (`device`: only that one).
    pub fn deliver(&self, login_name: &str, device: Option<&str>, msg: &Delivered) {
        for (id, c) in self.lock().iter() {
            if c.login_name == login_name && device.is_none_or(|d| d == id) {
                let _ = c.tx.send(Out::Msg(msg.clone()));
            }
        }
    }

    /// Hands `data` to another connected device of the same user, saying which device it is from.
    /// Nothing is kept. False when `to` is not such a device: offline, unknown, someone else's or
    /// the sender itself, which the sender is not told apart.
    pub fn relay(&self, login_name: &str, from: &str, to: &str, data: serde_json::Value) -> bool {
        let conns = self.lock();
        let (Some(sender), Some(target)) = (conns.get(from), conns.get(to)) else {
            return false;
        };
        if from == to || sender.login_name != login_name || target.login_name != login_name {
            return false;
        }
        target
            .tx
            .send(Out::Peer {
                from: from.to_owned(),
                name: sender.name.clone(),
                data,
            })
            .is_ok()
    }

    pub fn is_connected(&self, device: &str) -> bool {
        self.lock().contains_key(device)
    }

    /// Ends every connection (the devices connect again by themselves).
    pub fn close_all(&self) {
        self.lock().clear();
    }
}
