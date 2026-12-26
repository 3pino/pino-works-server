//! WebSocket の接続の一覧と、イベントの配信。
//!
//! 1人のユーザーが複数の接続（スマホと PC など）を持つことがある。

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::ws::Utf8Bytes;
use disnans_shared::ServerEvent;
use tokio::sync::mpsc;

/// 接続ごとの ID（プロセス内で一意）。
pub type ConnId = u64;

/// 1接続あたりの送信待ちの上限。これを超えるほど詰まった接続は切断する
/// （クライアントは再接続して履歴を取り直す）。
const QUEUE_SIZE: usize = 1024;

/// 間引いてよいもの（通話の音声・映像）を、送信待ちがこれより多い接続には送らずに捨てる。
/// 映像は 1 回 40KB ほどあるので、たまった分だけ届くのが遅れる。遅れて届くより捨てたほうがよいので、
/// キューの半分（512 件）まで待たずに、少しでも詰まったら捨てる。
const LOSSY_BACKLOG: usize = 32;

/// 通話の音声（`call.event` の `audio`）を間引く送信待ちの上限。映像より後まで残す（音声を優先する）。
/// 映像と同じ上限だと、映像の 40KB のかけらが続いたときに音声まで捨てられる。
pub const AUDIO_BACKLOG: usize = QUEUE_SIZE / 2;

/// 間引いてよいものの中でも、小さい通知（画面共有の「共有中」の状態や問い合わせなど）の大きさの上限（バイト）。
/// 映像は 40KB ずつに分けて送り、音声は 1 本が 2KB を超えるので、これより小さいものだけがこの特例を受ける。
const CONTROL_MAX_BYTES: usize = 1024;
/// 小さい通知を間引く送信待ちの上限。映像より後まで残すが、キューが満杯になる前に止める（切断はしない）。
const CONTROL_BACKLOG: usize = QUEUE_SIZE / 2;

struct Conn {
    user_id: String,
    /// 接続元の IP アドレス。Tailscale ではデバイスごとに決まるので、デバイスの識別に使う。
    ip: IpAddr,
    tx: mpsc::Sender<Utf8Bytes>,
}

#[derive(Default)]
pub struct Hub {
    next_id: AtomicU64,
    conns: Mutex<HashMap<ConnId, Conn>>,
}

impl Hub {
    pub fn new() -> Self {
        Self::default()
    }

    /// 接続を登録する。`first` は、他のどのイベントよりも先に届けたいイベント（`hello`）。
    pub fn register(
        &self,
        user_id: &str,
        ip: IpAddr,
        first: &impl serde::Serialize,
    ) -> (ConnId, mpsc::Receiver<Utf8Bytes>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(QUEUE_SIZE);
        // 空のキューなので必ず入る
        let _ = tx.try_send(encode(first));
        self.lock().insert(
            id,
            Conn {
                user_id: user_id.to_owned(),
                ip,
                tx,
            },
        );
        (id, rx)
    }

    /// いま接続している数（診断用）。
    pub fn connection_count(&self) -> usize {
        self.lock().len()
    }

    pub fn unregister(&self, id: ConnId) {
        self.lock().remove(&id);
    }

    /// すべての接続を外す。送信チャネルが閉じ、書き込みのタスクが終わって WebSocket の close を送る（再起動の前に使う）。
    pub fn close_all(&self) {
        self.lock().clear();
    }

    /// 全員に配信する。
    pub fn broadcast(&self, event: &ServerEvent) {
        self.deliver(event, |_, _| true);
    }

    /// 指定した接続以外の全員に配信する。
    pub fn broadcast_except(&self, event: &ServerEvent, except: ConnId) {
        self.deliver(event, |id, _| id != except);
    }

    /// 指定したユーザー以外の全員（そのユーザーのすべての接続を除く）に配信する。
    pub fn broadcast_except_user(&self, event: &ServerEvent, except: &str) {
        self.deliver(event, |_, c| c.user_id != except);
    }

    pub fn send_to_conn(&self, conn: ConnId, event: &ServerEvent) {
        self.deliver(event, |id, _| id == conn);
    }

    /// 指定した接続だけに送る。
    pub fn send_to_conns(&self, conns: &[ConnId], event: &ServerEvent) {
        self.deliver(event, |id, _| conns.contains(&id));
    }

    /// そのユーザーのすべての接続に送る。
    pub fn send_to_user(&self, user_id: &str, event: &ServerEvent) {
        self.deliver(event, |_, c| c.user_id == user_id);
    }

    /// そのユーザーの、指定したデバイス（IP アドレス）からの接続だけに送る。
    pub fn send_to_device(&self, user_id: &str, ip: IpAddr, event: &ServerEvent) {
        self.deliver(event, |_, c| c.user_id == user_id && c.ip == ip);
    }

    /// 指定した接続に送るが、送信待ちが多い接続には送らずに捨てる（切断しない）。
    /// 通話の音声・映像のように、遅れて届くより捨てたほうがよいもの用。
    /// ただし [`CONTROL_MAX_BYTES`] 以下の小さい通知は、送信待ちが [`CONTROL_BACKLOG`] 件までは捨てない
    /// （捨てると、画面共有の「共有中」の通知や問い合わせが届かず、相手に見えないため）。
    pub fn send_lossy_to_conns(&self, conns: &[ConnId], event: &ServerEvent) {
        self.deliver_with(event, |id, _| conns.contains(&id), true);
    }

    /// 指定した接続に、音声を優先して送る（送信待ちが [`AUDIO_BACKLOG`] 件を超える接続には捨てる）。
    /// 映像（[`send_lossy_to_conns`]）より後まで残すので、映像で詰まった接続でも音声は届きやすい。
    pub fn send_audio_to_conns(&self, conns: &[ConnId], event: &ServerEvent) {
        self.deliver_limited(event, |id, _| conns.contains(&id), AUDIO_BACKLOG);
    }

    fn deliver(&self, event: &ServerEvent, filter: impl Fn(ConnId, &Conn) -> bool) {
        self.deliver_with(event, filter, false);
    }

    fn deliver_with(
        &self,
        event: &ServerEvent,
        filter: impl Fn(ConnId, &Conn) -> bool,
        lossy: bool,
    ) {
        let text = encode(event);
        // 間引くときの送信待ちの上限。小さい通知は映像より多く残す
        let limit = if text.len() <= CONTROL_MAX_BYTES {
            CONTROL_BACKLOG
        } else {
            LOSSY_BACKLOG
        };
        self.deliver_text(text, filter, lossy.then_some(limit));
    }

    /// 送信待ちが `limit` 件を超える接続には送らない（間引く）。上限を決めるのは呼び出し側
    fn deliver_limited(
        &self,
        event: &ServerEvent,
        filter: impl Fn(ConnId, &Conn) -> bool,
        limit: usize,
    ) {
        self.deliver_text(encode(event), filter, Some(limit));
    }

    fn deliver_text(
        &self,
        text: Utf8Bytes,
        filter: impl Fn(ConnId, &Conn) -> bool,
        limit: Option<usize>,
    ) {
        let mut conns = self.lock();
        let mut dead = Vec::new();
        for (&id, conn) in conns.iter().filter(|(id, c)| filter(**id, c)) {
            if let Some(limit) = limit
                && QUEUE_SIZE - conn.tx.capacity() > limit
            {
                continue;
            }
            if let Err(err) = conn.tx.try_send(text.clone()) {
                if matches!(err, mpsc::error::TrySendError::Full(_)) {
                    tracing::warn!(conn = id, user = %conn.user_id, "送信が詰まったので切断します");
                }
                dead.push(id);
            }
        }
        // 送信側を落とすと、その接続の書き込みタスクが終わってソケットが閉じる
        for id in dead {
            conns.remove(&id);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<ConnId, Conn>> {
        self.conns.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn encode(event: &impl serde::Serialize) -> Utf8Bytes {
    // ServerEvent は必ず JSON にできる
    serde_json::to_string(event).unwrap_or_default().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    /// 間引きの対象になる大きさ（映像の 1 かけらに近い）の通知
    fn big_event() -> ServerEvent {
        ServerEvent::CallEvent {
            peer: "p".into(),
            from: "u".into(),
            name: "screen.frame".into(),
            payload: serde_json::Value::String("x".repeat(4096)),
        }
    }

    /// 小さい通知（画面共有の状態）
    fn small_event() -> ServerEvent {
        ServerEvent::CallEvent {
            peer: "p".into(),
            from: "u".into(),
            name: "screen.state".into(),
            payload: serde_json::json!({ "on": true }),
        }
    }

    fn drain(rx: &mut mpsc::Receiver<Utf8Bytes>) -> usize {
        let mut n = 0;
        while rx.try_recv().is_ok() {
            n += 1;
        }
        n
    }

    #[test]
    fn lossy_drops_when_backlog_grows_but_keeps_others() {
        let hub = Hub::new();
        let ev = big_event();
        let (id, mut rx) = hub.register(
            "u1",
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &ServerEvent::CallKicked { by: "u".into() },
        );
        // hello の 1 件がたまっている。送信待ちが LOSSY_BACKLOG 件を超えるまでは入る
        for _ in 0..100 {
            hub.send_lossy_to_conns(&[id], &ev);
        }
        let mut n = 0;
        while rx.try_recv().is_ok() {
            n += 1;
        }
        assert_eq!(n, LOSSY_BACKLOG + 1);
        // 間引かないものは、詰まっていても入る
        for _ in 0..100 {
            hub.send_lossy_to_conns(&[id], &ev);
        }
        hub.send_to_conn(id, &ev);
        let mut n = 0;
        while rx.try_recv().is_ok() {
            n += 1;
        }
        // 間引いてよいもの LOSSY_BACKLOG + 1 件と、間引かないもの 1 件
        assert_eq!(n, LOSSY_BACKLOG + 2);
    }

    #[test]
    fn lossy_keeps_small_control_events_longer_than_big_ones() {
        let hub = Hub::new();
        let (id, mut rx) = hub.register(
            "u1",
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &ServerEvent::CallKicked { by: "u".into() },
        );
        // 映像のかけらで送信待ちを一杯にする（間引かれるのは LOSSY_BACKLOG を超えたぶん）
        for _ in 0..100 {
            hub.send_lossy_to_conns(&[id], &big_event());
        }
        // そのあとの「共有中」の通知は、送信待ちが詰まっていても届く
        for _ in 0..10 {
            hub.send_lossy_to_conns(&[id], &small_event());
        }
        // 映像はもう入らない
        hub.send_lossy_to_conns(&[id], &big_event());
        assert_eq!(drain(&mut rx), 1 + LOSSY_BACKLOG + 10);
    }

    #[test]
    fn audio_outlasts_video_when_the_receiver_backs_up() {
        let hub = Hub::new();
        let (id, mut rx) = hub.register(
            "u1",
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &ServerEvent::CallKicked { by: "u".into() },
        );
        // 映像のかけらで送信待ちを越える（LOSSY_BACKLOG を超えた分は捨てられる）
        for _ in 0..100 {
            hub.send_lossy_to_conns(&[id], &big_event());
        }
        // 同じ状態でも、音声は AUDIO_BACKLOG まで届く（映像より後まで残る）
        for _ in 0..100 {
            hub.send_audio_to_conns(&[id], &big_event());
        }
        // 内訳: hello(1) + 映像のために満杯になるまでの 32 件 + 音声 100 件（AUDIO_BACKLOG より下なので全部入る）= 133
        // 映像と同じ上限（LOSSY_BACKLOG）だと、音声は 33 件しか入らず、この検証は失敗する
        let got = drain(&mut rx);
        assert_eq!(
            got,
            1 + LOSSY_BACKLOG + 100,
            "audio is kept past the video backlog"
        );
    }

    #[test]
    fn small_control_events_are_bounded_by_control_backlog() {
        let hub = Hub::new();
        let (id, mut rx) = hub.register(
            "u1",
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &ServerEvent::CallKicked { by: "u".into() },
        );
        // 小さい通知だけを大量に送っても、キューを満杯にして切断することはない（上限で間引く）
        for _ in 0..2000 {
            hub.send_lossy_to_conns(&[id], &small_event());
        }
        let n = drain(&mut rx);
        assert_eq!(n, CONTROL_BACKLOG + 1);
        // 切断されていないので、あとからの通知は届く
        hub.send_to_conn(id, &small_event());
        assert_eq!(drain(&mut rx), 1);
    }
}
