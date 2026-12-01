# Capacity limits: from product caps to safety bounds (RR-L2)

Remaining steps only. Decision in force: RR-8 (limits are safety-only: generous technical
bounds against runaway memory, disk or time; no product caps).

## Current caps and what each protects

| Cap | Where | Protects today | Plan |
| --- | --- | --- | --- |
| 128 campaigns per instance | `domain.rs:143`, trigger `campaigns_insert` (012) | home events: one query per mastered campaign, `LIMIT 129` | removed (043); the home reads every mastered campaign |
| 32 campaigns per creator | same | as above | removed (043); no per-account ceiling (RR-8a) |
| 2,048 private sheets per instance | `sheets.rs:465`, trigger `private_sheets_insert` (038) | home `EDITED_SHEETS` windows over every sheet of the mastered campaigns; the sheet list's primary-key scan | removed (043); both now read through an index |
| 64 members plus requesters per campaign | triggers `campaign_members_insert`, `campaign_requests_insert` (012) | sheets per campaign (about 64 × 32); `requests_to_answer` (`home.rs:645-653`) | removed (043); measure in step 3 |
| 32 retained sheets per custodian per campaign | `sheets.rs:465`, trigger `private_sheets_insert`, departure `domain.rs:229-230, 258-259` | the departure freeze inside one 5 s request (`results.md`, 2026-10-13: about 3 s) | keep; one shared constant (step 4) |
| 6,144 catalogue entries / unit references | `catalogues/decode.rs:25`, `admission.rs:27` | the typo pass has no comparison cap (CAT-10, 20 ms deadline) | keep; document its measured headroom |

Paged is not bounded: each listing's query plan uses an index for its filter, not a
primary-key range scan filtered afterwards; plan tests in `home_sheets_tests.rs` hold the
edited sheets, the join requests and the three sheet-list variants to it. `requests_to_answer`
reads all of the account's memberships and sorts the pending requests of its campaigns before the
limit: measure it in step 3. Checked by `EXPLAIN QUERY PLAN` (2026-12-01), no test needed: the
directory pages every campaign by primary key with no filter; the roster's members use
`campaign_members_state_key`; the Master workspace uses `private_sheets_classes`
(`master.rs:120`); the home's campaigns and own sheets read only the account's memberships and
sheets (`campaign_members_account`, `private_sheets_custody`).

## Steps

3. **Members per campaign.** The cap is removed (043). Measure on a release build, warm and cold
   cache, a scratch database seeded with the triggers dropped (never through production code
   with triggers removed): 1,024 members × 32 sheets of 4 KiB in one campaign plus 32 sheets
   near 1 MiB, and an account running 1,024 campaigns. Pages: home, Master workspace first
   page (`master.rs:120`), sheet list, roster and requests, one departure. Budget: each under
   100 ms (departure: step 4). If a page misses it, a bound comes back at the largest measured
   size that meets it, recorded as a safety bound. Numbers in `results.md`.
4. **Departure freeze.** The bound is one constant (`RETAINED_PER_CUSTODIAN`, checked against
   the trigger by `capacity_bounds_are_safety_only`). Re-measure the release-mode 32-sheet
   departure (`tools/campaign_profile.py`); keep 32 unless 64 leaves at least 40% margin under
   5 s. Record the numbers in `results.md`.
8. **Docs.** `campaigns.md` Limits (removed rows; kept bounds labelled as safety with their
   reason; "migration 012" corrected), `catalogues.md` (headroom of the 6,144 bound),
   `auth-and-sessions.md:88-92` (home bounds), `results.md` (step 4), remove RR-L2 from
   `limitations.md`, delete this plan.

## Out of scope

History retention (unbounded by design), body and request-time limits, definition-side bounds.
