#!/usr/bin/env bash
# AC-10: время восстановления после смерти воркера. Судит серию AC-7: ac-10.sh [ОТЧЁТ], без аргумента — последнюю.
# shellcheck source=e2e/series.sh
. "$(dirname "$0")/series.sh"
report=${1:-$(series_last)}
judge AC-10 "$report"
