# 旧サーバー（disnans-server・offsave-server）からの移行

## 1. 本番の入れ替え（サーバー）

`scripts/deploy.sh --migrate` を 1 回だけ実行する（初めてのリリースのあと）。

1. `disnans.service` と `offsave.service` を止めて、無効にする（以後は自動更新もしない）
2. `~/disnans/data` と `~/offsave/data` を、`~/pino-works-server/data/disnans`・`data/offsave` に写す（ハードリンクを保つ。元はそのまま残す）
3. `pino-works-server.service` を入れて起動する

待ち受けは次の通り。旧アドレスも同じ中身を返すので、今の版のアプリはそのまま動く。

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

移行のあとに書かれたデータは、古いデータの場所には無い。必要なら、止めた状態で `~/pino-works-server/data/disnans` を `~/disnans/data` へ（Offsave も同じく）写してから起動する。

## 2. アプリの接続先（クライアント）

Disnans v0.2.89・Offsave v0.3.12 から、アプリが起動のときに、保存済みの前の形の URL を統合の URL に書き換える（各アプリの `app/src/lib/serverMove.ts`）。新しい URL の `/api/me` が通ったときだけ書き換え、通らなければ 6 時間あけてやり直す。Tailscale の ACL で、共有で入った人に 8100 を許可していないと、その人は移らない。

| アプリ | 今 | 移行後 |
| --- | --- | --- |
| Disnans | `http://<IP>:8080` | `http://<IP>:8100/disnans` |
| Offsave | `http://<IP>:8090` | `http://<IP>:8100/offsave` |

どちらのアプリも、URL のパスの後ろに `/api/…` をつなぐ作り（Android のネイティブ・CLI も同じ）。Disnans の CLI だけを使っている場合は、`disnans config set-server <IP>:8100/disnans` で手で移す。

### 旧アドレスを閉じる条件

旧アドレス（8080・8090）に来た人は、ログに 1 時間に 1 回まで残る（v0.3.8 から。Tailscale Serve の `/dav` 経由は Tailscale のログイン名、それ以外は送り元の IP）。

```sh
ssh cucum-ubu24 'journalctl --user -u pino-works-server --since "-14 days" | grep "legacy address still in use"'
```

2026-12-15 に、次の 3 つがそろったら外すと決めた（確認は済み。そろったら作業する）。

次の 3 つがそろったら、`PINO_LEGACY_*`（`scripts/deploy.sh` の service の `Environment=`）を外し、Tailscale Serve の `/dav` を統合に向ける。

1. 使っている人全員の Disnans が v0.2.89 以上、Offsave が v0.3.12 以上（書き換えの入った版）
2. 共有で入った人にも、Tailscale の ACL で 8100 を許可している
3. 上のログが 14 日続けて出ていない（Disnans の CLI だけの人も、ここに出る）

2026-12-21 にログを見たところ、最後の記録は 12-18（Tailscale Serve の `/dav`）。その前は 12-17 に Offsave・自分のデバイス、共有で入った 1 人は 12-16 で止まっている。このまま出なければ、3 つ目は 2027-01-01 以降にそろう。

```sh
tailscale serve --bg --https=8445 --set-path /dav http://127.0.0.1:8100/disnans/dav
```

### serverMove.ts を消す条件

旧アドレスを閉じたあとも、しばらく開いていなかったデバイスは、起動のときに `serverMove.ts` で移る（新しい URL の `/api/me` だけを見るので、旧アドレスが閉じていても動く）。旧アドレスを閉じてから 3 か月たったら、disnans・offsave の `app/src/lib/serverMove.ts` とその呼び出しを消す。それより後に初めて開いたデバイスは、設定で接続先を入れ直す。

## 3. アプリのリポジトリの片付け（済み）

- disnans・offsave から `crates/server` とサーバーのリリースを消した（disnans v0.2.89・offsave v0.3.12）
- Disnans の CLI の結合テストは、このリポジトリの `crates/disnans` を git（タグ）で読む。Android の通話の相互接続試験は、このリポジトリのリリースのバイナリを使う
