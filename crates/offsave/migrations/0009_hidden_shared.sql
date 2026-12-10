-- 非表示のアプリの一覧を、ユーザーごとから、全員で 1 つに変える（表示だけの設定。誰が見ても同じ基準にする）。
-- いままでの、ユーザーごとの一覧は、和集合で引き継ぐ。
CREATE TABLE hidden_shared (
    key TEXT PRIMARY KEY,
    author_id TEXT NOT NULL REFERENCES users(id),
    created_at INTEGER NOT NULL
);
INSERT INTO hidden_shared (key, author_id, created_at)
    SELECT key, MIN(author_id), MIN(created_at) FROM hidden_keys GROUP BY key;
DROP TABLE hidden_keys;
