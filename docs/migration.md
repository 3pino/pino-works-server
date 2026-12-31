# 旧アドレス（disnans-server・offsave-server の形）

最終更新: v0.3.22

## 1. 待ち受け

旧アドレスも統合のアドレスと同じ中身を返すので、前の接続先を保存したアプリもそのまま動く。

| アドレス | 中身 |
| --- | --- |
| `<IP>:8100`・`127.0.0.1:8100` | 統合（`/disnans/…`・`/offsave/…`・`/pinohub/…`・`/api/health`） |
| `<IP>:8080`・`127.0.0.1:8080` | 旧 disnans-server と同じ（Tailscale Serve の `/dav` も、前の設定のまま動く） |
| `<IP>:8090` | 旧 offsave-server と同じ |

## 2. アプリの接続先（クライアント）

Disnans v0.2.89・Offsave v0.3.12 から、アプリが起動のときに、保存済みの前の形の URL を統合の URL に書き換える（各アプリの `app/src/lib/serverMove.ts`）。新しい URL の `/api/me` が通ったときのみ書き換え、通らなければ 6 時間あけてやり直す。Tailscale の ACL で、共有で入った人に 8100 を許可していないと、その人は移らない。

| アプリ | 前 | 移行後 |
| --- | --- | --- |
| Disnans | `http://<IP>:8080` | `http://<IP>:8100/disnans` |
| Offsave | `http://<IP>:8090` | `http://<IP>:8100/offsave` |

どちらのアプリも、URL のパスの後ろに `/api/…` をつなぐ作り（Android のネイティブ・CLI も同じ）。Disnans の CLI のみを使っている場合は、`disnans config set-server <IP>:8100/disnans` で手で移す（v0.2.99-beta.1 まで）。

Disnans の v0.2.99-beta.1 より後の版と、Offsave v0.3.21 以降は、接続先を Pinohub から受け取ります。保存済みの URL は使わず、書き換えも設定の入力もありません。Pinohub にサーバー（`http://<IP>:8100`）を指定します。

## 3. 旧アドレスを閉じる

閉じると、接続先が移っていないアプリと CLI はつながらなくなる。先に、利用者がいないことと、共有で入った人に Tailscale の ACL で 8100 を許可していることを確認する。

旧アドレス（8080・8090）に来た人は、ログに 1 時間に 1 回まで残る（v0.3.8 から。Tailscale Serve の `/dav` 経由は Tailscale のログイン名、それ以外は送信元の IP）。

```sh
ssh cucum-ubu24 'journalctl --user -u pino-works-server --since "-14 days" | grep "legacy address still in use"'
```

8100 番の `/disnans/dav/` を使った人も、同じ頻度で `WebDAV still in use` と残る。

1. `scripts/deploy.sh` の service の `Environment=` から `PINO_LEGACY_*` を外す。同じスクリプトの最後にある、8080 の応答の確認も外す
2. 配置し直す（`scripts/deploy.sh`）
3. Tailscale Serve の `/dav` を統合に向ける

   ```sh
   tailscale serve --bg --https=8445 --set-path /dav http://127.0.0.1:8100/disnans/dav
   ```

## アプリのリポジトリとの関係

- サーバーのコードとリリースは、このリポジトリにある（disnans v0.2.89・offsave v0.3.12 で移した）
- Disnans の CLI の結合テストは、このリポジトリの `crates/disnans` を git（タグ）で読む。Android の通話の相互接続試験は、このリポジトリのリリースのバイナリを使う
