-- The pinohub id of the device beside its name: the name a device has now is looked up by it.
-- Empty: the share, or not known. Only additions: an older server still starts on this database
-- (CONTRIBUTING.md).
ALTER TABLE entries ADD COLUMN device_id TEXT NOT NULL DEFAULT '';
ALTER TABLE versions ADD COLUMN device_id TEXT NOT NULL DEFAULT '';
ALTER TABLE conflicts ADD COLUMN device_id TEXT NOT NULL DEFAULT '';

-- What is there already, where the sending device was recorded.
UPDATE entries SET device_id = maker WHERE maker IS NOT NULL;
UPDATE versions SET device_id = e.maker FROM entries AS e
    WHERE e.folder = versions.folder AND e.path = versions.path
    AND e.version = versions.version AND e.maker IS NOT NULL;
