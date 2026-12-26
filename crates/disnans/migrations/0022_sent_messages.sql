-- Which message each message.send became, by its author and the client's ID for it. A send that arrives again
-- (the client did not get the answer) is answered with that message instead of being posted again.
-- A row stays after its message is deleted, so that a late resend does not bring the message back.
CREATE TABLE sent_messages (
    author_id  TEXT NOT NULL,
    client_id  TEXT NOT NULL,
    message_id TEXT NOT NULL,
    PRIMARY KEY (author_id, client_id)
) WITHOUT ROWID;

CREATE INDEX sent_messages_message ON sent_messages (message_id);
