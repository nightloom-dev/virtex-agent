# shellcheck shell=bash
# Общее для ac-7.sh, ac-8.sh и ac-10.sh: все трое судят отчёт одной серии, отказы устраивает `just bench`.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/../deploy/run/lib.sh"

# series_last — отчёт последней серии, пусто — её ещё не было. Имена в results/ начинаются со времени; контрольный
# прогон лежит рядом: …-bench-control.json.
series_last() {
    local all=("$ROOT"/results/*-bench.json)
    [[ ! -e ${all[-1]} ]] || echo "${all[-1]}"
}

# judge AC-<n> ОТЧЁТ [АРГУМЕНТЫ series.py…] — вердикт на экран и в конец отчёта, рядом с его числами; код — от вердикта.
judge() {
    local what=$1 report=$2 out code=0
    [[ -n $report ]] || die "в results/ нет отчёта серии: сначала just bench"
    out=$(python3 "$ROOT/e2e/series.py" "$what" "$report" "${@:3}") || code=$?
    printf '\n## %s\n\n%s\n' "$what" "${out//$'\n'/$'\n\n'}" | tee -a "${report%.json}.md"
    return "$code"
}
