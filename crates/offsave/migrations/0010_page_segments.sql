-- ブラウザで見ていたページ（サイトごとの、ページの題名と見ていた区間）。友達の画面の「見たページ」に出す。
-- 記録するのは題名だけ。URL のパス・クエリ・フラグメントは、デバイスで捨てていて、ここには来ない。
CREATE TABLE page_segments (
    device_id TEXT NOT NULL REFERENCES devices(id),
    user_id TEXT NOT NULL REFERENCES users(id),
    key TEXT NOT NULL,
    title TEXT NOT NULL,
    start INTEGER NOT NULL,
    "end" INTEGER NOT NULL,
    PRIMARY KEY (device_id, key, start)
);
CREATE INDEX page_user_key_end ON page_segments(user_id, key, "end");
