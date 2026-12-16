# 開発

## 構成

| 場所 | 内容 |
| --- | --- |
| `crates/server` | `pino-works-server`（バイナリ）。設定・待ち受け・自動更新・`/api/health`。各アプリを名前の下に載せる |
| `crates/kit` | `server-kit`（ライブラリ）。アプリどうしで共通の部分: 利用者の特定（tailscaled の whois、Tailscale Serve のヘッダー、開発用の `X-Dev-User`。`auth`）、エラーの応答（`AppError`）、DB を開く（`db::open`）、試験用の待ち受け（`testing`） |
| `crates/disnans` | `disnans-server`（ライブラリ）。Disnans の API・WebDAV・DB |
| `crates/offsave` | `offsave-server`（ライブラリ）。Offsave の API・DB |
| `crates/pinohub` | `pinohub-server`（ライブラリ）。デバイスへの配達（push）と、クリップボード・ファイルの共有。ほかのアプリは `Pinohub::send` でデバイスに送る |

アプリとクライアントが共有する型は、アプリのリポジトリの crate を、タグで固定して読む（`Cargo.toml` の `[workspace.dependencies]`）。

- `disnans-shared`（[3pino/disnans](https://github.com/3pino/disnans) の `crates/shared`）
- `offsave-core`（[3pino/offsave](https://github.com/3pino/offsave) の `crates/core`）

プロトコルを変えるときは、アプリ側を先にリリースし、ここの固定（`tag`）を上げて `cargo update -p disnans-shared`（または `-p offsave-core`）する。

アプリを足すときは、`crates/<アプリ>` にライブラリを置き、`build(config, identify)` で `(Router, 状態)` を返す。`identify` は host が 1 つ作って全アプリに渡す（dev では `None`）。アプリは `server_kit::auth::Auth` で利用者を特定し、DB の表と移行（migrations）は自分で持つ。`crates/server/src/lib.rs` の `build` と `Apps::router` で `/<アプリ>` に載せる。データは `<PINO_DATA_DIR>/<アプリ>/`。

## 動かす

```sh
PINO_DEV=1 cargo run -p pino-works-server
curl -H 'X-Dev-User: alice@example' http://127.0.0.1:8100/disnans/api/me
curl -H 'X-Dev-User: alice@example' http://127.0.0.1:8100/offsave/api/me
```

アプリの開発版のクライアントを、旧い URL の形（根に `/api`）のまま使うときは、`PINO_LEGACY_DISNANS_BIND=127.0.0.1:8080`・`PINO_LEGACY_OFFSAVE_BIND=127.0.0.1:8090` を足す。

## 確かめる

```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## リリース

版は `Cargo.toml`（`[workspace.package]`）だけが持つ（[scripts/version-files.txt](scripts/version-files.txt)）。アプリの版とは別。

```sh
npx --yes -p github:3pino/works#v0.18.0 release-version bump 0.1.1   # Cargo.toml と Cargo.lock を上げる
git commit -am "v0.1.1" && git push
git tag -a v0.1.1 -m "..." && git push origin v0.1.1                  # ここから release.yml が動く
```

`release.yml` が、版の照合と下書き（3pino/works の `release-create`）、ubuntu-22.04 でのビルド（3pino Works の例外。本番のホストより古い glibc で作る）、`pino-works-server_linux-x64` と `.sha256` の添付、公開を行う。公開すると、本番は 10 分以内に自動で入れ替わる。

本番への初めての配置と、旧サーバーからの移行は [docs/migration.md](docs/migration.md)。
