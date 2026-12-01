-- Capacity limits are safety-only (RR-8, RR-L2): the instance-wide counts (128 campaigns, 2,048
-- private sheets), the campaigns per creator and the members plus requesters per campaign go.
-- The retained sheets per custodian per campaign stay (32): the departure freezes them inside
-- one request. Each trigger is recreated as its latest definition (012, 038) minus the removed
-- counts; `private_sheets_update` and the 039 NPC triggers are untouched. Every statement can
-- run again on a database rewound below 043.
DROP TRIGGER IF EXISTS campaigns_insert;
CREATE TRIGGER campaigns_insert BEFORE INSERT ON campaigns BEGIN
 SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM campaign_request_auth WHERE account_id=NEW.creator_id) THEN RAISE(ABORT,'campaign auth required') END;
 SELECT CASE WHEN EXISTS(SELECT 1 FROM campaigns WHERE id=NEW.id) OR NOT EXISTS(SELECT 1 FROM accounts WHERE id=NEW.creator_id AND state='enabled') THEN RAISE(ABORT,'invalid campaign creation') END;
END;
DROP TRIGGER IF EXISTS campaign_members_insert;
CREATE TRIGGER campaign_members_insert BEFORE INSERT ON campaign_members BEGIN
 SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM campaign_request_auth a JOIN campaigns c ON c.id=NEW.campaign_id WHERE (c.creator_id=a.account_id AND NEW.account_id=a.account_id) OR EXISTS(SELECT 1 FROM campaign_members m WHERE m.campaign_id=c.id AND m.account_id=a.account_id AND m.state='active' AND m.role='master')) THEN RAISE(ABORT,'membership auth required') END;
 SELECT CASE WHEN NEW.revision!=1 OR NEW.state!='active' OR EXISTS(SELECT 1 FROM campaign_members WHERE campaign_id=NEW.campaign_id AND account_id=NEW.account_id) OR NOT EXISTS(SELECT 1 FROM accounts WHERE id=NEW.account_id AND state='enabled') OR NEW.role!=CASE WHEN (SELECT creator_id FROM campaigns WHERE id=NEW.campaign_id)=NEW.account_id THEN 'master' ELSE 'player' END THEN RAISE(ABORT,'invalid initial membership') END;
END;
DROP TRIGGER IF EXISTS campaign_requests_insert;
CREATE TRIGGER campaign_requests_insert BEFORE INSERT ON campaign_requests BEGIN
 SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM campaign_request_auth WHERE account_id=NEW.account_id) THEN RAISE(ABORT,'request auth required') END;
 SELECT CASE WHEN NEW.revision!=1 OR NEW.state!='pending' OR EXISTS(SELECT 1 FROM campaign_requests WHERE campaign_id=NEW.campaign_id AND account_id=NEW.account_id) OR EXISTS(SELECT 1 FROM campaign_members WHERE campaign_id=NEW.campaign_id AND account_id=NEW.account_id AND state='active') OR NOT EXISTS(SELECT 1 FROM accounts WHERE id=NEW.account_id AND state='enabled') THEN RAISE(ABORT,'invalid join request') END;
END;
DROP TRIGGER IF EXISTS private_sheets_insert;
CREATE TRIGGER private_sheets_insert BEFORE INSERT ON private_sheets BEGIN
 SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM campaign_request_auth a JOIN campaign_members m ON m.account_id=a.account_id AND m.campaign_id=NEW.campaign_id AND m.state='active' WHERE a.account_id=NEW.custodian_id) OR NOT EXISTS(SELECT 1 FROM campaign_members m JOIN accounts a ON a.id=m.account_id WHERE m.campaign_id=NEW.campaign_id AND m.role='master' AND m.state='active' AND a.state='enabled') THEN RAISE(ABORT,'private auth required') END;
 SELECT CASE WHEN NEW.kind IS NOT 'runtime' OR json_extract(NEW.pin,'$.type') IS NOT 'runtime' OR json_extract(NEW.pin,'$.schema') IS NOT 1 OR NOT EXISTS(SELECT 1 FROM definition_versions v WHERE v.id=json_extract(NEW.pin,'$.version_id') AND v.version=json_extract(NEW.pin,'$.version') AND v.content_hash=json_extract(NEW.pin,'$.content_hash') AND v.game_id=NEW.game_id AND v.edition_id=NEW.edition_id) THEN RAISE(ABORT,'private pin relation') END;
 SELECT CASE WHEN NEW.revision!=1 OR NEW.state!='active' OR EXISTS(SELECT 1 FROM private_sheets WHERE id=NEW.id) OR NOT EXISTS(SELECT 1 FROM campaigns WHERE id=NEW.campaign_id AND game_id=NEW.game_id AND edition_id=NEW.edition_id) OR (SELECT count(*) FROM private_sheets WHERE campaign_id=NEW.campaign_id AND custodian_id=NEW.custodian_id)>=32 THEN RAISE(ABORT,'invalid private creation') END;
END;

-- The live revision's edit time of each sheet, for the Master's home: the latest edited sheets
-- of a campaign are read through `(campaign_id, edited_at)`, a few rows per campaign, never
-- every sheet. Kept by the append-only history in the same transaction as every revision;
-- the side table needs no change to `private_sheets` or its update trigger. `is_npc` (after the snapshot in the row)
-- is read through `private_sheets_classes`, never from the table, so no snapshot is read.
CREATE TABLE IF NOT EXISTS private_sheet_edits (
 sheet_id INTEGER PRIMARY KEY REFERENCES private_sheets(id),
 campaign_id INTEGER NOT NULL,
 is_npc INTEGER NOT NULL CHECK(is_npc IN (0,1)),
 revision INTEGER NOT NULL CHECK(revision>0),
 edited_at INTEGER NOT NULL,
 FOREIGN KEY(sheet_id,revision) REFERENCES private_sheet_history(sheet_id,revision)
) STRICT;
CREATE INDEX IF NOT EXISTS private_sheet_edits_campaign ON private_sheet_edits(campaign_id,edited_at,sheet_id);
-- A row always mirrors its sheet: the sheet's campaign and class, and a history row's revision
-- and time; an update only moves it forward to a later history row. Rows are never deleted.
CREATE TRIGGER IF NOT EXISTS private_sheet_edits_insert BEFORE INSERT ON private_sheet_edits BEGIN
 SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM private_sheets s INDEXED BY private_sheets_classes WHERE s.campaign_id=NEW.campaign_id AND s.is_npc=NEW.is_npc AND s.id=NEW.sheet_id) OR NOT EXISTS(SELECT 1 FROM private_sheet_history h INDEXED BY private_sheet_history_time WHERE h.sheet_id=NEW.sheet_id AND h.revision=NEW.revision AND h.occurred_at=NEW.edited_at) THEN RAISE(ABORT,'invalid sheet edit time') END;
END;
CREATE TRIGGER IF NOT EXISTS private_sheet_edits_update BEFORE UPDATE ON private_sheet_edits BEGIN
 SELECT CASE WHEN NEW.sheet_id IS NOT OLD.sheet_id OR NEW.campaign_id IS NOT OLD.campaign_id OR NEW.is_npc IS NOT OLD.is_npc OR NEW.revision<=OLD.revision OR NOT EXISTS(SELECT 1 FROM private_sheet_history h INDEXED BY private_sheet_history_time WHERE h.sheet_id=NEW.sheet_id AND h.revision=NEW.revision AND h.occurred_at=NEW.edited_at) THEN RAISE(ABORT,'invalid sheet edit time') END;
END;
CREATE TRIGGER IF NOT EXISTS private_sheet_edits_delete BEFORE DELETE ON private_sheet_edits BEGIN SELECT RAISE(ABORT,'sheet edit times permanent'); END;
CREATE TRIGGER IF NOT EXISTS private_sheet_edits_keep AFTER INSERT ON private_sheet_history BEGIN
 INSERT INTO private_sheet_edits(sheet_id,campaign_id,is_npc,revision,edited_at)
  SELECT s.id,s.campaign_id,s.is_npc,NEW.revision,NEW.occurred_at FROM private_sheets s INDEXED BY private_sheets_classes
  WHERE s.campaign_id=(SELECT campaign_id FROM private_sheets WHERE id=NEW.sheet_id) AND s.is_npc IN (0,1) AND s.id=NEW.sheet_id
  ON CONFLICT(sheet_id) DO UPDATE SET revision=excluded.revision,edited_at=excluded.edited_at;
END;
-- Existing sheets: their live revision's history row, through the covering time index (040).
INSERT OR IGNORE INTO private_sheet_edits(sheet_id,campaign_id,is_npc,revision,edited_at)
 SELECT s.id,s.campaign_id,s.is_npc,h.revision,h.occurred_at
 FROM private_sheets s INDEXED BY private_sheets_classes
 JOIN private_sheet_history h INDEXED BY private_sheet_history_time ON h.sheet_id=s.id
 WHERE s.is_npc IN (0,1) AND h.revision=(SELECT revision FROM private_sheets WHERE id=s.id);

-- Pending join requests per campaign (resolved requests are never deleted): the Master's home
-- and the roster read only these.
CREATE INDEX IF NOT EXISTS campaign_requests_pending ON campaign_requests(campaign_id,account_id) WHERE state='pending';
PRAGMA user_version=43;
