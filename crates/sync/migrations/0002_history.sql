-- The history as a person reads it, and how each device said its folder stands. Only additions:
-- an older server still starts on this database (CONTRIBUTING.md).

-- The id of the device which sent the state: it has it, the others may not. NULL: none does.
ALTER TABLE entries ADD COLUMN maker TEXT;

-- `history_seq`: the position up to which this server recorded the folder's changes. An older
-- server moves `seq` and not this, so a larger `seq` tells of changes which are in no entry.
-- `history_gap`: the row in `changes` of the newest entry which such changes follow.
ALTER TABLE folders ADD COLUMN history_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE folders ADD COLUMN history_gap INTEGER NOT NULL DEFAULT 0;
UPDATE folders SET history_seq = seq;

-- One row for each entry of a folder's history (`pinohub_sync_protocol::history`), and one for
-- each large send of a device, which is told and taken back by itself. `part_of`: for a send, the
-- row of the entry which holds it; NULL: an entry. `device`: the id of the device, empty for the
-- share. `at_ms`: when it was last added to. `summary`: what the list says, as JSON, and `large`:
-- whether it is large; NULL until made again after the last change.
CREATE TABLE changes (
    n INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL,
    folder TEXT NOT NULL,
    part_of INTEGER,
    kind TEXT NOT NULL,
    device TEXT NOT NULL,
    name TEXT NOT NULL,
    login TEXT NOT NULL,
    via TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    target_ms INTEGER,
    reverted INTEGER NOT NULL DEFAULT 0,
    summary TEXT,
    large INTEGER
);
CREATE UNIQUE INDEX changes_id ON changes (id);
CREATE INDEX changes_folder ON changes (folder, n);
CREATE INDEX changes_recent ON changes (folder, at_ms);

-- What an entry or a send did to one path: its state before the first change of it and after the
-- last, as JSON.
CREATE TABLE change_items (
    change_n INTEGER NOT NULL,
    path TEXT NOT NULL,
    item TEXT NOT NULL,
    PRIMARY KEY (change_n, path)
) WITHOUT ROWID;

-- What each device last said about its folder.
CREATE TABLE reports (
    folder TEXT NOT NULL,
    device TEXT NOT NULL,
    login TEXT NOT NULL,
    name TEXT NOT NULL,
    mobile INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    syncing INTEGER NOT NULL,
    paused INTEGER NOT NULL,
    at_ms INTEGER NOT NULL,
    synced_ms INTEGER,
    PRIMARY KEY (folder, device)
) WITHOUT ROWID;
