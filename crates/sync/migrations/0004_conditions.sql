-- Whether the app of a device knew the conditions of an exclude list when it last reported. 0: it
-- did not, or the report is from before this column. Only an addition: an older server still starts
-- on this database (CONTRIBUTING.md).
ALTER TABLE reports ADD COLUMN conditions INTEGER NOT NULL DEFAULT 0;
