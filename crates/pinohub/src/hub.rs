//! The connected devices: each WebSocket task gets the new messages through its channel.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::mpsc;

use crate::push::Delivered;

struct Conn {
    conn_id: u64,
    login_name: String,
    tx: mpsc::UnboundedSender<Delivered>,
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
        tx: mpsc::UnboundedSender<Delivered>,
    ) -> u64 {
        let conn_id = self.next.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(
            device.to_owned(),
            Conn {
                conn_id,
                login_name: login_name.to_owned(),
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
                let _ = c.tx.send(msg.clone());
            }
        }
    }

    pub fn is_connected(&self, device: &str) -> bool {
        self.lock().contains_key(device)
    }

    /// Ends every connection (the devices connect again by themselves).
    pub fn close_all(&self) {
        self.lock().clear();
    }
}
