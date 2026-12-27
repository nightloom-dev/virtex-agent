#!/bin/sh
# Подставной ssh: отвечает на вопросы скриптов вместо узла стенда (test-stand.sh).
[ "$1" != -G ] || exit 0
for last; do :; done
case $last in
    *'uname -n'*) echo stand-node ;;
    *installed-server-version-control*) echo 0.1.18 ;;
    *'echo "kernel'*) echo "kernel 6.17.0" ;;
    *SSH_CONNECTION*) echo "${STUB_FROM-198.51.100.7}" ;;
    # Шапка — строка из программы virtax-control, строки слоёв ненастоящие: скрипт их только считает. Два слоя своих и
    # по одному от точки.
    *'virtax-control '*) printf 'LAYER\tIS\tWHOLE\tSEGMENTS\nодин\nдва\n' && seq "$(held)" ;;
    *'date +%s'*) # часы воркера уходят от остальных на STUB_SKEW секунд, а дорога туда и обратно стоит 30 мс
        [ -z "${STUB_NO_DATE:-}" ] || { echo "Connection timed out" >&2; exit 255; }
        now=$(cat "$STUB/clock")
        : >"$STUB/window" # спрашивают перед удалением точек: test-vx.sh
        awk -v now="$now" -v skew="${STUB_SKEW:-0}" 'BEGIN { printf "%.3f\n", now / 1000 + skew }'
        echo $((now + 30)) >"$STUB/clock" ;;
    *journalctl* | */run/virtax/vmm/*)
        [ -z "${STUB_NO_JOURNAL:-}" ] || { echo "sudo: a password is required" >&2; exit 1; }
        case $last in
            *'state is taken'*) # снимки чужой машины в сводку попасть не должны; STUB_MUTE — журнал без снимков
                machine=$(basename "$(ls -d "$STUB"/live/mch_*)")
                mkdir -p "$STUB/vmm"
                if [ -n "${STUB_MUTE:-}" ]; then : ; else cat "$STUB_DATA/vmm-captures.out"; fi >"$STUB/vmm/1.log"
                sed "s/mch_f493ae81f9409079c214/$machine/" "$STUB/vmm/1.log" >"$STUB/vmm/2.log"
                sh -c "$(printf '%s' "$last" | sed "s#^sudo -n ##; s#/run/virtax/vmm/#$STUB/vmm/#")" ;;
            *) # STUB_NO_JOURNAL_AT — не прочитан только этот по счёту запрос журнала
                n=$(($(cat "$STUB/n-journal" 2>/dev/null || echo 0) + 1))
                echo $n >"$STUB/n-journal"
                [ "$n" != "${STUB_NO_JOURNAL_AT:-}" ] || { echo "Connection timed out" >&2; exit 255; }
                awk -v since="${last##*--since @}" -v skew="${STUB_SKEW:-0}" \
                '$1 / 1000 + skew >= since { sub(/^[^ ]* /, ""); print }' "$STUB/worker-log" ;;
        esac ;;
esac
