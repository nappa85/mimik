# Capacity limits: from product caps to safety bounds (RR-L2)

Remaining steps only. Decision in force: RR-8 (limits are safety-only: generous technical
bounds against runaway memory, disk or time; no product caps).

## Current caps and what each protects

| Cap | Where | Protects today | Plan |
| --- | --- | --- | --- |
| 128 campaigns per instance | `domain.rs:143`, trigger `campaigns_insert` (012) | home events: one query per mastered campaign, `LIMIT 129` (`home.rs:724-744`) | remove after step 1 |
| 32 campaigns per creator | same | as above | remove, no per-account ceiling (owner, 2026-12-01; step 6) |
| 2,048 private sheets per instance | `sheets.rs:465`, trigger `private_sheets_insert` (038) | home `EDITED_SHEETS` windows over every sheet of the mastered campaigns (`home.rs:487-500`); sheet list query plan (`sheets.rs:197`) | remove after steps 1-2 |
| 64 members plus requesters per campaign | triggers `campaign_members_insert`, `campaign_requests_insert` (012) | sheets per campaign (about 64 × 32); `requests_to_answer` (`home.rs:645-653`) | remove (owner, 2026-12-01: full scope); steps 2-3 |
| 32 retained sheets per custodian per campaign | `sheets.rs:465`, trigger `private_sheets_insert`, departure `domain.rs:229-230, 258-259` | the departure freeze inside one 5 s request (`results.md`, 2026-10-13: about 3 s) | keep; one shared constant (step 4) |
| 6,144 catalogue entries / unit references | `catalogues/decode.rs:25`, `admission.rs:27` | the typo pass has no comparison cap (CAT-10, 20 ms deadline) | keep; document its measured headroom |

Paged is not bounded: each listing's query plan must use an index for its filter, not a
primary-key range scan filtered afterwards.

## Steps

1. **Home events (done).** Rewrite `player_events` (`home.rs:724-744`) as a fixed number of queries
   (join through `campaign_members`, global order and limit over
   `campaign_events(campaign_id, occurred_at)`). Regression test: a Master of more than 129
   campaigns sees an event of the newest one (fails before). Fix the `home.rs:724` comment.
2. **Bounded listings.** `EXPLAIN QUERY PLAN` for every listing over `campaigns` and
   `private_sheets` (directory, roster, requests, sheet list `sheets.rs:197`, Master
   workspace, home blocks); split parameterised filters into indexed variants where the plan
   is a scan. A test asserts each query's plan (per query, not a global string: `SCAN mine`
   and `json_each` are legitimate).
   - **Edited sheets.** A side table `private_sheet_edits(sheet_id PRIMARY KEY REFERENCES
     private_sheets, campaign_id, is_npc, edited_at)` with index `(campaign_id, edited_at,
     sheet_id)`, kept by an `AFTER INSERT ON private_sheet_history` trigger (upsert) in the
     same transaction as every revision, refusing direct updates and deletes; no change to
     `private_sheets` or its triggers. `EDITED_SHEETS` reads, per mastered campaign, a
     correlated `ORDER BY edited_at DESC, sheet_id DESC LIMIT 4` through it (the fourth row
     replaces `total` as "has more", `home.rs:561`). Rewrite the plan test in
     `home_sheets_tests.rs:644`.
   - **Requests to answer.** A partial index `campaign_requests(campaign_id, account_id)
     WHERE state='pending'` for `requests_to_answer` (`home.rs:645-654`) and the roster's
     request listing (`domain.rs:116`); resolved requests are never deleted.
3. **Members per campaign.** Remove the cap. Measure on a release build, warm and cold
   cache, a scratch database seeded with the triggers dropped (never through production code
   with triggers removed): 1,024 members × 32 sheets of 4 KiB in one campaign plus 32 sheets
   near 1 MiB, and an account running 1,024 campaigns. Pages: home, Master workspace first
   page (`master.rs:120`), sheet list, roster and requests, one departure. Budget: each under
   100 ms (departure: step 4). If a page misses it, the cap stays at the largest measured size
   that meets it, recorded as a safety bound. Numbers in `results.md`.
4. **Departure freeze.** One constant for the per-custodian bound, used by `sheets.rs`, the
   departure path (`domain.rs` `LIMIT 33` and `> 32`), and checked against the trigger value
   by a test. Re-measure the release-mode 32-sheet departure (`tools/campaign_profile.py`);
   keep 32 unless 64 leaves at least 40% margin under 5 s. Record the numbers in `results.md`.
5. **Migration 043.** `DROP TRIGGER` and `CREATE TRIGGER` (the 038 pattern; the tables cannot
   be rebuilt) for `campaigns_insert` (012; its auth SELECT verbatim), `private_sheets_insert`
   (038; three SELECTs, only the counts change) and the two membership triggers;
   `private_sheets_npc_insert` (039) and `private_sheets_update` (012) untouched. Creates
   `private_sheet_edits`, its index and triggers, backfilled by `INSERT … SELECT` from the live
   revision's history row through `private_sheet_history_time` (040; snapshots never read),
   and the pending-requests index. `SCHEMA_VERSION` and `MIGRATIONS` in `store.rs`; the
   statements are `IF NOT EXISTS`/drop-then-create so a rewound database re-applies cleanly
   (`migrate()`, `store.rs:188-207`). Upgrade test as `store_master_tests.rs:59` (apply
   `MIGRATIONS[..42]`, then open): the side table matches history, and the kept checks still
   refuse by SQL directly.
6. **No per-account ceiling (owner, 2026-12-01).** Accounts exist only by Owner invitation
   (AUTH-1); one invitee could create campaigns × 32 sheets × 1 MiB, a marginal addition to the
   already unbounded history, and the Owner can disable the account. Record it in
   `decisions.md` with RR-8.
7. **Rust checks and tests.** Drop the removed counts (`domain.rs:140-143`, `sheets.rs:463-465`: their `count(*)` scans go).
   Rewrite `distinct_64_reservations_and_global_private_sheet_cap_are_enforced`
   (`tests.rs:2289`) to show the removed caps admit (sheet 2,049; requester 65) and the kept bounds refuse; creation past 32 campaigns per creator succeeds.
8. **Docs.** `campaigns.md` Limits (removed rows; kept bounds labelled as safety with their
   reason; "migration 012" corrected), `catalogues.md` (headroom of the 6,144 bound),
   `auth-and-sessions.md:88-92` (home bounds), `results.md` (step 4), remove RR-L2 from
   `limitations.md`, delete this plan.

## Out of scope

History retention (unbounded by design), body and request-time limits, definition-side bounds.
