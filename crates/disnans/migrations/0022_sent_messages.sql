-- Which message each message.send became, by its author and the client's ID for it. A send that arrives again
-- (the client did not get the answer) is answered with that message instead of being posted again.
-- A row stays after its message is deleted, so that a late resend does not bring the message back. A send the
-- author cancelled has a row with an empty message_id, which is never posted.
--
-- IF NOT EXISTS: rolling back to an earlier version deletes the record of this migration and leaves the tables,
-- and the next update runs it again.
CREATE TABLE IF NOT EXISTS sent_messages (
    author_id  TEXT NOT NULL,
    client_id  TEXT NOT NULL,
    message_id TEXT NOT NULL,
    PRIMARY KEY (author_id, client_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS sent_messages_message ON sent_messages (message_id);

-- Which file each upload became, by its uploader and the client's ID for it: an upload that arrives again is
-- answered with that file instead of being stored twice.
CREATE TABLE IF NOT EXISTS sent_uploads (
    uploader_id TEXT NOT NULL,
    client_id   TEXT NOT NULL,
    file_id     TEXT NOT NULL,
    PRIMARY KEY (uploader_id, client_id)
) WITHOUT ROWID;
