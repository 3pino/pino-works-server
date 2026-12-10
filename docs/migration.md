# 旧サーバー（disnans-server・offsave-server）からの移行

## 1. 本番の入れ替え（サーバー）

`scripts/deploy.sh --migrate` を 1 回だけ実行する（初めてのリリースのあと）。

1. `disnans.service` と `offsave.service` を止めて、無効にする（以後は自動更新もしない）
2. `~/disnans/data` と `~/offsave/data` を、`~/pino-works-server/data/disnans`・`data/offsave` に写す（ハードリンクを保つ。元はそのまま残す）
3. `pino-works-server.service` を入れて起動する

待ち受けは次の通り。旧いアドレスも同じ中身を返すので、今の版のアプリはそのまま動く。

| アドレス | 中身 |
| --- | --- |
| `<IP>:8100`・`127.0.0.1:8100` | 統合（`/disnans/…`・`/offsave/…`・`/api/health`） |
| `<IP>:8080`・`127.0.0.1:8080` | 旧 disnans-server と同じ（Tailscale Serve の `/dav` も、今の設定のまま動く） |
| `<IP>:8090` | 旧 offsave-server と同じ |

2 回目からは `scripts/deploy.sh`（`--migrate` なし）。普段は自動更新に任せる。

### 元に戻す

```sh
ssh cucum-ubu24 'systemctl --user disable --now pino-works-server.service && systemctl --user enable --now disnans.service offsave.service'
```

移行のあとに書かれたデータは、旧いデータの場所には無い。必要なら、止めた状態で `~/pino-works-server/data/disnans` を `~/disnans/data` へ（offsave も同じく）写してから起動する。

## 2. アプリの接続先（クライアント）

アプリの接続先を、統合の URL に移す。

| アプリ | 今 | 移行後 |
| --- | --- | --- |
| disnans | `http://<IP>:8080` | `http://<IP>:8100/disnans` |
| offsave | `http://<IP>:8090` | `http://<IP>:8100/offsave` |

アプリの側で必要なこと:

- サーバーの URL にパス（`/disnans`）を含められること。URL を組み立てるときに、パスを落とさない（`new URL('/api/…', base)` のような絶対パスの解決は、`/disnans` を消してしまう。`base + '/api/…'` のようにつなぐ）
- サーバーが返すパス（disnans のアバター `/api/avatars/…` など）も、同じように URL の後ろにつなぐ
- Android のネイティブ（通知・通話）と CLI も、同じ URL を使う
- 既存の設定の移し替え（`:8080` → `:8100/disnans`）は、自動にするか、手で入れ直すか

全員のアプリが移ったら、`PINO_LEGACY_*` を外し、Tailscale Serve の `/dav` を統合に向ける。

```sh
tailscale serve --bg --https=8445 --set-path /dav http://127.0.0.1:8100/disnans/dav
```

## 3. アプリのリポジトリの片付け

- `crates/server` と、サーバーのリリース（`server.yml`・資産 `*-server_linux-x64`）と `scripts/deploy.sh` を消す
- disnans の CLI の結合テストは `disnans-server`（`test-support`）を使う。このリポジトリの `crates/disnans` を git で読む形に変える
