-- No product size cap on a model file (ASSIST-35 as amended 2026-12-02): the 8 GiB cap was this
-- development host's GPU memory, not a property of Mimik. A size is at least 1 byte; the
-- SQLite integer is its only upper bound. SQLite cannot change a CHECK in place, so both tables
-- are rebuilt in this one transaction with every row kept under its id (as 032 did), and the
-- downloads' AUTOINCREMENT counter is carried over, so an id is never reused. The migration can
-- run again over a current schema (tests that rewind the version do). A database rewound below
-- 032 runs 032's rebuild again, whose CHECK still has the 8 GiB bound: a larger row then fails
-- that reopen (only test fixtures and old backups rewind).
CREATE TEMP TABLE assistant_models_old AS SELECT * FROM assistant_models;
CREATE TEMP TABLE assistant_model_choice_old AS SELECT * FROM assistant_model_choice;
DROP TABLE assistant_model_choice;
DROP TABLE assistant_models;
CREATE TABLE assistant_models (
 id INTEGER PRIMARY KEY,
 spec TEXT NOT NULL CHECK(length(CAST(spec AS BLOB)) BETWEEN 7 AND 512 AND spec GLOB 'local:?*' AND instr(spec,char(0))=0),
 file_name TEXT NOT NULL CHECK(length(file_name) BETWEEN 6 AND 128 AND file_name GLOB '*.gguf' AND file_name NOT GLOB '.*' AND file_name NOT GLOB '*[^A-Za-z0-9._-]*'),
 sha256 TEXT NOT NULL CHECK(length(sha256)=64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
 size INTEGER CHECK(size IS NULL OR size>=1),
 alias TEXT NOT NULL CHECK(length(CAST(alias AS BLOB)) BETWEEN 1 AND 128 AND alias NOT GLOB '*[^A-Za-z0-9._-]*'),
 trial TEXT CHECK(trial IS NULL OR (json_valid(trial) AND json_type(trial)='object' AND length(CAST(trial AS BLOB))<=8192)),
 recorded_at INTEGER NOT NULL CHECK(recorded_at>0)
) STRICT;
CREATE TABLE assistant_model_choice (
 id INTEGER PRIMARY KEY CHECK(id=1),
 active_model INTEGER NOT NULL REFERENCES assistant_models(id),
 previous_model INTEGER REFERENCES assistant_models(id) CHECK(previous_model IS NULL OR previous_model<>active_model),
 changed_by INTEGER NOT NULL CHECK(changed_by>0),
 changed_at INTEGER NOT NULL CHECK(changed_at>0)
) STRICT;
INSERT INTO assistant_models(id,spec,file_name,sha256,size,alias,trial,recorded_at)
 SELECT id,spec,file_name,sha256,size,alias,trial,recorded_at FROM assistant_models_old;
INSERT INTO assistant_model_choice(id,active_model,previous_model,changed_by,changed_at)
 SELECT id,active_model,previous_model,changed_by,changed_at FROM assistant_model_choice_old;
DROP TABLE assistant_model_choice_old;
DROP TABLE assistant_models_old;
CREATE TEMP TABLE assistant_downloads_old AS SELECT * FROM assistant_downloads;
CREATE TEMP TABLE assistant_downloads_seq AS
 SELECT seq FROM sqlite_sequence WHERE name='assistant_downloads';
DROP TABLE assistant_downloads;
CREATE TABLE assistant_downloads (
 id INTEGER PRIMARY KEY AUTOINCREMENT,
 spec TEXT NOT NULL UNIQUE CHECK(length(CAST(spec AS BLOB)) BETWEEN 10 AND 512 AND spec GLOB 'hf:?*/?*/?*@????????????????????????????????????????' AND spec GLOB '*.gguf@*' AND substr(spec,length(spec)-39) NOT GLOB '*[^0-9a-f]*' AND spec NOT GLOB '*[^A-Za-z0-9._@/:-]*'),
 file_name TEXT NOT NULL CHECK(length(file_name) BETWEEN 6 AND 128 AND file_name GLOB '*.gguf' AND file_name NOT GLOB '.*' AND file_name NOT GLOB '*[^A-Za-z0-9._-]*'),
 sha256 TEXT NOT NULL CHECK(length(sha256)=64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
 size INTEGER NOT NULL CHECK(size>=1),
 licence_id TEXT CHECK(licence_id IS NULL OR (length(licence_id) BETWEEN 1 AND 64 AND licence_id NOT GLOB '*[^A-Za-z0-9._+-]*')),
 licence_path TEXT CHECK(licence_path IS NULL OR (length(licence_path) BETWEEN 1 AND 512 AND licence_path NOT GLOB '*[^A-Za-z0-9._/-]*' AND licence_path NOT GLOB '*..*' AND licence_path NOT GLOB '/*' AND licence_path NOT GLOB '*/' AND licence_path NOT GLOB '*//*' AND licence_path NOT GLOB './*' AND licence_path NOT GLOB '*/./*' AND licence_path NOT GLOB '*/.')),
 licence_sha256 TEXT CHECK(licence_sha256 IS NULL OR (length(licence_sha256)=64 AND licence_sha256 NOT GLOB '*[^0-9a-f]*')),
 confirmed_by INTEGER NOT NULL CHECK(confirmed_by>0),
 confirmed_at INTEGER NOT NULL CHECK(confirmed_at>0),
 state TEXT NOT NULL CHECK(state IN ('confirmed','complete')),
 completed_at INTEGER CHECK((state='complete')=(completed_at IS NOT NULL) AND (completed_at IS NULL OR completed_at>0))
) STRICT;
CREATE INDEX assistant_downloads_sha256 ON assistant_downloads(sha256);
CREATE INDEX assistant_downloads_file_name ON assistant_downloads(file_name);
INSERT INTO assistant_downloads(id,spec,file_name,sha256,size,licence_id,licence_path,licence_sha256,confirmed_by,confirmed_at,state,completed_at)
 SELECT id,spec,file_name,sha256,size,licence_id,licence_path,licence_sha256,confirmed_by,confirmed_at,state,completed_at FROM assistant_downloads_old;
UPDATE sqlite_sequence SET seq=max(seq,(SELECT seq FROM assistant_downloads_seq))
 WHERE name='assistant_downloads' AND EXISTS(SELECT 1 FROM assistant_downloads_seq);
INSERT INTO sqlite_sequence(name,seq)
 SELECT 'assistant_downloads',seq FROM assistant_downloads_seq
 WHERE NOT EXISTS(SELECT 1 FROM sqlite_sequence WHERE name='assistant_downloads');
DROP TABLE assistant_downloads_seq;
DROP TABLE assistant_downloads_old;
PRAGMA user_version=45;
