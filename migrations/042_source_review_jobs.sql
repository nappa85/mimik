-- The in-app API reviewer's job storage (docs/sources-and-retrieval.md, API reviewer — the
-- send path; migration 042):
-- one reviewer job at a time for the install, one row per selected page. The job columns
-- (source, binding hash, the source's bundle and PDF hashes as they were at start, endpoint,
-- requested model, state, reason, times) repeat on every row of the job so one DELETE by job id
-- removes the whole job: the endpoint (base URL) and the requested model are stored at start,
-- so the saved report names what the job ran with, not a later setting, and the bundle hash
-- stored at start is the one the saved report's binding is checked against (the source's
-- current bundle may have changed since). The page columns carry the confirmed payload hash,
-- the page's state, its findings (at most the 4 MiB reply bound), the model the reply named, its
-- usage (a few integers) and the fixed failure reason. The API key is never in any column; the
-- failure reasons are fixed messages (status codes map to fixed texts, provider error bodies are
-- never stored). Rows are deleted when the job's report is saved or the job is discarded.
-- Job ids come from the monotonic counter table, never reused after a delete (not max(id)+1).
-- IF NOT EXISTS so tests that rewind the version can run it again.
CREATE TABLE IF NOT EXISTS source_review_jobs (
 id INTEGER NOT NULL CHECK(id>0),
 source_id INTEGER NOT NULL REFERENCES sources(id),
 binding_hash TEXT NOT NULL CHECK(length(CAST(binding_hash AS BLOB))=64 AND binding_hash NOT GLOB '*[^0-9a-f]*'),
 bundle_hash TEXT NOT NULL CHECK(length(CAST(bundle_hash AS BLOB))=64 AND bundle_hash NOT GLOB '*[^0-9a-f]*'),
 pdf_hash TEXT NOT NULL CHECK(length(CAST(pdf_hash AS BLOB))=64 AND pdf_hash NOT GLOB '*[^0-9a-f]*'),
 endpoint TEXT NOT NULL CHECK(length(CAST(endpoint AS BLOB))<=2048 AND instr(endpoint,char(0))=0),
 requested_model TEXT NOT NULL CHECK(length(CAST(requested_model AS BLOB))<=200 AND instr(requested_model,char(0))=0),
 state TEXT NOT NULL CHECK(state IN ('running','succeeded','failed','cancelled','interrupted')),
 reason TEXT CHECK(reason IS NULL OR (length(CAST(reason AS BLOB))<=200 AND instr(reason,char(0))=0)),
 created_at INTEGER NOT NULL CHECK(created_at>0),
 started_at INTEGER NOT NULL CHECK(started_at>=created_at),
 finished_at INTEGER CHECK(finished_at IS NULL OR finished_at>=created_at),
 page_id INTEGER NOT NULL REFERENCES source_pages(id),
 pdf_page INTEGER NOT NULL CHECK(pdf_page>0),
 payload_hash TEXT NOT NULL CHECK(length(CAST(payload_hash AS BLOB))=64 AND payload_hash NOT GLOB '*[^0-9a-f]*'),
 page_state TEXT NOT NULL CHECK(page_state IN ('pending','running','succeeded','failed','cancelled')),
 findings TEXT CHECK(findings IS NULL OR (length(CAST(findings AS BLOB))<=4194304 AND json_valid(findings) AND instr(findings,char(0))=0)),
 returned_model TEXT CHECK(returned_model IS NULL OR (length(CAST(returned_model AS BLOB))<=200 AND instr(returned_model,char(0))=0)),
 usage TEXT CHECK(usage IS NULL OR (length(CAST(usage AS BLOB))<=1024 AND json_valid(usage) AND json_type(usage)='object')),
 failure TEXT CHECK(failure IS NULL OR (length(CAST(failure AS BLOB))<=200 AND instr(failure,char(0))=0)),
 PRIMARY KEY(id,page_id)
) STRICT;
CREATE INDEX IF NOT EXISTS source_review_jobs_by_source ON source_review_jobs(source_id);
CREATE TABLE IF NOT EXISTS source_review_job_ids (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 last_id INTEGER NOT NULL CHECK(last_id>=0)
) STRICT;
INSERT INTO source_review_job_ids(singleton,last_id) VALUES(1,0) ON CONFLICT(singleton) DO NOTHING;
PRAGMA user_version=42;
