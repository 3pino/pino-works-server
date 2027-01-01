//! The connected devices: each WebSocket task gets what is for its device through its channel.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::mpsc;

use crate::push::Delivered;

/// How many `peer` messages may wait for a connection. Its devices send it a few of them for each
/// of the user's other devices (a request, its answer, a state), so this covers them many times
/// over, and a connection that does not read holds about 1 MiB of them at most.
pub const PEER_QUEUE: usize = 64;

/// Tailscale's login name of every tagged device, whoever owns it.
const TAGGED_LOGIN: &str = "tagged-devices";

struct Conn {
    conn_id: u64,
    login_name: String,
    tx: mpsc::UnboundedSender<Delivered>,
    peer: mpsc::Sender<String>,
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
        peer: mpsc::Sender<String>,
    ) -> u64 {
        let conn_id = self.next.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(
            device.to_owned(),
            Conn {
                conn_id,
                login_name: login_name.to_owned(),
                tx,
                peer,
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

    /// Hands `text` (a `peer` message) from the connection `conn_id` of the device `from` to
    /// another connected device of the same user. Nothing is kept. False when it does not go: `to`
    /// is offline, unknown, someone else's, the sender itself or not reading what waits for it,
    /// which the sender is not told apart; or the sending connection was replaced by a newer one.
    /// Tagged devices have no user of their own, so nothing goes between them.
    pub fn relay(
        &self,
        login_name: &str,
        from: &str,
        conn_id: u64,
        to: &str,
        text: String,
    ) -> bool {
        if login_name == TAGGED_LOGIN {
            return false;
        }
        let conns = self.lock();
        let (Some(sender), Some(target)) = (conns.get(from), conns.get(to)) else {
            return false;
        };
        if from == to
            || sender.conn_id != conn_id
            || sender.login_name != login_name
            || target.login_name != login_name
        {
            return false;
        }
        target.peer.try_send(text).is_ok()
    }

    pub fn is_connected(&self, device: &str) -> bool {
        self.lock().contains_key(device)
    }

    /// Ends every connection (the devices connect again by themselves).
    pub fn close_all(&self) {
        self.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn register(hub: &Hub, device: &str) -> (u64, mpsc::Receiver<String>) {
        let (tx, _) = mpsc::unbounded_channel();
        let (peer, waiting) = mpsc::channel(PEER_QUEUE);
        (hub.register(device, "alice", tx, peer), waiting)
    }

    #[test]
    fn a_replaced_connection_and_a_full_queue_relay_nothing() {
        let hub = Hub::default();
        let (old, _) = register(&hub, "a");
        let (_, mut waiting) = register(&hub, "b");
        let (new, _keep) = register(&hub, "a");
        assert!(!hub.relay("alice", "a", old, "b", "late".into()));
        for i in 0..PEER_QUEUE {
            assert!(hub.relay("alice", "a", new, "b", i.to_string()));
        }
        assert!(!hub.relay("alice", "a", new, "b", "one too many".into()));
        assert_eq!(waiting.try_recv().unwrap(), "0");
        assert!(hub.relay("alice", "a", new, "b", "again".into()));
    }
}
