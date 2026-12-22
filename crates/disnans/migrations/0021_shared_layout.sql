-- Present once the attachment bodies were moved to the share. From then on the database, not the
-- staging manifest, is the record of where each body is, and the legacy layout must not use it.
CREATE TABLE shared_layout (
    slot      INTEGER PRIMARY KEY CHECK (slot = 1),
    shared_id TEXT NOT NULL
);

-- Bodies on the share whose rows were deleted. Committed with the deletion, replayed until the
-- file is gone. `digest` keeps a different file with the same name from being removed.
CREATE TABLE attachment_removal (
    name   TEXT PRIMARY KEY NOT NULL,
    digest BLOB NOT NULL
);
