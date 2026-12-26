-- Pinohub Sync: the index of the sync folders, their versions and conflicts. The files themselves
-- stay on the share. Paths are relative to their sync folder.

-- `seq`: the newest position of the folder's changes. `removed_at`: unregistered (its history stays).
-- `waiting`: a large change of the share was seen and is not answered.
CREATE TABLE folders (
    id TEXT PRIMARY KEY,
    path TEXT NOT NULL,
    settings TEXT NOT NULL,
    seq INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    removed_at INTEGER,
    waiting INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX folders_path ON folders (path) WHERE removed_at IS NULL;

-- A random text for each position, so that a device sees that the DB went back to an older copy.
CREATE TABLE positions (
    folder TEXT NOT NULL,
    seq INTEGER NOT NULL,
    nonce TEXT NOT NULL,
    PRIMARY KEY (folder, seq)
) WITHOUT ROWID;

-- The newest state of each path; deletion records stay. `key`: the name without case (clashes).
-- `disk`, `checked_ms`: what the file on the share looked like when it was read, and when.
CREATE TABLE entries (
    folder TEXT NOT NULL,
    path TEXT NOT NULL,
    key TEXT NOT NULL,
    kind TEXT NOT NULL,
    hash TEXT,
    size INTEGER,
    executable INTEGER,
    modified_ms INTEGER,
    edited_ms INTEGER,
    version TEXT NOT NULL,
    seq INTEGER NOT NULL,
    at_ms INTEGER NOT NULL,
    device TEXT NOT NULL,
    login TEXT NOT NULL,
    via TEXT NOT NULL,
    disk TEXT,
    checked_ms INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (folder, path)
) WITHOUT ROWID;
CREATE INDEX entries_seq ON entries (folder, seq);
CREATE INDEX entries_key ON entries (folder, key);

-- Every state a path had, and contents which never became current. `hash` NULL: a deletion.
-- `lost`: lost a conflict, or was replaced by a change not based on it (kept the full period).
CREATE TABLE versions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    folder TEXT NOT NULL,
    path TEXT NOT NULL,
    version TEXT NOT NULL,
    hash TEXT,
    size INTEGER,
    executable INTEGER,
    modified_ms INTEGER,
    edited_ms INTEGER,
    at_ms INTEGER NOT NULL,
    device TEXT NOT NULL,
    login TEXT NOT NULL,
    via TEXT NOT NULL,
    lost INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX versions_path ON versions (folder, path);

-- Contents waiting for a person to choose.
CREATE TABLE conflicts (
    id TEXT PRIMARY KEY,
    folder TEXT NOT NULL,
    path TEXT NOT NULL,
    hash TEXT NOT NULL,
    size INTEGER NOT NULL,
    executable INTEGER NOT NULL,
    modified_ms INTEGER NOT NULL,
    edited_ms INTEGER,
    at_ms INTEGER NOT NULL,
    device TEXT NOT NULL,
    login TEXT NOT NULL,
    via TEXT NOT NULL
);
CREATE INDEX conflicts_folder ON conflicts (folder);

-- Folders which a device deleted but which stay on the share for files that are not synchronised.
CREATE TABLE kept (
    folder TEXT NOT NULL,
    path TEXT NOT NULL,
    PRIMARY KEY (folder, path)
) WITHOUT ROWID;

-- The devices which read a folder's changes: they are told about new ones.
CREATE TABLE watchers (
    folder TEXT NOT NULL,
    device TEXT NOT NULL,
    login TEXT NOT NULL,
    since INTEGER NOT NULL,
    seen_at INTEGER NOT NULL,
    PRIMARY KEY (folder, device)
) WITHOUT ROWID;

-- What the waiting large change added and deleted when it was first seen: what is added later is
-- not part of it. `added`: a new file (`hash`) or folder (NULL); else the path was deleted.
CREATE TABLE waiting_paths (
    folder TEXT NOT NULL,
    path TEXT NOT NULL,
    added INTEGER NOT NULL,
    hash TEXT,
    PRIMARY KEY (folder, path, added)
) WITHOUT ROWID;

-- The paths of an undo of a large change of the share which is not finished. What belongs there is
-- what the index says. `found`: what the file there held when the person chose (NULL: no file).
CREATE TABLE undos (
    folder TEXT NOT NULL,
    path TEXT NOT NULL,
    found TEXT,
    PRIMARY KEY (folder, path)
) WITHOUT ROWID;

-- Files taken off the share by a change, kept for a day for programs which still have them open.
-- `hash`: what it held when last looked at; `disk`: how it looked then.
CREATE TABLE asides (
    id TEXT PRIMARY KEY,
    folder TEXT NOT NULL,
    path TEXT NOT NULL,
    hash TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    disk TEXT
);
