-- NULL keeps the original files/<ID> layout. Never change attachment IDs or message bodies.
ALTER TABLE files ADD COLUMN path TEXT;
CREATE UNIQUE INDEX files_storage_path ON files(path) WHERE path IS NOT NULL;
