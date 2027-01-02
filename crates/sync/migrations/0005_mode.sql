-- The read, write and execute permissions of a file (0o777). NULL: no device told them, and
-- only `executable` is known.
ALTER TABLE entries ADD COLUMN mode INTEGER;
ALTER TABLE versions ADD COLUMN mode INTEGER;
ALTER TABLE conflicts ADD COLUMN mode INTEGER;
