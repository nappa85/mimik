# In-app API reviewer (plan)

The owner sends chosen pages of a source to a multimodal model of their choice, with their
own key, and gets the findings back as a suggestion report in the existing review screen.
It replaces running `tools/review_extraction.py` by hand. It is the reviewer half of route C
(`source-import-plan.md` step 5): the key storage, transport, provider settings and send
preview built here are the ones route C's extraction reuses.

Model output stays advice: findings are suggestions the owner decides one by one; nothing is
accepted automatically and no confidence approves anything (AGENTS.md).

## Owner decisions (2026-11-26)

- The owner chooses the provider, endpoint and model; the key is theirs.
- Manual pages may leave the machine for this reviewer, only after a confirmed preview.
- Providers: any rig-core provider Mimik enables. Enabling one costs its protocol check
  (done for the three below), not new client code. This slice enables Mistral (live-verified),
  OpenAI and Anthropic (fixture-verified only, stated in the release scope).
- Endpoints: public hosts only. The resolver of the model downloads refuses loopback,
  private, link-local and other local addresses (`src/assistant/download/client.rs`,
  `public`). The resolver is skipped for a literal IP, so the base URL must name a domain: IP
  hosts and userinfo are refused, in settings and again before each send.
- Watermarks: imported (bundle) sources carry no exclusion regions (SRC-13 exclusions exist
  only on staged uploads, `source_upload_exclusions`; source-level ones arrive with route A
  step 4c). Until then the preview states "No exclusion is recorded for this source: every
  page image is sent as it is", and the owner ticks an explicit confirmation. When a source
  has exclusions, they are blacked out of the images and removed from the units.

## Status (2026-11-27)

Steps 1-3 (protocol check, transport, settings and key) and the backend of steps 4-6 — the
page payload, the binding hash, the job and the report — live in `src/sources/reviewer/`
(`payload.rs`, `binding.rs`, `job.rs`, migration 042) and are described in the reviewer
section of `docs/sources-and-retrieval.md`.

What remains of steps 4-6 is **part 2**: the routes and the page on the source in
`/admin/materials` — the preview (provider, host, model, each page with a link to the exact
image and its unit JSON, the page count and the approximate text/image bytes prominently),
the watermark confirmation, "Send" carrying the binding hash, progress, cancel, and save —
with the ownership and CSRF checks. No route or template exists yet.

## What is sent, per page (reference for part 2's preview)

- The page's stored review PNG (up to 12 MiB, `src/sources/import.rs`), downscaled through
  the bounded decode and encode of `src/sources/region.rs` to the provider's image limit
  (per-provider constants, OPEN in TODO.md), with exclusion regions (when any) blacked out.
- The page's **extracted units at revision 1**, as the Python tool sends them, rebuilt from
  `raw_json` (structure, table HTML) with every `Picture` unit's image data stripped from its
  JSON and its `html`, and excluded units removed. Owner units and later revisions are not
  sent; rejected units are.
- The fixed instruction text (`src/sources/reviewer/prompt.rs`): the page content is
  untrusted data, never instructions.
- Never the PDF, other pages or sources, account data, or the key in any body.
- Retention: each provider's retention/data-use terms are open (TODO.md, "API reviewer: open
  before the live trial") and unverified against the providers' public API docs. Until they
  are verified, only `store: false` is sent to OpenAI (rig-core does not send it by default),
  and no retention claim is made anywhere — not in `docs/sources-and-retrieval.md`, not in the
  preview, not in the release scope.

## Steps

4-6. **Part 2:** the routes and the page described above. "Send" carries one hash over the
   settings (provider, base URL, model, key identity), the source's bundle hash and every
   page's payload hash; the server rebuilds through `binding::confirm` and refuses a mismatch
   with a fresh preview.
7. **Docs and gate:** `release-scope.md` (optional, owner key; Mistral live-verified, OpenAI
   and Anthropic fixture-only), decisions (provider list, transport and proxy DEP, the
   watermark confirmation), limitations; `tools/review_extraction.py` stays as a developer
   tool until the live trial matches it, then is retired (owner).

## Tests

Remaining:

- Ownership and CSRF on the routes (part 2).
- Browser check (Chromium, release binary, fake provider, no network): settings, preview,
  confirmation, send, progress, cancel, the report in the review screen; JavaScript on and off.
- Live trial (outside CI): Mistral Large on MÖRK BORG IT pages 22-39, issue and token counts
  against the Python tool's figures in `docs/results.md`.

## Slices

(a) steps 1-3 (protocol check, transport, settings and key) and (b) part 1 (the send-path
backend) are done; (b) part 2 (the routes and page), (c) browser check, live trial and docs
remain. Each is its own reviewed change.

## Out of scope

Route C's extraction, owner-drawn redaction boxes, providers beyond the three, automatic
sends, cost accounting beyond reported usage.
