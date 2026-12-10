-- The server's users as pinohub knows them (anyone who has reached /pinohub). Keyed by the
-- Tailscale login name, the same key the other apps use.
CREATE TABLE users (
    login_name TEXT PRIMARY KEY,
    display_name TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_seen INTEGER NOT NULL
);

-- One pinohub install. `acked`: the last message (seq) it confirmed.
CREATE TABLE devices (
    id TEXT PRIMARY KEY,
    login_name TEXT NOT NULL REFERENCES users(login_name),
    name TEXT NOT NULL,
    platform TEXT NOT NULL,
    acked INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    last_seen INTEGER NOT NULL
);
CREATE INDEX devices_login ON devices(login_name);

-- Messages for the devices of a user (`device` NULL: all of them), kept until they expire.
CREATE TABLE messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    login_name TEXT NOT NULL,
    device TEXT,
    app TEXT NOT NULL,
    data TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX messages_login_seq ON messages(login_name, seq);
CREATE INDEX messages_expires ON messages(expires_at);

-- Shared clipboard items and files. The content is the file clips/<id>.
CREATE TABLE clips (
    id TEXT PRIMARY KEY,
    from_login TEXT NOT NULL,
    from_device TEXT,
    kind TEXT NOT NULL,
    mime TEXT NOT NULL,
    name TEXT NOT NULL,
    size INTEGER NOT NULL,
    text TEXT,
    created_at INTEGER NOT NULL
);
CREATE INDEX clips_created ON clips(created_at);

-- Who a clip was sent to (the sender is always one of them: their other devices get it too).
CREATE TABLE clip_targets (
    clip_id TEXT NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    login_name TEXT NOT NULL,
    PRIMARY KEY (clip_id, login_name)
);
CREATE INDEX clip_targets_login ON clip_targets(login_name);
