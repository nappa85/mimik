ALTER TABLE private_sheets ADD COLUMN list_name TEXT GENERATED ALWAYS AS (CASE WHEN json_type(snapshot,'$.name')='text' AND length(json_extract(snapshot,'$.name'))<=100 THEN json_extract(snapshot,'$.name') END) VIRTUAL;
-- The sheet lists, the Master workspace and the home's sheet names read every value from an
-- index, never a sheet row, so no snapshot is loaded to show a name (RR-L3: a cold list of 32
-- near-1 MiB sheets read 39 MiB). The
-- name (a string of at most 100 characters, else none) is computed when an index entry is
-- written. The three list indexes keep their names and leading columns (the 043 triggers name
-- `private_sheets_classes` with INDEXED BY). After the first line every statement can run
-- again on a database rewound below 044.
DROP INDEX IF EXISTS private_sheets_personal;
CREATE INDEX private_sheets_personal ON private_sheets(custodian_id,id,list_name,state,revision);
DROP INDEX IF EXISTS private_sheets_custody;
CREATE INDEX private_sheets_custody ON private_sheets(campaign_id,custodian_id,id,list_name,state,revision);
DROP INDEX IF EXISTS private_sheets_classes;
CREATE INDEX private_sheets_classes ON private_sheets(campaign_id,is_npc,id,list_name,state,revision,custodian_id);
DROP INDEX IF EXISTS private_sheets_names;
CREATE INDEX private_sheets_names ON private_sheets(id,list_name);
PRAGMA user_version=44;
