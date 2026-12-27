#!/usr/bin/env bash
# Прогон deploy/run/exp-1.sh и machine.sh с подставными vx и ssh — это не virtax. Ответы vx и строки журналов воркера —
# из testdata/vx (дословные), меняются только id. Часы подставные: date и sleep из папки заглушек, поэтому доля защиты
# известна заранее.
# shellcheck source=deploy/test-stand.sh
. "$(dirname "$0")/test-stand.sh"

cat >"$copy/stub/date" <<'STUB_DATE'
#!/bin/sh
[ "$*" = +%s%3N ] && exec cat "$STUB/clock"
exec /bin/date "$@"
STUB_DATE
cat >"$copy/stub/sleep" <<'STUB_SLEEP'
#!/bin/sh
awk -v s="$1" -v t="$(cat "$STUB/clock")" 'BEGIN { printf "%.0f\n", t + s * 1000 }' >"$STUB/clock"
STUB_SLEEP
# Сторож пауз в заглушке не работает, а отдаёт вывод настоящего; что запускали — в файле. Сам он не кончается, поэтому
# ждёт следующего вызова vx; не дождался — тот, кто его запустил, стоит и ждёт его.
cat >"$copy/stub/nohup" <<'STUB_NOHUP'
#!/bin/sh
printf '%s\n' "$@" >"$STUB/nohup"
cat "$STUB_DATA/guest-gaps.out"
calls=$(wc -l <"$STUB/log")
for _ in $(seq 100); do
    [ "$(wc -l <"$STUB/log")" = "$calls" ] || exit 0
    /bin/sleep 0.1
done
echo "держит вызов" >>"$STUB/nohup"
STUB_NOHUP
printf '#!/bin/sh\n' >"$copy/stub/chrt"
chmod +x "$copy/stub/"*

small=(EXP1_MEMORY=256M EXP1_CHAIN_LIMIT=8 EXP1_GENERATIONS=2 EXP1_EPOCHS=3 EXP1_FULL_EVERY=2 EXP1_OBSERVE=2
    EXP1_CONCURRENT=2 EXP1_MERGE_WAIT=1)

# Известные данные. Точка готова 200 мс, удаление 100 мс, выдержка 1 с, эпоха по плану 250 мс. Окно с базовой: 100 +
# 1000 + 200 = 1300, полное: 200 + 1000 + 200 = 1400. Эпох вне окон 4, это 1000 мс из 3700: защищено 27,0 %. Место
# удалённого диска и удалённых точек возвращается в пул не сразу. Часы воркера спешат на час: строки его журнала всё
# равно считаны верно.
run deploy/run/exp-1.sh "${small[@]}" STUB_RETURN_LAG=3 STUB_DRAIN=1000 STUB_SKEW=3600
((code == 0)) || fail "подставной прогон не прошёл"
has "Отказа нет: 8 снимков"
# Слияние — через 100 мс после удаления, раньше снимка: от начала окна это 130 с дорогой до воркера. В полном окне
# удалений два, и слоёв слито вдвое больше.
has "| 1 | с-базовой | 100 | 1000 | 200 | 1300 | 13 | 130 |"
has "| 2 | полная | 200 | 1000 | 200 | 1400 | 26 | 130 |"
has "Выдержка 1 с: слияние через 130…130 мс, раньше снимка в 2 окнах из 2."
# Снимки отвечают одинаково долго: эпоха с цепочкой не дорожает.
has "медианы поколений 1 и 2: вызов 0 и 0 мс, до готовности 200 и 200 мс. Прибавка на 100 слоёв диска: вызов 0 мс, \
до готовности 0 мс."
has "Под защитой 1000 мс (4 эпох), в окнах 2700 мс. **Доля защищённого времени: не меньше 27.0%**"
has "полных компактификаций: 1."
has "| 8 | 0 | 200 | ready | 536870912 | 68719476736 | 10 |"
# Точки удалены за 800 мс: сперва их место и слои ещё держатся, через две секунды — уже нет.
has "| 0 | 536870912 | 68719476736 | 10 | 692076544 | 40960 | 1624862720 | 67377299456 | running | - |"
has "| 2 | 0 | 68719476736 | 2 | 692076544 | 40960 | 1624862720 | 67377299456 | running | - |"
has "Следующий Capture: ready, до готовности 200 мс."
has "| 1 | pending 0 мс | ready | 200 |"
has "| 2 | pending 0 мс | ready | 400 |"
# Отказа не было, поэтому это не «нет», как бы мала ни вышла доля.
has "- 256M, выдержка 1 с: не доказано — параметры не по плану: EXP1_GENERATIONS EXP1_EPOCHS EXP1_FULL_EVERY; доля не \
меньше 27.0%, а нужно 90%"
has "- 256M: не доказано"
has "**Закреплено на worker-0 за 2000 мс**"
# Сводка: снимок в событиях один, поэтому из остановок машины взята одна, самая долгая. В журнале VMM снимков этой машины
# пять, и столько же чужих.
has "| пауза: машина стояла; всего остановок от 3 мс — 10 | 1 | 1535.7 | 1535.7 | 1535.7 |"
has "| из неё VMM снимал состояние | 5 | 17.8 | 25.6 | 25.6 |"
has "| от снимка до готовности: события кластера | 1 | 9277.2 | 9277.2 | 9277.2 |"
# Сторож дошёл до машины целым и впереди всех процессов.
[[ $(<"$copy/state/nohup") == "chrt"$'\n'"-f"$'\n'"1"$'\n'"perl"$'\n'"-e"$'\n'"$(<"$copy/deploy/run/gaps.pl")"$'\n'"1" ]] ||
    fail "сторож пауз запущен не так: $(<"$copy/state/nohup")"
has "result: success"
has "removed everything labelled"
[[ $report != *прерван* ]] || fail "законченный прогон назван прерванным"
all_removed
# Сколько точек было перед каждым снимком: цепочка, следующий после удаления, два сразу, Pin, а на второй машине база,
# эпохи и окна. Перед каждым опытом точек нет, а в окне остаётся одна базовая или ни одной.
points_before() {
    local before
    before=$(paste -sd' ' "$copy/state/points-before")
    [[ $before == "0 1 2 3 4 5 6 7 0 0 1 0 0 1 2 1 1 2 0" ]] || fail "живых точек перед снимками: $before"
}
points_before
# В журнале воркера после удаления точек цепочки — все восемь слияний и один снимок, следующий: режем его по часам
# воркера, а не по своим, и снимки самой цепочки сюда не попадают.
cut_by_worker() {
    local block
    block=${report#*$'Журнал воркера после удаления:\n```\n'}
    block=${block%%$'\n```'*}
    [[ $(grep -c 'merged into one' <<<"$block") == 8 && $(grep -c order=Freeze <<<"$block") == 1 ]] ||
        fail "журнал после удаления обрезан не так: $block"
}
cut_by_worker
# Диск машины убирается сразу после серии, а не в конце прогона.
calls=$(<"$copy/state/log")
[[ $calls == *"machine remove mch_"*"disk remove dsk_"*"machine create dsk_"*"machine remove mch_"*"network list"* ]] ||
    fail "машины серий убраны не так: $calls"

# Точка готова дольше плана: по событиям кластера 100 мс на чётных снимках и 400 на нечётных, а машина оператора видит
# 500, и ещё 40 идёт сам заказ. Эпохи — снимки 14, 15, 17 и 18, это 250 + 400 + 400 + 250 = 1300 мс; окна 1640 и 1740.
# Часы воркера отстают.
run deploy/run/exp-1.sh "${small[@]}" "STUB_READY=100 400" STUB_ORDER=40 STUB_WAIT=500 STUB_SKEW=-3600
((code == 0)) || fail "прогон с медленными точками не прошёл"
has "Под защитой 1300 мс (4 эпох), в окнах 3380 мс. **Доля защищённого времени: не меньше 27.7%**"
has "| 1 | с-базовой | 100 | 1000 | 540 | 1640 | 13 | 130 |"
has "| 2 | полная | 200 | 1000 | 540 | 1740 | 26 | 130 |"
# Два заказа сразу: первый начат в 0, второй в 40, а ждут их по очереди, с 80-й миллисекунды.
has "| 1 | pending 40 мс | ready | 580 |"
has "| 2 | pending 40 мс | ready | 1040 |"
cut_by_worker
all_removed

# Слияние позже снимка новой базовой точки: снимок в 1130 мс от начала окна, слияние в 1180 — точка держит старые слои.
run deploy/run/exp-1.sh "${small[@]}" STUB_MERGE=1150
has "| 1 | с-базовой | 100 | 1000 | 200 | 1300 | 13 | 1180, после снимка |"
has "Выдержка 1 с: слияние через 1180…1180 мс, раньше снимка в 0 окнах из 2."
# Окна сливают не одновременно: к первому сделано 15 снимков, ко второму 18, и на каждый слияние позже на 10 мс.
run deploy/run/exp-1.sh "${small[@]}" STUB_MERGE_GROW=10
has "Выдержка 1 с: слияние через 280…310 мс, раньше снимка в 2 окнах из 2."
# Журнал не прочитан только за первое окно (третий запрос: два — у цепочки): о нём сказано, а счёт — по прочитанному.
run deploy/run/exp-1.sh "${small[@]}" STUB_NO_JOURNAL_AT=3
has "| 1 | с-базовой | 100 | 1000 | 200 | 1300 | ? | ? |"
has "| 2 | полная | 200 | 1000 | 200 | 1400 | 26 | 130 |"
has "Выдержка 1 с: слияние через 130…130 мс, раньше снимка в 1 окнах из 1; журнал не прочитан ещё в 1."
# Слияния нет: ноль, а не «?».
run deploy/run/exp-1.sh "${small[@]}" STUB_MERGE=none
has "| 2 | полная | 200 | 1000 | 200 | 1400 | 0 | - |"
has "Выдержка 1 с: слияние не видно, раньше снимка в 0 окнах из 2."
# Чужая машина на том же воркере: её слияние не наше, и снимок её диска не наш.
run deploy/run/exp-1.sh "${small[@]}" STUB_NEIGHBOUR=1
has "| 1 | с-базовой | 100 | 1000 | 200 | 1300 | 13 | 130 |"
has "раньше снимка в 2 окнах из 2."
run deploy/run/exp-1.sh "${small[@]}" STUB_NEIGHBOUR=1 STUB_MERGE=none
has "| 1 | с-базовой | 100 | 1000 | 200 | 1300 | 0 | - |"
# Строки о снимке не нашлось: «раньше снимка» сказать не из чего.
run deploy/run/exp-1.sh "${small[@]}" STUB_NO_FREEZE=1
has "| 1 | с-базовой | 100 | 1000 | 200 | 1300 | 13 | 130, снимка не видно |"
has "раньше снимка в 0 окнах из 2."
# Каждый снимок на 1 мс дольше отвечает и ещё на 1 мс дольше готовится; между поколениями 3 слоя диска.
run deploy/run/exp-1.sh "${small[@]}" STUB_GROW=1
has "медианы поколений 1 и 2: вызов 14 и 17 мс, до готовности 228 и 234 мс. Прибавка на 100 слоёв диска: вызов 100 мс, \
до готовности 200 мс."
# Поколений три: сравниваются первое и третье, без эпох второго, а между ними 6 слоёв диска.
run deploy/run/exp-1.sh "${small[@]}" STUB_GROW=1 EXP1_GENERATIONS=3
has "медианы поколений 1 и 3: вызов 14 и 20 мс, до готовности 228 и 240 мс. Прибавка на 100 слоёв диска: вызов 100 мс, \
до готовности 200 мс."

# Незакрытое окно входит в долю. Отказ внутри окна: 9 снимков цепочки, 2 разом, Pin, база, 2 эпохи — окно 16-е.
# До него 500 мс эпох, окно 100 + 1000 + срок 1 с (по подставным часам 0) = 1100 мс из 1600. Второй объём памяти идёт
# своим чередом, и у него не готова уже первая базовая точка, 29-я. Второй из двух снимков сразу отклонён.
run deploy/run/exp-1.sh "${small[@]}" "EXP1_MEMORY=256M 1G" "STUB_STUCK_AT=16 29" STUB_REFUSE_AT=11 EXP1_READY_TIMEOUT=1
((code == 0)) || fail "отказ внутри окна прервал прогон"
has "| 1 | pending 0 мс | ready | 200 |"
has "| 2 | refused 0 мс: error: the machine cannot do this in the phase it is in   phase: stopped | - | - |"
has "**Отказ**: поколение 1, ВНУТРИ окна (с-базовой)"
has "| 1 | с-базовой | 100 | 1000 | не закрылось | 1100 | 13 | 130 |"
has "в окнах 1100 мс. **Доля защищённого времени: не меньше 31.2%**"
has "- 256M, выдержка 1 с: нет — поколение 1, ВНУТРИ окна (с-базовой): $(late 1); параметры не по плану: \
EXP1_GENERATIONS EXP1_EPOCHS EXP1_FULL_EVERY; полной компактификации не было; доля не меньше 31.2%, а нужно 90%"
has "- 256M: нет"
has "- 1G, выдержка 1 с: нет — первая базовая точка: $(late 2)"
has "- 1G: нет"
all_removed

# Связь пропала — это не отказ Capture, и «нет» по нему не бывает: ни в цепочке (снимок 5, три попытки), ни в окне
# (15-й), ни пока ждём первую базовую точку. На второй выдержке кластер молчит до конца (18-я), на третьей связь к концу
# срока вернулась (19-я), на четвёртой точка готова, а ответ об этом потерян (20-я).
run deploy/run/exp-1.sh "${small[@]}" "EXP1_MERGE_WAIT=1 0 2 3" "STUB_LOST_AT=5 6 7 15 16 17" STUB_SILENT_AT=18 \
    STUB_CUT_AT=19 STUB_MISSED_AT=20 EXP1_READY_TIMEOUT=1
((code == 0)) || fail "обрыв связи прервал прогон"
lost="error: no control node is leading right now"
has "Серия оборвана на 5-м Capture, и это не отказ: нет связи с кластером, $lost"
has "- 256M, выдержка 1 с: не доказано — поколение 1, ВНУТРИ окна (с-базовой): нет связи с кластером, $lost; параметры"
base="не доказано — первая базовая точка:"
has "- 256M, выдержка 0 с: $base за 1 с ответа о точке нет; параметры"
has "- 256M, выдержка 2 с: $base связь пропадала, пока ждали готовности; параметры"
has "- 256M, выдержка 3 с: $base точка готова, но за 1 с ответ об этом не дошёл; параметры"
has "- 256M: не доказано"
[[ $report != *"**Отказ"* ]] || fail "обрыв связи назван отказом"
all_removed

# Точка не готова, а waiting молчит, говорит не о слоях или о чужой точке — это не отказ: ни «нет», ни «**Отказ».
unnamed="не готова за 1 с, а слоёв этой точки причиной virtax не назвал"
other="its capture as point pnt_other $why"
for waiting in STUB_WHY= "STUB_WHY=waits for the pool" "STUB_WAITING=$other"; do
    run deploy/run/exp-1.sh "${small[@]}" STUB_STUCK_AT=5 EXP1_READY_TIMEOUT=1 "EXP1_MERGE_WAIT= " "$waiting"
    ((code == 0)) || fail "неготовая точка без причины прервала прогон"
    has "Серия оборвана на 5-м Capture, и это не отказ: $unnamed"
    [[ $report != *"**Отказ"* ]] || fail "не готова без причины названа отказом ($waiting)"
done
has "$unnamed; waiting: $other"
# Причина названа — отказ, даже если связь пропадала.
run deploy/run/exp-1.sh "${small[@]}" STUB_STUCK_AT=5 STUB_CUT_AT=5 EXP1_READY_TIMEOUT=1 "EXP1_MERGE_WAIT= "
has "**Отказ на 5-м Capture** (not-ready): $(late 1)"
# Связь пропадала, а waiting называет другое: в файле и то и другое.
run deploy/run/exp-1.sh "${small[@]}" STUB_STUCK_AT=5 STUB_CUT_AT=5 "STUB_WHY=waits for the pool" EXP1_READY_TIMEOUT=1 \
    "EXP1_MERGE_WAIT= "
has "связь пропадала, пока ждали готовности; waiting: its capture as point $(sed -n 1p "$copy/state/stuck") waits for the pool"
# Имя API не нашлось: point wait выходит с кодом 7 сразу. point get отказывает: его слова в файле. После срока не
# отвечает machine get: причину не узнать, а прогон идёт дальше.
run deploy/run/exp-1.sh "${small[@]}" STUB_GONE_AT=5 EXP1_READY_TIMEOUT=1 "EXP1_MERGE_WAIT= "
has "Серия оборвана на 5-м Capture, и это не отказ: нет связи с кластером, error: failed to lookup the API name"
run deploy/run/exp-1.sh "${small[@]}" STUB_DENIED_AT=5 EXP1_READY_TIMEOUT=1 "EXP1_MERGE_WAIT= "
has "это не отказ: за 1 с ответа о точке нет: error: point get is broken here"
run deploy/run/exp-1.sh "${small[@]}" STUB_STUCK_AT=5 "STUB_BLIND=no answer" EXP1_READY_TIMEOUT=1 "EXP1_MERGE_WAIT= "
((code == 0)) || fail "сбой vx machine get после срока прервал прогон"
has "это не отказ: не готова за 1 с, а причину не узнать: error: no answer"
# Ответ о точке для Pin потерян: файл не называет её неготовой.
run deploy/run/exp-1.sh "${small[@]}" STUB_MISSED_AT=12 EXP1_READY_TIMEOUT=1 "EXP1_MERGE_WAIT= "
has "Не измерено: Capture кончился как lost. точка готова, но за 1 с ответ об этом не дошёл"
# План по умолчанию начинает с выдержки, что стоит в контроллере (ADR-0005).
run deploy/run/exp-1.sh STUB_DIE=1
has "выдержки в окне 2 1 0.5 0.25 0 с"

# «Да» возможно и при готовности 200 мс — выдержка подбирается. Весь план — это 2400 эпох и минуты, поэтому здесь копия
# скрипта с планом в 2 поколения по 15 эпох: 28 эпох по 250 мс — это 7000 мс. Окна: 2700 мс с выдержкой в секунду и
# 700 мс с нулевой. Отказ Pin — результат, а не конец прогона.
sed -e 's/EXP1_GENERATIONS >= 15/EXP1_GENERATIONS >= 2/' -e 's/EXP1_EPOCHS == 40/EXP1_EPOCHS == 15/' \
    -e 's/EXP1_FULL_EVERY == 12/EXP1_FULL_EVERY == 2/' "$copy/deploy/run/exp-1.sh" >"$copy/deploy/run/exp-1-small.sh"
plan=(EXP1_MEMORY=256M EXP1_CHAIN_LIMIT=1 EXP1_CONCURRENT=1 EXP1_OBSERVE=0 EXP1_GENERATIONS=2 EXP1_EPOCHS=15
    EXP1_FULL_EVERY=2 "EXP1_MERGE_WAIT=1 0")
run deploy/run/exp-1-small.sh "${plan[@]}" STUB_PIN_FAIL=1
((code == 0)) || fail "отказ Pin прервал прогон"
has "**Отказ Pin** за 0 мс: error: a worker's own disk has no room to keep all of it"
has "- 256M, выдержка 1 с: не доказано — доля не меньше 72.1%, а нужно 90%"
has "- 256M, выдержка 0 с: да — 2 поколений без отказа, доля не меньше 90.9%"
has "- 256M: да (выдержки, с: 0)"
all_removed
# Отказ посреди поколения — так выглядит предел слоёв, если слияния нет. «Да» первого объёма памяти второму не достаётся:
# на нём 4 снимка до поколений и 31 в них, 40-й — база второго, 45-й — его шестая эпоха.
run deploy/run/exp-1-small.sh "${plan[@]}" "EXP1_MEMORY=256M 1G" EXP1_MERGE_WAIT=0 STUB_STUCK_AT=45 EXP1_READY_TIMEOUT=1
has "- 256M: да (выдержки, с: 0)"
has "**Отказ**: поколение 1, эпоха 6, вне окна: $(late 1)"
has "- 1G, выдержка 0 с: нет — поколение 1, эпоха 6, вне окна: $(late 1); "
has "- 1G: нет"
all_removed
# Редкие эпохи, поколение длиннее 40 и одни полные компактификации «да» не дают: названы среди отличий от плана.
run deploy/run/exp-1.sh "${small[@]}" EXP1_EPOCH_MS=2000 EXP1_EPOCHS=41 EXP1_FULL_EVERY=1 EXP1_PIN_TIMEOUT=2 \
    STUB_PIN_NEVER=1
has "выдержка 1 с: не доказано — параметры не по плану: EXP1_GENERATIONS EXP1_EPOCHS EXP1_FULL_EVERY EXP1_EPOCH_MS"
has "**Не закончено за 2 с**, waiting: worker-2 is fetching it"
all_removed

# Обрыв на второй выдержке: первая уже посчитана, и её вывод, закрытое окно второй и причина остаются в файле. Удалений
# точек до второй выдержки 34: 4 в опытах до поколений и 30 на первой; ещё 15 уходит на первое поколение.
run deploy/run/exp-1-small.sh "${plan[@]}" STUB_BREAK_AT=60
((code == 4)) || fail "обрыв не заметен"
has "## Вывод: 15 поколений с полной компактификацией без отказа и доля защищённого времени ≥ 90% (прогон прерван"
has "- 256M, выдержка 1 с: не доказано — доля не меньше 72.1%, а нужно 90%"
has "| 1 | с-базовой | 100 | 0 | 200 | 300 | 13 | 130 |"
has "result: FAILED, code 4 — exp-1-small.sh:"
has " error: broken here"
all_removed

# Обрыв во втором поколении (16-е удаление точки — после его второй эпохи): цена эпохи по законченным эпохам остаётся.
run deploy/run/exp-1.sh "${small[@]}" STUB_GROW=1 STUB_BREAK_AT=16
((code == 4)) || fail "обрыв во втором поколении не заметен"
has "медианы поколений 1 и 2: вызов 14 и 17 мс, до готовности 228 и 234 мс."
all_removed

# Связь моргнула (код 7): удаление повторяется, лишних точек от потерянного ответа на Capture нет.
for lost in STUB_LOST STUB_BUSY; do
    for command in "point remove" "machine capture"; do
        run deploy/run/exp-1.sh "${small[@]}" "$lost=$command"
        ((code == 0)) || fail "$lost на '$command' прервал прогон"
        has "Отказа нет: 8 снимков"
        has "**Доля защищённого времени: не меньше 27.0%**"
        all_removed
        points_before
    done
done

# Пятая точка подряд не становится готовой: файл называет номер, а прогон идёт дальше. Не готовы и следующая после
# удаления, и первая из двух разом, и окно первой выдержки, 12-е; вторая выдержка обошлась без отказа, поэтому по памяти
# ещё не «нет». Один сервер: второго воркера нет. Журнал не читается: это не «слияний нет».
run deploy/run/exp-1.sh "${small[@]}" "EXP1_MERGE_WAIT=1 0" "STUB_STUCK_AT=5 6 7 12" EXP1_READY_TIMEOUT=1 \
    LAZARUS_LAYOUT=single STUB_NODES=single STUB_NO_JOURNAL=1
((code == 0)) || fail "отказ на 5-м прервал прогон"
has "**Отказ на 5-м Capture** (not-ready): $(late 1)"
has "| 4 | 0 | 200 | ready |"
has "| 5 | 0 | - | not-ready |"
[[ $report != *"| 6 | 0 | 200 |"* ]] || fail "серия не остановилась на отказе"
has "Следующий Capture: not-ready, до готовности - мс. $(late 2)"
has "| 1 | pending 0 мс | not-ready: $(late 3) | 0 |"
has "| 2 | pending 0 мс | ready | 200 |"
has "Не измерено: нужен второй воркер."
has "- 256M, выдержка 1 с: нет — поколение 1, ВНУТРИ окна"
has "- 256M, выдержка 0 с: не доказано — "
has "- 256M: не доказано"
has "| 2 | полная | 200 | 0 | 200 | 400 | ? | ? |"
has "Выдержка 0 с: о слиянии ничего не известно — журнал воркера не прочитан."
told=$(grep -c "Журнал воркера не читается: sudo: a password is required" <<<"$report")
((told == 1)) || fail "о журнале сказано раз: $told"
has "Журнал VMM не читается: sudo: a password is required"
all_removed

# Мало места в пуле: до машины дело не доходит, названы оба числа.
run deploy/run/exp-1.sh "${small[@]}" STUB_POOL=68719476736
((code != 0)) || fail "прогон без места в пуле прошёл"
has "error: the pool has 0 MiB free for worker-1, but 12 epochs need 768 MiB"
has "result: FAILED"
[[ $(<"$copy/state/log") != *"machine create"* ]] || fail "машина создана без места в пуле"
all_removed
# Выданное чужому воркеру — не наше место, выданное своему и не занятое — наше. Пул 64,5 ГиБ без запаса, выдано 64.
# Первой серии хватило бы 384 МиБ, но самой длинной нужен 31 снимок: отказ сразу, а не через час.
pool=(STUB_POOL=69256347648 STUB_RESERVE=0)
run deploy/run/exp-1.sh "${small[@]}" EXP1_CHAIN_LIMIT=2 EXP1_GENERATIONS=10 "${pool[@]}" \
    'STUB_BY=[{"node":"worker-2","handed":68719476736,"used":0}]'
has "error: the pool has 512 MiB free for worker-1, but 31 epochs need 1984 MiB"
[[ $(<"$copy/state/log") != *"machine create"* ]] || fail "нехватка места найдена не сразу"
# Выдержек нет, только цепочка: отказов не было, и по памяти это не «нет».
run deploy/run/exp-1.sh "${small[@]}" "${pool[@]}" 'STUB_BY=[{"node":"worker-1","handed":68719476736,"used":0}]' \
    "EXP1_MERGE_WAIT= "
((code == 0)) || fail "место, выданное впрок, не сочтено свободным"
has "- 256M: не доказано"
all_removed

# Сломанный vx: провал с причиной, а не пустой успех, и созданное до него убрано.
run deploy/run/exp-1.sh "${small[@]}" STUB_DIE=1
((code != 0)) || fail "прогон без машины прошёл"
has "result: FAILED, code 4 — exp-1.sh:"
has '"reason":"it is still being made"'
all_removed

# Ctrl-C, пока vx отвечает на создание: id не получен, объект находится по метке.
for stop in "network create" "disk from-image" "disk copy"; do
    run deploy/run/exp-1.sh "${small[@]}" "STUB_INT=$stop"
    ((code == 130)) || fail "Ctrl-C на '$stop'"
    has "removed everything labelled"
    all_removed
done

# После kill -9 уборки нет: метка прогона уже в файле, и созданное находится по ней.
run deploy/run/exp-1.sh "${small[@]}" "STUB_INT=network create" STUB_SIGNAL=KILL 2>/dev/null
((code == 137)) || fail "kill -9"
label=$(sed -n 's/^Run label: //p' <<<"$report")
grep -qxF -- "${label:-нет метки}" "$copy"/state/live/net_* || fail "после kill -9 своё не найти"

# Машина перестала отвечать к сводке: вместо паузы причина, а прогон идёт дальше. Воркер не сказал, который у него час:
# слияния не посчитаны, а не «их ноль».
run deploy/run/exp-1.sh "${small[@]}" STUB_MUTE=1 GUEST_LIMIT=1 STUB_NO_DATE=1
((code == 0)) || fail "молчащая машина прервала прогон"
has "| 1 | с-базовой | 100 | 1000 | 200 | 1300 | ? | ? |"
has "Журнал воркера не читается: Connection timed out"
has "Паузы машина не отдала: the machine did not answer in 1 s"
has "| пауза: машина стояла; всего остановок от 3 мс — ? | 0 | ? | ? | ? |"
has "| из неё VMM снимал состояние | 0 | ? | ? | ? |"
[[ $report != *"Журнал VMM не читается"* ]] || fail "журнал без снимков назван нечитаемым"
all_removed

# Отказ vx из нескольких строк — в итоге весь.
run deploy/run/exp-1.sh "${small[@]}" STUB_PAUSED=1
((code == 125)) || fail "отказ vx потерян"
has "error: the machine cannot do this in the phase it is in phase: paused"
all_removed

# Настоящий сторож: процесс, остановленный на 0,2 с, видит остановку не короче, а о коротких, до трёх шагов, молчит.
/usr/bin/env perl -e "$(<"$copy/deploy/run/gaps.pl")" 1 >"$copy/state/gaps" &
watch=$!
/bin/sleep 0.3 && kill -STOP $watch && /bin/sleep 0.2 && kill -CONT $watch && /bin/sleep 0.2
kill $watch
awk '$1 >= 199 { seen = 1 } $1 < 3 { short = 1 } END { exit !seen || short }' "$copy/state/gaps" ||
    die "сторож пауз видел не то: $(<"$copy/state/gaps")"

# Обвязка, которой exp-1 не пользуется: адрес, публичный порт, машина из точки на другом воркере, уборка живой машины.
cat >"$copy/deploy/run/probe.sh" <<'PROBE'
# shellcheck shell=bash
. "$(dirname "$0")/machine.sh"
result_start probe
machine_init
net=$(net_create)
machine=$(redis_up 256M "$net" worker-1 10.140.0.50 | jq -r .id)
port_open "$machine" 6379 >/dev/null
capture "$machine" 5
redis_from_point "$CAPTURE_ID" worker-2 10.140.0.60 >/dev/null
PROBE
run deploy/run/probe.sh
((code == 0)) || fail "probe не прошёл"
all_removed
calls=$(<"$copy/state/log")
for want in "--net eth0=net_1:10.140.0.50" "--on worker-2" "--point pnt_" "--from 198.51.100.7/32" \
    "--net eth0=net_32081c4f81abfedd11ef:10.140.0.60" "disk copy dsk_2b739d8d81a88042ce66" "--to mch_"; do
    [[ $calls == *"$want"* ]] || fail "probe: не было '$want': $calls"
done
# Уборка кругами. Машина, поднятая во время уборки, уходит следующим кругом вместе с диском; машина, которая не
# остановилась с первого раза, не теряется; неудаляемое — это не «убрано».
run deploy/run/probe.sh STUB_LATE=1
((code == 0)) || fail "поздняя машина"
[[ -e $copy/state/late ]] || fail "поздняя машина не появилась"
all_removed
run deploy/run/probe.sh "STUB_STUBBORN=machine wait"
((code == 0)) || fail "машина остановилась не сразу"
all_removed
run deploy/run/probe.sh STUB_KEEP=net
((code != 0)) || fail "неубранная сеть не заметна"
has "not everything was removed"
[[ $report != *"removed everything labelled"* ]] || fail "сказано «убрано», а сеть осталась"
# Порт открыт только нашим клиентам: адрес — свой или от control; непонятный адрес порта не открывает.
run deploy/run/probe.sh LAZARUS_CLIENTS=203.0.113.0/24
[[ $(<"$copy/state/log") == *"--from 203.0.113.0/24"* ]] || fail "LAZARUS_CLIENTS не учтён"
for from in "" fd00::7; do
    run deploy/run/probe.sh "STUB_FROM=$from"
    ((code != 0)) || fail "порт открыт для '$from'"
    has "error: cannot tell where clients come from"
    [[ $(<"$copy/state/log") != *"port allocate"* ]] || fail "порт открыт для '$from'"
    all_removed
done
echo "exp-1: прогон с подставным vx прошёл"
