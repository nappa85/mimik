# Capacity limits: from product caps to safety bounds (RR-L2)

Remaining steps only. Decision in force: RR-8 (limits are safety-only: generous technical
bounds against runaway memory, disk or time; no product caps).

## Current caps and what each protects

| Cap | Where | Protects today | Plan |
| --- | --- | --- | --- |
| 128 campaigns per instance | `domain.rs:143`, trigger `campaigns_insert` (012) | home events: one query per mastered campaign, `LIMIT 129` (`home.rs:724-744`) | remove after step 1 |
| 32 campaigns per creator | same | as above | per-account safety ceiling (step 6) |
| 2,048 private sheets per instance | `sheets.rs:465`, trigger `private_sheets_insert` (038) | home `EDITED_SHEETS` windows over every sheet of the mastered campaigns (`home.rs:487-500`); sheet list query plan (`sheets.rs:197`) | remove after steps 1-2 |
| 64 members plus requesters per campaign | triggers `campaign_members_insert`, `campaign_requests_insert` (012) | sheets per campaign (about 64 × 32); `requests_to_answer` (`home.rs:645-653`) | step 3 |
| 32 retained sheets per custodian per campaign | `sheets.rs:465`, trigger `private_sheets_insert`, departure `domain.rs:229-230, 258-259` | the departure freeze inside one 5 s request (`results.md`, 2026-10-13: about 3 s) | keep; one shared constant (step 4) |
| 6,144 catalogue entries / unit references | `catalogues/decode.rs:25`, `admission.rs:27` | the typo pass has no comparison cap (CAT-10, 20 ms deadline) | keep; document its measured headroom |

Paged is not bounded: each listing's query plan must use an index for its filter, not a
primary-key range scan filtered afterwards.

## Steps

1. **Home events.** Rewrite `player_events` (`home.rs:724-744`) as a fixed number of queries
   (join through `campaign_members`, global order and limit over
   `campaign_events(campaign_id, occurred_at)`). Regression test: a Master of more than 129
   campaigns sees an event of the newest one (fails before). Fix the `home.rs:724` comment.
2. **Bounded listings.** `EXPLAIN QUERY PLAN` for every listing over `campaigns` and
   `private_sheets` (directory, roster, requests, sheet list `sheets.rs:197`, Master
   workspace, home blocks). Split parameterised filters into indexed variants where the plan
   is a scan; rewrite `EDITED_SHEETS` so it does not window over every sheet. A test asserts
   the chosen plans (no `SCAN private_sheets` / `SCAN campaigns`).
3. **Members per campaign.** With steps 1-2 done, the cost per campaign is the sheets of one
   campaign in `EDITED_SHEETS`/Master pages and the pending requests in `requests_to_answer`.
   Measure the home page and the Master workspace at 1,024 members × 32 sheets (seeded by SQL);
   remove the cap if within budget (home render under 100 ms), else set the measured bound.
4. **Departure freeze.** One constant for the per-custodian bound, used by `sheets.rs`, the
   departure path (`domain.rs` `LIMIT 33` and `> 32`), and checked against the trigger value
   by a test. Re-measure the release-mode 32-sheet departure (`tools/campaign_profile.py`);
   keep 32 unless 64 leaves at least 40% margin under 5 s. Record the numbers in `results.md`.
5. **Migration 043.** `DROP TRIGGER` and `CREATE TRIGGER` (the 038 pattern; the tables cannot
   be rebuilt) for `campaigns_insert` (012; its auth SELECT verbatim) and
   `private_sheets_insert` (038; three SELECTs, only the counts change), and the two
   membership triggers if step 3 removes their cap; `private_sheets_npc_insert` (039)
   untouched. `SCHEMA_VERSION` and `MIGRATIONS` in `store.rs`, idempotent under the rewound
   database handling of `migrate()`. Upgrade test as `store_master_tests.rs:59` (apply
   `MIGRATIONS[..42]`, then open); kept checks still refuse by SQL directly.
6. **Per-account ceiling.** Accounts exist only by Owner invitation (AUTH-1); without the
   per-creator cap one invitee could create campaigns × 32 sheets × 1 MiB. History is already
   unbounded, so the added exposure is marginal, and the Owner can disable an account. Proposal:
   a safety ceiling of 1,024 campaigns per creator (far above a real group), owner to confirm.
7. **Rust checks and tests.** Drop the removed counts from `domain.rs` and `sheets.rs`.
   Rewrite `distinct_64_reservations_and_global_private_sheet_cap_are_enforced`
   (`tests.rs:2289`) to show the removed caps admit (sheet 2,049; requester 65 if step 3
   removes it) and the kept bounds refuse; creation past 32 campaigns per creator succeeds.
8. **Docs.** `campaigns.md` Limits (removed rows; kept bounds labelled as safety with their
   reason; "migration 012" corrected), `catalogues.md` (headroom of the 6,144 bound),
   `auth-and-sessions.md:88-92` (home bounds), `results.md` (step 4), remove RR-L2 from
   `limitations.md`, delete this plan.

## Out of scope

History retention (unbounded by design), body and request-time limits, definition-side bounds.
