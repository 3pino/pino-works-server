-- The intent is committed together with the post (or the new library entry).
-- A pending body stays private by path until verified on the share.
CREATE TABLE attachment_publication (
    file_id TEXT PRIMARY KEY NOT NULL REFERENCES files(id) ON DELETE RESTRICT,
    name    TEXT NOT NULL UNIQUE
);
