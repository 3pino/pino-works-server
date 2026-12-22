-- One journaled edit at a time, serialized with Disnans file writes.
CREATE TABLE attachment_change (
    slot    INTEGER PRIMARY KEY CHECK (slot = 1),
    file_id TEXT NOT NULL REFERENCES files(id) ON DELETE RESTRICT,
    plan    TEXT NOT NULL
);
