#!/usr/bin/env bash
# AC-8: соединения с keepalive переживают смерть воркера. Судит серию AC-7: ac-8.sh [ОТЧЁТ], без аргумента — последнюю.
# shellcheck source=e2e/series.sh
. "$(dirname "$0")/series.sh"
report=${1:-$(series_last)}
judge AC-8 "$report"
