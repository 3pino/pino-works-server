-- What each device has installed, as its pinohub said in its last hello
-- (`pino-works-server devices`). IF NOT EXISTS: as in 0002 (a rollback to v0.3.14 deletes the
-- records of the migrations after the first, and the next update runs them again).
CREATE TABLE IF NOT EXISTS device_versions (
    device TEXT PRIMARY KEY REFERENCES devices(id) ON DELETE CASCADE,
    os TEXT NOT NULL,
    apps TEXT NOT NULL -- JSON: {"disnans":"0.2.107", ...}
);
