# 開発

最終更新: v0.3.22

## 構成

| 場所 | 内容 |
| --- | --- |
| `crates/server` | `pino-works-server`（バイナリ）。設定・待ち受け・自動更新・`/api/health`。各アプリを名前の下に載せる |
| `crates/kit` | `server-kit`（ライブラリ）。アプリどうしで共通の部分: 利用者の特定（tailscaled の whois、Tailscale Serve のヘッダー、開発用の `X-Dev-User`。`auth`）、エラーの応答（`AppError`）、DB を開く（`db::open`）、試験用の待ち受け（`testing`） |
| `crates/disnans` | `disnans-server`（ライブラリ）。Disnans の API・WebDAV・DB |
| `crates/offsave` | `offsave-server`（ライブラリ）。Offsave の API・DB |
| `crates/pinohub` | `pinohub-server`（ライブラリ）。デバイスへの配達（push）と、クリップボード・ファイルの共有、診断ログの受け取り。ほかのアプリは `Pinohub::send` でデバイスに送る |
| `crates/sync` | `sync-server`（ライブラリ）。Pinohub Sync の API と DB（[README](crates/sync/README.md)） |

アプリとクライアントが共有する型は、アプリのリポジトリの crate を、タグで固定して読む（`Cargo.toml` の `[workspace.dependencies]`）。

- `disnans-shared`（[3pino/disnans](https://github.com/3pino/disnans) の `crates/shared`）
- `offsave-core`（[3pino/offsave](https://github.com/3pino/offsave) の `crates/core`）
- `pinohub-sync-protocol`・`pinohub-sync-core`（[3pino/pinohub](https://github.com/3pino/pinohub) の `crates/`）

プロトコルを変えるときは、アプリ側を先にリリースし、ここの固定（`tag`）を上げて `cargo update -p disnans-shared`（または `-p offsave-core`）する。

アプリを足すときは、`crates/<アプリ>` にライブラリを置き、`build(config, identify)` で `(Router, 状態)` を返す。`identify` は host が 1 つ作って全アプリに渡す（dev では `None`）。アプリは `server_kit::auth::Auth` で利用者を特定し、DB の表と移行（migrations）は自分で持つ。`crates/server/src/lib.rs` の `build` と `Apps::router` で `/<アプリ>` に載せる。データは `<PINO_DATA_DIR>/<アプリ>/`。

## DB の移行

Pinohub の DB の移行は、追加のみにする（表・列・インデックスの追加。追加する列は、NULL 可か既定値つき）。表や列の削除・名前の変更・制約の追加はしない。公開した移行のファイルは、内容を変えない。

Pinohub は、自分の知らない移行の記録を無視して DB を開くので、追加のみなら、前の版に戻しても起動できる（[README](README.md#前の版に戻す)）。Disnans と Offsave の DB は、無視しない。

## 動かす

```sh
PINO_DEV=1 cargo run -p pino-works-server
curl -H 'X-Dev-User: alice@example' http://127.0.0.1:8100/disnans/api/me
curl -H 'X-Dev-User: alice@example' http://127.0.0.1:8100/offsave/api/me
```

アプリの開発版のクライアントを、古い URL の形（根に `/api`）のまま使うときは、`PINO_LEGACY_DISNANS_BIND=127.0.0.1:8080`・`PINO_LEGACY_OFFSAVE_BIND=127.0.0.1:8090` を足す。

## 確かめる

一度だけ `git config core.hooksPath .githooks` を実行すると、`git push` の前に、CI の検査（Rust の clippy・試験を含む）が動き、失敗すると push が止まる（3pino/works の docs/conventions.md の「push の前の検査」）。

```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## 共有フォルダの設定

共有フォルダの直下に `.pino-shared-id` を置き、パスと値を `~/.config/systemd/user/pino-works-server.service.d/disnans-share.conf` の `DISNANS_SHARED_DIR`・`DISNANS_SHARED_ID` に設定します。`scripts/deploy.sh` はこのファイルを変えません。Samba が別のユーザーで読むときは、先にそのグループの既定の ACL を付けます。

```sh
setfacl -m g:disnans-smb:rX -m d:g:disnans-smb:rX /path/to/share
```

## バックアップを試す

Disnans と SMB の書き込みを止めます。`DISNANS_SHARED_DIR` と `DISNANS_SHARED_ID` を指定し、非公開フォルダの中に新しい世代を作ります。

```sh
pino-works-server backup-disnans-shared /path/to/disnans-data /path/to/new-generation
```

復元には同じ世代の `data/` と `share/` を使います。復元先で `.pino-shared-id` と共有フォルダのアクセス権を設定します。このコマンドは既存の世代を上書きしたり消したりしません。

## SMB で公開する

`scripts/deploy.sh --check-disnans-smb` で、共有の設定を実機の別フォルダに置き、`testparm` で確認します。稼働中の Samba には反映しません。

公開するには、先にサービスの設定（`disnans-share.conf`）に `DISNANS_SMB_GROUP=disnans-smb` を足してサーバーを再起動します。その後、表示されたフォルダの `install.sh` を実機で管理者として実行します。Samba 専用のアカウント `pinohub`（パスワードも `pinohub`）を作ります。他の共有に `valid users` が無いと止まります。やめるときは、`/etc/samba/smb.conf` から `include = /etc/samba/pino-disnans.conf` の行を消して `systemctl reload smbd` を実行します。

実機で `rehearse-access.sh` を管理者として実行すると、専用の Unix ユーザーを作り、外付け SSD 上の一時フォルダで権限を試します。既存の共有や Samba の設定は変えません。

## リリース

版は `Cargo.toml`（`[workspace.package]`）だけが持つ（[scripts/version-files.txt](scripts/version-files.txt)）。アプリの版とは別。

```sh
npx --yes -p github:3pino/works#v0.29.7 release-version bump 0.1.1   # Cargo.toml と Cargo.lock を上げる
git commit -am "v0.1.1" && git push
git tag -a v0.1.1 -m "..." && git push origin v0.1.1                  # ここから release.yml が動く
```

`release.yml` が、版の照合と下書き（3pino/works の `release-create`）、ubuntu-22.04 でのビルド（3pino Works の例外。本番のホストより古い glibc で作る）、`pino-works-server_linux-x64` と `.sha256` の添付、公開を行う。公開すると、本番は 10 分以内に自動で入れ替わる。

旧アドレス（8080・8090）を閉じる手順は [docs/migration.md](docs/migration.md)。
