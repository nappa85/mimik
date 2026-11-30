#!/usr/bin/env bash
# Field-reference experiment runner (prototype tier; decision rules: tools/fieldref*-prereg.md,
# experiment 6 on the fresh cases: tools/fieldref6-prereg.md).
# Granite 4.2 3B Q4_K_M on the CPU, two arms (base = v2-base, the prefix before ASSIST-52,
# compact = the shipped v2, which adds the compact-reply sentence), pass 1 only, 5 threads (ASSIST-41 here), over the 30 cases of
# tools/assist-eval/fieldref-cases.json. Unattended, never reads input.
#
# Experiment 2 (tools/fieldref2-prereg.md): ARMS="control refex novals ids" runs the four arms
# (control = shipped v2-compact, refex = v2-refex, novals = v2-novals, ids = v2-ids) in one run.
#
# Other models (experiment 3, GPU): MODEL=<registry key> DEVICE=gpu [N_CPU_MOE=n MEMORY=22g
# MIN_AVAIL_GB=n JUNCTION_STOP_C=85 THREADS=6 CPUS=0,1,2,3,4,5]; arms A and D are "control ids".
# Experiment 5 (tools/fieldref5-prereg.md): ARMS="A D53" (A = shipped v2-compact, D53 = v2-ids-53:
# ids, no context values, ASSIST-53 literal sentence); a 9B all on the GPU, then the 35B with N_CPU_MOE.
# The settings reach tools/run_assist_screen.sh through the environment.
#
# Usage: [ARMS="base compact"] tools/run_fieldref.sh [out-dir]   (default /media/data/mimik/fieldref/runs/<stamp>)
# Refuses on a weekday from 09:00 to 18:00 and when the host is busy; no request starts at
# or after the next weekday 09:00 (a request already running then finishes). Environment:
# LOAD_MAX (1.0: limit for the 1- and 5-minute load averages, recorded in run.log);
# OWNER_WINDOW_OVERRIDE=<today's date, YYYY-MM-DD> lifts the weekday refusal for that day only
# (an explicit owner exception, recorded in run.log).
set -euo pipefail
export TZ=:/etc/localtime
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-/media/data/mimik/fieldref/runs/$(date +%Y%m%d-%H%M)}
LOAD_MAX=${LOAD_MAX:-1.0}
ARMS=${ARMS:-base compact}
# CASES: the cases file under tools/ (default the dev cases; fresh-fr/ for experiment 6).
CASES=${CASES:-assist-eval/fieldref-cases.json}
MODEL=${MODEL:-granite42-3b}
THREADS=${THREADS:-5}
CPUS=${CPUS:-0,1,2,3,4}
now=$(date +%s)
day=$(date +%u); hour=$((10#$(date +%H)))
override=""
if [ "${OWNER_WINDOW_OVERRIDE:-}" = "$(date +%F)" ]; then override=" (owner window override $OWNER_WINDOW_OVERRIDE)"; fi
if [ -z "$override" ] && [ "$day" -le 5 ] && [ "$hour" -ge 9 ] && [ "$hour" -lt 18 ]; then
  echo "weekday 09:00-18:00: no heavy runs" >&2; exit 2
fi
# The next weekday 09:00 after now (today's, if now is a weekday before 09:00).
deadline=""
for offset in 0 1 2 3 4 5 6 7; do
  cand=$(date -d "$(date -d "+$offset day" +%F) 09:00" +%s)
  dow=$(date -d "@$cand" +%u)
  if [ "$dow" -le 5 ] && [ "$cand" -gt "$now" ]; then deadline=$cand; break; fi
done
[ -n "$deadline" ] || { echo "no deadline found" >&2; exit 2; }
read -r l1 l5 _ < /proc/loadavg
if ! awk -v a="$l1" -v b="$l5" -v m="$LOAD_MAX" 'BEGIN{exit !(a<=m && b<=m)}'; then
  echo "host not idle: load $l1 $l5 > $LOAD_MAX" >&2; exit 3
fi
if pgrep -x llama-server >/dev/null; then echo "a llama-server is running" >&2; exit 3; fi
[ ! -e "$OUT" ] || { echo "$OUT exists" >&2; exit 2; }
mkdir -p "$OUT"
echo "$(date '+%F %T') start: arms $ARMS, load $l1 $l5 (max $LOAD_MAX), threads $THREADS, cpus $CPUS, deadline $(date -d "@$deadline" '+%F %T')$override" | tee -a "$OUT/run.log"
invalid=0; failed=0
for arm in $ARMS; do
  case $arm in
    base) contract=v2-base ;;
    compact|control) contract=v2 ;;
    refex) contract=v2-refex ;;
    novals) contract=v2-novals ;;
    ids) contract=v2-ids ;;
    A|v2-compact) contract=v2-compact ;;
    D53|v2-ids-53) contract=v2-ids-53 ;;
    D53x|v2-ids-53x) contract=v2-ids-53x ;;
    *) echo "unknown arm $arm" >&2; exit 2 ;;
  esac
  CONTRACT=$contract PRIME=1 PASSES=1 STRESS=0 COLD=1 COLD_ONLY='' THREADS=$THREADS CPUS=$CPUS \
    CASES=$CASES MAX_TOKENS=${MAX_TOKENS:-352} NAME=fieldref DEADLINE_EPOCH=$deadline \
    "$ROOT/tools/run_assist_screen.sh" "$OUT/$arm" "$MODEL" </dev/null \
    || { echo "$(date '+%F %T') $arm: runner exit $?" | tee -a "$OUT/run.log"; failed=1; }
  if [ -s "$OUT/$arm/$MODEL/screen.jsonl" ]; then
    python3 -I "$ROOT/tools/assist_eval.py" summarize "$OUT/$arm/$MODEL/screen.jsonl" \
      > "$OUT/summary-$arm.json" || echo "$arm: summary failed" | tee -a "$OUT/run.log"
    python3 -I "$ROOT/tools/assist_eval.py" fieldref-summary --cases "$ROOT/tools/$CASES" "$OUT/$arm/$MODEL/screen.jsonl" \
      > "$OUT/fieldref-$arm.json" || { echo "$(date '+%F %T') $arm: INVALID run (not all 30 cases completed)" | tee -a "$OUT/run.log"; invalid=1; }
  else
    echo "$(date '+%F %T') $arm: INVALID run (no screen ledger)" | tee -a "$OUT/run.log"; invalid=1
  fi
  # An arm that failed or was incomplete ends the run: no next arm with the same model.
  if [ "$failed" = 1 ] || [ "$invalid" = 1 ]; then echo "$(date '+%F %T') stopping after $arm" | tee -a "$OUT/run.log"; break; fi
done
[ "$invalid" = 0 ] || { echo "$(date '+%F %T') INVALID: repeat the whole run" | tee -a "$OUT/run.log"; exit 1; }
echo "$(date '+%F %T') done; results: $OUT/fieldref-*.json" | tee -a "$OUT/run.log"
