# sync-server

最終更新: v0.3.15

[Pinohub](https://github.com/3pino/pinohub) の Pinohub Sync のサーバー側です。pino-works-server が `/pinohub/api/sync` に載せます。API は [pinohub の development/sync.md](https://github.com/3pino/pinohub/blob/main/development/sync.md) にあります。

## データ

| 場所 | 内容 |
| --- | --- |
| `<PINO_DATA_DIR>/pinohub/sync.db` | 索引、版の一覧、競合 |
| `<PINO_DATA_DIR>/pinohub/backup/sync-<時刻>.db` | 自動更新の前の写し（5 世代） |
| `<共有>/public/<同期フォルダ>/` | ファイル |
| `<共有>/.disnans-sync/objects/` | 版と競合の内容 |
| `<共有>/.disnans-sync/aside/` | 置き換え・削除したファイル（1 日） |
| `<共有>/.disnans-sync/db/` | DB の 1 日ごとの写し（7 世代） |

`.disnans-sync/` は、Disnans のバックアップに含まれません。

## 共有に直接書いた変更

- ファイルは、閉じて 5 秒変化がないときに取り込みます。閉じないファイルは、10 分変化がないときに取り込みます。
- 5 分ごとに、すべての同期フォルダを照合します。
- 大量の削除や書き換えは、デバイスで反映か取り消しを選ぶまで取り込みません。
- 同期フォルダが共有に無いとき、共有の保存先が無いときは、削除にしません。
- シンボリックリンク、特殊なファイル、除外、Windows で使えない名前は、同期しません。
