//! 結合テスト用の共通コード。開発モードのサーバーを一時ディレクトリで起動する。

#![allow(dead_code)]

use std::time::Duration;

use disnans_server::testing::DevServer;
use disnans_shared::{ClientEvent, Message, ServerEvent};
use futures_util::{SinkExt, StreamExt};
use serde::de::DeserializeOwned;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// 開発モードのサーバー（`DevServer`）と、テスト用の HTTP クライアント。`addr`・`state`・`dir` は DevServer のもの。
pub struct TestServer {
    pub dev: DevServer,
    pub http: reqwest::Client,
}

impl std::ops::Deref for TestServer {
    type Target = DevServer;
    fn deref(&self) -> &DevServer {
        &self.dev
    }
}

impl TestServer {
    pub async fn start() -> Self {
        Self {
            dev: DevServer::start().await,
            http: reqwest::Client::new(),
        }
    }

    /// pinohub の push にも送るサーバー。
    pub async fn start_with_push(
        push: std::sync::Arc<dyn disnans_server::notify::PushSink>,
    ) -> Self {
        Self {
            dev: DevServer::start_with_push(push).await,
            http: reqwest::Client::new(),
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// `user` として GET する。
    pub fn get(&self, user: &str, path: &str) -> reqwest::RequestBuilder {
        self.http.get(self.url(path)).header("X-Dev-User", user)
    }

    pub async fn get_json<T: DeserializeOwned>(&self, user: &str, path: &str) -> T {
        let res = self.get(user, path).send().await.unwrap();
        assert!(res.status().is_success(), "GET {path}: {}", res.status());
        res.json().await.unwrap()
    }

    /// `user` として JSON を POST する。
    pub fn post_json(
        &self,
        user: &str,
        path: &str,
        body: &impl serde::Serialize,
    ) -> reqwest::RequestBuilder {
        self.http
            .post(self.url(path))
            .header("X-Dev-User", user)
            .json(body)
    }

    /// `user` として JSON を PUT する。
    pub fn put_json(
        &self,
        user: &str,
        path: &str,
        body: &impl serde::Serialize,
    ) -> reqwest::RequestBuilder {
        self.http
            .put(self.url(path))
            .header("X-Dev-User", user)
            .json(body)
    }

    /// `user` として DELETE する。
    pub fn delete(&self, user: &str, path: &str) -> reqwest::RequestBuilder {
        self.http.delete(self.url(path)).header("X-Dev-User", user)
    }

    /// `user` としてプラグインを配布する（multipart、フィールド名 `file` に (ファイル名, 中身) を並べる）。
    pub async fn upload_plugin(&self, user: &str, files: &[(&str, &[u8])]) -> reqwest::Response {
        let mut form = reqwest::multipart::Form::new();
        for (name, data) in files {
            let part = reqwest::multipart::Part::bytes(data.to_vec()).file_name(name.to_string());
            form = form.part("file", part);
        }
        self.http
            .post(self.url("/api/plugins"))
            .header("X-Dev-User", user)
            .multipart(form)
            .send()
            .await
            .unwrap()
    }

    /// `user` として、範囲（`public` / `private`）を指定して配布する。
    pub async fn upload_plugin_as(
        &self,
        user: &str,
        visibility: &str,
        files: &[(&str, &[u8])],
    ) -> reqwest::Response {
        let mut form = reqwest::multipart::Form::new().text("visibility", visibility.to_string());
        for (name, data) in files {
            let part = reqwest::multipart::Part::bytes(data.to_vec()).file_name(name.to_string());
            form = form.part("file", part);
        }
        self.http
            .post(self.url("/api/plugins"))
            .header("X-Dev-User", user)
            .multipart(form)
            .send()
            .await
            .unwrap()
    }

    pub async fn messages(&self, query: &str) -> Vec<Message> {
        self.get_json("alice@test", &format!("/api/messages{query}"))
            .await
    }

    /// `user` として WebSocket に接続し、`hello` を受け取るところまで進める。
    pub async fn ws(&self, user: &str) -> WsClient {
        let url = format!("ws://{}/api/ws?dev_user={user}", self.addr);
        let (stream, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let mut client = WsClient { stream };
        match client.recv().await {
            ServerEvent::Hello { me, .. } => assert_eq!(me.login_name, user),
            other => panic!("hello が来ませんでした: {other:?}"),
        }
        client
    }
}

pub struct WsClient {
    stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl WsClient {
    pub async fn send(&mut self, event: ClientEvent) {
        let text = serde_json::to_string(&event).unwrap();
        self.send_raw(&text).await;
    }

    /// 生の JSON テキストを送る（古いクライアントの形など、いまの型にない形を試すとき）。
    pub async fn send_raw(&mut self, text: &str) {
        self.stream.send(WsMessage::text(text)).await.unwrap();
    }

    /// 次のイベントを受け取る（3秒でタイムアウト）。`notify` は読み飛ばす。
    /// メインチャットの投稿は他の人にも通知されるため、通知を期待しない場所では読まないようにする。
    /// 通知そのものを確かめたいときは [`Self::recv_any`] か [`Self::recv_until`] を使う。
    pub async fn recv(&mut self) -> ServerEvent {
        loop {
            let event = self.recv_any().await;
            if !matches!(event, ServerEvent::Notify { .. }) {
                return event;
            }
        }
    }

    /// 次のイベントを、通知も含めてそのまま受け取る（3秒でタイムアウト）。
    pub async fn recv_any(&mut self) -> ServerEvent {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match self.stream.next().await.expect("切断されました").unwrap() {
                    WsMessage::Text(text) => return serde_json::from_str(&text).unwrap(),
                    WsMessage::Close(_) => panic!("切断されました"),
                    _ => continue,
                }
            }
        })
        .await
        .expect("イベントが来ませんでした")
    }

    /// 条件に合うイベントが来るまで読み飛ばす（通知も対象に含む）。
    pub async fn recv_until(&mut self, mut pred: impl FnMut(&ServerEvent) -> bool) -> ServerEvent {
        loop {
            let event = self.recv_any().await;
            if pred(&event) {
                return event;
            }
        }
    }

    /// 指定した時間、通知以外のイベントが来ないことを確かめる（`notify` は無視する）。
    pub async fn assert_silent(&mut self, wait: Duration) {
        let deadline = tokio::time::Instant::now() + wait;
        while let Ok(Some(Ok(WsMessage::Text(text)))) =
            tokio::time::timeout_at(deadline, self.stream.next()).await
        {
            let event: ServerEvent = serde_json::from_str(&text).unwrap();
            if !matches!(event, ServerEvent::Notify { .. }) {
                panic!("予期しないイベント: {text}");
            }
        }
    }

    /// メッセージを送り、自分に `message.created` が届くまで待つ。
    pub async fn post(&mut self, body: &str) -> Message {
        self.post_with(send(body)).await
    }

    /// 送ったイベントの `message.created`（client_id が入ったもの）が届くまで待つ。
    /// 他人の投稿の `message.created` は読み飛ばす。
    pub async fn post_with(&mut self, event: ClientEvent) -> Message {
        self.send(event).await;
        let mine = |e: &ServerEvent| {
            matches!(
                e,
                ServerEvent::MessageCreated {
                    client_id: Some(_),
                    ..
                } | ServerEvent::Error { .. }
            )
        };
        match self.recv_until(mine).await {
            ServerEvent::MessageCreated { message, .. } => message,
            other => panic!("送信に失敗しました: {other:?}"),
        }
    }

    /// `error` が届くまで待ち、そのコードを返す。
    pub async fn expect_error(&mut self) -> (Option<String>, String) {
        match self
            .recv_until(|e| matches!(e, ServerEvent::Error { .. }))
            .await
        {
            ServerEvent::Error {
                client_id, code, ..
            } => (client_id, code),
            _ => unreachable!(),
        }
    }
}

/// メインチャットへのふつうの送信。
pub fn send(body: &str) -> ClientEvent {
    ClientEvent::MessageSend {
        client_id: format!("c-{body}"),
        body: body.into(),
        attachment_ids: vec![],
        reply_to: None,
        silent: false,
    }
}

/// テスト用: 共有フォルダの直下にファイルを直接置く。直下のファイルは PUT では作れない（fs_rules.rs で固定）ので、
/// 直下に置く必要がある他の試験の準備に使う。ディスクに直接書くので、変更の知らせ（files.changed）は流れない。
pub fn seed_root_file(server: &TestServer, name: &str, data: &[u8]) {
    let dir = server.dir.path().join("shared");
    std::fs::create_dir_all(&dir).unwrap();
    // 一時ファイルから差し替える（サーバーと同じく、中身は新しい実体になる。バックアップのハードリンクを守るため）
    let tmp = dir.join(format!(".disnans-tmp-seed-{name}"));
    std::fs::write(&tmp, data).unwrap();
    std::fs::rename(&tmp, dir.join(name)).unwrap();
}
