-- Diagnostic reports the apps send (`/api/reports`), seen by their sender only.
-- The text is the file reports/<id>.txt.
CREATE TABLE reports (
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
CREATE INDEX reports_login ON reports(login_name, id);
CREATE INDEX reports_created ON reports(created_at);
