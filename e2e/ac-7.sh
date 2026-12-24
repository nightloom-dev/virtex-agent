#!/usr/bin/env bash
# AC-7: 50 отказов трёх видов без потери подтверждённых записей, рядом — та же нагрузка без Lazarus.
# shellcheck source=e2e/lib.sh
. "$(dirname "$0")/lib.sh"
: "${AC7_FAILURES:=50}" "${AC7_EACH:=10}"

before=$(series_last) code=0
"$ROOT/deploy/run/bench.sh" --failures "$AC7_FAILURES" || code=1 # раунд не удался — законченные всё равно судим
report=$(series_last)
[[ $report != "$before" ]] || die "bench.sh не оставил отчёта"
judge_report AC-7 "$report" "${report%.json}-control.json" --failures "$AC7_FAILURES" --each "$AC7_EACH" || code=1
exit "$code"
