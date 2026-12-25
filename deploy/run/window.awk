# Окно по попыткам клиента: строки «начало_мс ответ_мс что», по возрастанию начала. from — сбой или запуск, to — когда агент
# ответил, limit — дольше этого клиент молчать между попытками не должен, norst=1 — RST шёл и без машины и не в счёт.
BEGIN { prev = from; split("rst synack empty data cut", order, " ")
    name["rst"] = "RST"; name["synack"] = "SYN-ACK без ответа"; name["empty"] = "пустая база"
    name["data"] = "ответ с данными"; name["cut"] = "соединение закрыто без ответа" }
$1 >= from && $1 <= to { if ($1 - prev > gap) gap = $1 - prev; prev = $1; tries++ }
$2 < from { next }
$3 == "silent" || $3 == "error" || (norst && $3 == "rst") { if ($1 > quiet) quiet = $1; next }
{ n[$3]++; total++; if (!first || $2 < first) first = $2; if ($2 > last) last = $2; if ($1 > loud) loud = $1 }
END {
    if (to - prev > gap) gap = to - prev
    for (i = 1; i <= 5; i++) if (n[order[i]]) seen = seen (seen ? ", " : "; ") name[order[i]] ": " n[order[i]]
    if (!tries || gap > limit) printf "не измерено: клиент не пробовал %d мс подряд%s\n", gap, seen
    else if (!total) printf "окна не видно: ни одного ответа, попыток %d, между ними не больше %d мс\n", tries, gap
    else if (quiet <= loud) printf "не кончилось: отвечала и последняя проба%s\n", seen
    else if (total == 1) printf "один ответ, окно короче %d мс%s\n", 2 * gap, seen
    else printf "%d мс%s\n", last - first, seen
}
