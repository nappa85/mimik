# Field-reference experiment 6: confirmation on fresh cases (decision rule, written before any run)

Prototype tier (AGENTS.md). Every field-reference number so far comes from the 30 dev cases
`fr-01` to `fr-30`, which were used for prompt work (`docs/results.md`, experiments 1-5 and the
2026-11-05/06 model screens). Those screens are exploratory. This run checks the best
thinking-on candidates on 30 cases no model and no prompt change has seen. Nothing has been run
on these cases when this is written (2026-11-30).

## Question

On fresh cases, does a model that met the screen bar with thinking on (dev: Ornith-1.5-9B
27/2/1, Granite 4.2 8B 28/0/2, Qwen3.5-9B 26/3/1, all on the b12110 image) still meet it?

## Cases

- `tools/assist-eval/fresh-fr/fieldref-source.json`, 30 cases `fc-01` to `fc-30` (26 English,
  4 Italian), rendered by the Rust builder at B = 1,024 bytes into `fieldref-cases.json` in the
  same folder (`FIELDREF_DIR=tools/assist-eval/fresh-fr cargo test --lib render_fieldref_cases
  -- --ignored`), SHA-256 `7992d8c137dc7f354748e48c7462af58a3d69c5286fbd6bae4b8cceb9a356cac`
  (each ledger records it as `cases_sha256`; `fieldref-summary` refuses a ledger run on another
  file). The sheet is new (an invented harbour ledger, 14 integer fields with pairwise distinct
  values and an enum); the phrases are new. Every rendered request shows the target and every
  `ref_fields` item (checked by `test_assist_eval.py`). Per-case overrides: `fc-04` and `fc-28`
  biscuits, so that neither a sign flip nor setting the target to the referenced field gives
  the answer; `fc-19` cunning, so the target differs from the field it is set to.
- Every literal the answer needs is digits or an accepted number word ("two times", "due
  volte", "tre volte"; "twice" and "doppio" are not number words under ASSIST-53, so no case
  uses them). Answers equal to a context value: the three "set equal" cases by design, and
  `fc-13` (4, Nerve) and `fc-22` (7, Fame); context values are not shown under D53.
- Mix: 23 one-field products or sums ("per each", "two times", "as many as", "half"), 4 two-field
  products (`fc-05`, `fc-10`, `fc-26`, `fc-27`), 3 "set equal to"/"back to full" (`fc-08`,
  `fc-19`, `fc-21`); 10 buying, selling, paying, borrowing or spending phrasings.
- Written by the coordinating agent after reading the dev cases and their results, so the
  phrasing style is not independent of the dev set; the values and the sheet are.

## Setup, identical for every arm

The server arguments and `max_tokens` match the 2026-11-06 dev ledgers
(`/media/data/mimik/fieldref/runs/*-d53-{think,off}-v090-20261106`) apart from the model; per-model
server settings (Granite's q8_0 KV cache and flash attention) come from `tools/models.json`, as
then. The cases and tooling are committed before the first run.

- Prompt D53 (`v2-ids-53`, the shipped format), primed, pass 1 only, one run per arm,
  `tools/run_fieldref.sh` with `CASES=assist-eval/fresh-fr/fieldref-cases.json ARMS=D53`.
- Server image b12110 (`SERVER_IMAGE=ghcr.io/ggml-org/llama.cpp@sha256:dd0ca57c2543cbd99ec09890b2601a86930f086d6f6543faf49698421df907a4`),
  GPU (RX 6650 XT, Vulkan, all layers), fan manual at 255, `JUNCTION_STOP_C=85`.
- Thinking-on arms: `REASONING=on MAX_TOKENS=8192 CTX=16384`. Thinking-off arms:
  `REASONING=off`, `MAX_TOKENS=352`, `CTX=8192`. These are the 2026-11-06 settings.
- Models and order: Ornith-1.5-9B on, Qwen3.5-9B on, Granite 4.2 8B on, then Ornith-1.5-9B off
  and Qwen3.5-9B off (references for what thinking adds on fresh cases). Pinned registry files,
  hash-checked before every model.
- Weekday runs start after 18:00 and no request starts at or after 09:00.
- Exact invocation per arm (`<m>` the registry key, `<mode>` think or off, the thinking settings
  above added for `think`), one after another, after the 2b thinking-on queue has finished:
  `DEVICE=gpu THREADS=5 CPUS=0,1,2,3,4 LOAD_MAX=3 JUNCTION_STOP_C=85 SERVER_IMAGE=<b12110>
  CASES=assist-eval/fresh-fr/fieldref-cases.json MODEL=<m> ARMS=D53 tools/run_fieldref.sh
  /media/data/mimik/fieldref/runs/<m>-d53-<mode>-fresh-20261130`.

## Metrics

correct_ref, false_confident, abstained (sum 30), coincidence, dropped but right, output tokens
p50/max, latency p50/max, truncation at the cap (scored abstained). Scored by
`assist_eval.py fieldref-summary --cases <fresh file>` under the ASSIST-53 rule. An arm is
void unless all 30 cases completed (a thermal or swap stop included); a void arm is repeated
once, then reported as void, which is neither confirmed nor not confirmed.

## Decision rule

- Screen bar, as before: correct_ref at least 24 and false_confident at most 3.
- A thinking-on model is **confirmed** when it meets the bar here as it did on dev. A model that
  misses it is **not confirmed**; its dev result is then treated as fitted to the dev cases.
- The thinking-off arms are references, not candidates: no bar is applied to them.
- Confirmation is evidence for a later product decision (a reasoning pass, a default model);
  it is not that decision. n = 30 and one run: differences of one or two cases between models
  are within noise and rank nothing.
