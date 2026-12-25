-- Diagnostic reports the apps send (`/api/reports`), seen by their sender only.
-- The text is the file reports/<id>.txt.
-- IF NOT EXISTS: a rollback to v0.3.14 deletes this migration's record (README), and the next
-- update runs it again over the table that stayed.
CREATE TABLE IF NOT EXISTS reports (
    id TEXT PRIMARY KEY,
    login_name TEXT NOT NULL,
    device TEXT,
    app TEXT NOT NULL,
    version TEXT NOT NULL,
    platform TEXT NOT NULL,
    os TEXT NOT NULL,
    summary TEXT NOT NULL,
    size INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS reports_login ON reports(login_name, id);
CREATE INDEX IF NOT EXISTS reports_created ON reports(created_at);
