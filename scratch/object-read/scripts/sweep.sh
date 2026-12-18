#!/usr/bin/env bash
# Every query on MergeTree, the 10 s layout and the hour layout. Needs T_END, the store env,
# CH_URL, CONTAINER, MANIFEST, OUT.
set -u
D="$(dirname "$0")"
for q in ${QUERIES:-q1 q1rows q3 q5 q2 q4}; do
  python3 "$D/probe.py" ch_mt $q --out "$OUT"
  python3 "$D/run_new.py" df_10s $q --container "$CONTAINER" --manifest "$MANIFEST" --out "$OUT"
  python3 "$D/run_new.py" df_hour $q --container "$CONTAINER" --manifest "$MANIFEST" --out "$OUT"
  if [ "$q" = q2 ]; then
    TRACE_SKIP_OPEN=1 python3 "$D/run_new.py" df_hour $q --container "$CONTAINER" --manifest "$MANIFEST" --out "$OUT" --label df_hour_index_only
  fi
done
echo SWEEP DONE
