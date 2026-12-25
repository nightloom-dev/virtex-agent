#!/usr/bin/env bash
# Служба control-узла (deploy/lazarus-raft-watch.service). virtax-control 0.1.18 ждёт ответа Raft от воркера без срока:
# если воркер потерял питание после того, как подтвердил запрос, он вернётся alive, но машин не запустит. Соединение к
# порту 7402, где на последнюю посылку давно нет ответа, закрываем — virtax откроет новое. Простаивающее здоровое
# узнаём по порядку: ответ пришёл позже запроса. В одну миллисекунду порядка не видно, такое закрываем тоже. Порт 7403
# не трогаем: по нему идут exec и консоль.
set -euo pipefail
quiet_ms=20000

while sleep 2; do
    # ss -i пишет сведения о соединении второй строкой; нулевые lastsnd и lastrcv не пишет вовсе.
    ss -Htin state established 'dport = :7402' | paste - - | awk -v quiet="$quiet_ms" '{
        sent = got = 0
        for (i = 5; i <= NF; i++) {
            if ($i ~ /^lastsnd:/) sent = substr($i, 9) + 0
            if ($i ~ /^lastrcv:/) got = substr($i, 9) + 0
        }
        if (sent > quiet && got >= sent) print $3, $4, got
    }' | while read -r own peer age; do
        echo "соединение Raft $own → $peer молчит $age мс, закрываю"
        # Коду и stderr ss -K верить нельзя: закрыв соединение, он пишет «RTNETLINK answers: Invalid argument», а на
        # ядре без INET_DIAG_DESTROY молчит. Смотрим, осталось ли оно.
        ss -K src "$own" dst "$peer" >/dev/null 2>&1 || true
        left=$(ss -Htn state established src "$own" dst "$peer")
        [[ -z $left ]] ||
            echo "ошибка: соединение $own → $peer не закрылось (нет CAP_NET_ADMIN или INET_DIAG_DESTROY в ядре?)" >&2
    done
done
