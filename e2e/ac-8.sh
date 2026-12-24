#!/usr/bin/env bash
# AC-8: соединения с keepalive переживают смерть воркера. Судит серию AC-7: ac-8.sh [ОТЧЁТ], без аргумента — последнюю.
# shellcheck source=e2e/lib.sh
. "$(dirname "$0")/lib.sh"
report=${1:-$(series_last)}
judge_report AC-8 "$report"
