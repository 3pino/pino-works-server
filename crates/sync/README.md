# sync-server

最終更新: v0.3.25

[Pinohub](https://github.com/3pino/pinohub) の Pinohub Sync のサーバー側です。pino-works-server が `/pinohub/api/sync` に載せます。API は [pinohub の development/sync.md](https://github.com/3pino/pinohub/blob/main/development/sync.md) にあります。

## データ

| 場所 | 内容 |
| --- | --- |
| `<PINO_DATA_DIR>/pinohub/sync.db` | 索引、版の一覧、競合、履歴、デバイスの状態 |
| `<PINO_DATA_DIR>/pinohub/backup/sync-<時刻>.db` | 自動更新の前の写し（5 世代） |
| `<共有>/public/<同期フォルダ>/` | ファイル |
| `<共有>/.disnans-sync/objects/` | 版と競合の内容 |
| `<共有>/.disnans-sync/aside/` | 置き換え・削除したファイル（1 日） |
| `<共有>/.disnans-sync/db/sync-<日付>.db` | DB の写し（1 日 1 つ、7 つ） |

`.disnans-sync/` は、Disnans のバックアップに含まれません。

`sync.db` を開けない場合は、同期の API のみ 503 を返します。ほかのアプリは動きます。

## アプリの設定

`/pinohub/api/sync/private` は、利用者ごとの「アプリの設定」です。API は同じです。

- データは `<PINO_DATA_DIR>/pinohub/private/<ログイン名のハッシュ>/` に置きます（所有者のみ読める権限）。共有、SMB には出ません。
- 同期フォルダは `apps` の 1 つで、解除できません。
- 同期するのは、`fixplor/settings.jsonc`、`offsave/settings.jsonc`、`disnans/settings.jsonc`、`widfull/settings.jsonc`、`disnans/drafts/` の下書き、Kakiume の `settings.jsonc`・`user/`・`app/dictionaries/` と学習履歴、テーマの `shared/settings.jsonc`・`shared/themes/*.css` のみです。デバイスは、同期フォルダの `apps` にあるアプリの分のみを送ります。
- Kakiume の学習履歴は `journals/<同期フォルダの ID>/` に置き、行を足すのみです（`GET`・`POST /folders/{id}/journal`）。版・履歴・通知はありません。内容は入力した文章なので、ログに出しません。
- Kakiume の登録語（`user/user_dictionary.tsv`）は、両方で変えた場合に行の単位で合わせます。削除した行は戻りません。元の版が無い場合は両方の行を残します。1 行目が `# kakiume-user-dictionary 1` でない内容は拒否します。
- 辞書を受け取るため、データのディスクに 1 GiB（共有の下限が小さい場合はその値）を残せない内容は受け取りません。
- 自動更新の前に、利用者ごとの `backup/` にも DB の写しを取ります。

## 共有に直接書いた変更

- ファイルは、閉じて 5 秒変化がないときに取り込みます。閉じないファイルは、10 分変化がないときに取り込みます。
- 書かれ続けるファイルは、書き込みが止まってから取り込みます。ほかの変化は先に取り込みます。
- 5 分ごとに、すべての同期フォルダを照合します。
- 同期するファイルがすべて無くなる削除は、デバイスで「反映」か「元に戻す」を選ぶまで取り込みません。「元に戻す」が途中で失敗した場合は、確認待ちのまま、次の照合で続けます。
- そのほかの変化は、件数に関わらず取り込みます。置き換わった内容は版に残り、履歴から戻せます。
- 1 分以内の変化は、履歴の 1 件にまとめます。
- 確認が出た後に追加したファイルは、「元に戻す」でも残します。
- 「元に戻す」を開始した後に書いたファイルは、戻さずに新しい変更にします。
- 権限は、持ち主の実行のビットのみを読みます。r・w の変更は取り込みません。
- 実行の権限のあるファイルが別のファイルに置き換わった場合（書き直して名前を変えるアプリ）は、実行の権限を引き継ぎます。同じファイルの `chmod -x` は取り込みます。
- デバイスから届いた r・w は索引に記録するのみで、共有のファイルには実行の権限のみを付けます。権限のみの変更では、共有のファイルを書き直しません。
- 同期フォルダが共有に無いとき、共有の保存先が無いときは、削除にしません。
- シンボリックリンク、特殊なファイル、除外、Windows で使えない名前は、同期しません。

## v0.3.17 以前に戻す

戻している間の変更は、更新し直しても履歴に出ません。それより前の 1 件の「この時点を復元」は使えません。ファイルごとの版は戻せます。

## DB を写しから戻す

1. `systemctl --user stop pino-works-server`
2. `<PINO_DATA_DIR>/pinohub/` の `sync.db`、`sync.db-wal`、`sync.db-shm` を、別の場所に移します。
3. `<共有>/.disnans-sync/db/` の写しを、`<PINO_DATA_DIR>/pinohub/sync.db` にコピーします。
4. `systemctl --user start pino-works-server`
5. デバイスに共有の確認が出た場合は、「反映」を選びます（共有の今の内容を残します）。「元に戻す」は、共有を写しの時点の内容にします。

写しより後の版と競合は、一覧に出ません。
