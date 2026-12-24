#!/usr/bin/env bash
# AC-10: время восстановления после смерти воркера. Судит серию AC-7: ac-10.sh [ОТЧЁТ], без аргумента — последнюю.
# shellcheck source=e2e/lib.sh
. "$(dirname "$0")/lib.sh"
report=${1:-$(series_last)}
judge_report AC-10 "$report"
