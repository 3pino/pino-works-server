-- 監視を一時停止するアプリ（Accessibility を拒むアプリ）の一覧を、ユーザーごとから、全員で 1 つに変える。
-- 誰でも足したり外したりでき、変えると全員に通知する。いままでの、ユーザーごとの一覧は、和集合で引き継ぐ。
CREATE TABLE pause_apps_shared (
    key TEXT PRIMARY KEY,
    author_id TEXT NOT NULL REFERENCES users(id),
    created_at INTEGER NOT NULL
);
INSERT INTO pause_apps_shared (key, author_id, created_at)
    SELECT key, MIN(author_id), MIN(created_at) FROM pause_apps GROUP BY key;
DROP TABLE pause_apps;

-- 全員で 1 つの設定を変えたときのイベント。友達かどうかに関係なく、全員の一覧に出す。
ALTER TABLE events ADD COLUMN shared INTEGER NOT NULL DEFAULT 0;
