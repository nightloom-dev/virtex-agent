# shellcheck shell=bash
# shellcheck disable=SC2034  # STATE, SECRETS, VIRTAX_VERSION читают те, кто подключает
# Общее для скриптов стенда: проверка окружения, ssh только к узлам из списка, файл результата.
# Подключать: . "$(dirname "$0")/run/lib.sh" (из deploy/run/ — . "$(dirname "$0")/lib.sh").
# После result_start свой trap на EXIT и сигналы не ставить: он отменит итог и вычистку адресов. Уборка — result_cleanup.
set -euo pipefail
shopt -s inherit_errexit

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
# Оба каталога в .gitignore. .virtax-state принадлежит virtax-install: чужие файлы в нём он считает порчей состояния.
STATE=$ROOT/.virtax-state
SECRETS=$ROOT/.lazarus-state   # наши ключи, токены, скачанный установщик
# shellcheck disable=SC2034
VIRTAX_VERSION=0.1.18
VIRTAX_BUILD=b987270b0e13a273 # поле cluster в manifest.json этого релиза
RUN_ARGS=("$@")             # аргументы подключившего скрипта — для строки «команда»
CLEANUPS=()
SSH_OPTIONS=()              # добавка к ssh_node
OWN_NAMES=()                # как узлы зовут себя сами: в их журналах и в ошибках sudo
RESULT=''                   # файл результата, после result_start
RUN_META=''                 # его шапка в JSON — для run_meta
WHY=''                      # на чём прерван прогон — для строки «итог»
VX_ERROR=''                 # файл с последней ошибкой vx; заводит machine_init

# Причина нужна и в файле результата, даже если die случился внутри $(…). У уборки stderr — уже этот файл.
die() {
    printf '%s: %s\n' "${DIE_PREFIX:-ошибка}" "$*" >&2
    [[ -z $RESULT || /dev/stderr -ef $RESULT ]] || printf '\nошибка: %s\n' "$*" >>"$RESULT"
    exit 1
}

# need ИМЯ… — все переменные заданы; иначе называет все пропущенные. Звать до первого действия.
need() {
    local name missing=()
    for name in "$@"; do
        [[ -n ${!name:-} ]] || missing+=("$name")
    done
    ((${#missing[@]} == 0)) || die "environment variables not set: ${missing[*]} (see .env.example)"
}

need_cmd() {
    local cmd
    for cmd in "$@"; do
        command -v "$cmd" >/dev/null || die "program not found: $cmd"
    done
}

# Список узлов стенда по LAZARUS_LAYOUT. К другим скрипты не ходят (ADR-0007).
nodes() {
    need LAZARUS_LAYOUT
    case $LAZARUS_LAYOUT in
        single) echo control ;;
        cluster) echo control worker1 worker2 ;;
        *) die "LAZARUS_LAYOUT must be single or cluster, not '$LAZARUS_LAYOUT'" ;;
    esac
}

workers() {
    local list
    list=$(nodes)
    if [[ $list == control ]]; then echo control; else echo "${list#control }"; fi
}

# ssh_node УЗЕЛ КОМАНДА… — УЗЕЛ из nodes, адрес берётся из LAZARUS_<УЗЕЛ>_SSH.
ssh_node() {
    local node=$1 list var
    shift
    list=$(nodes)
    [[ " $list " == *" $node "* ]] || die "node '$node' is not in the list of the stand: $list"
    var=LAZARUS_${node^^}_SSH
    need "$var"
    ssh -o BatchMode=yes -o ConnectTimeout=10 "${SSH_OPTIONS[@]}" -- "${!var}" "$@"
}

# Сборку называет сам кластер, но она может быть общей у двух релизов: номер читаем из записи установщика на
# control-узле. Нужны vx, jq, VIRTAX_API и VIRTAX_API_KEY.
cluster_version() {
    local out release
    need VIRTAX_API VIRTAX_API_KEY
    need_cmd vx jq
    out=$(vx cluster version --json)
    jq -e --arg build "$VIRTAX_BUILD" '.build == $build and ((.differing // []) | length == 0)' <<<"$out" >/dev/null ||
        die "the cluster does not run the virtax $VIRTAX_VERSION build ($VIRTAX_BUILD): $out"
    release=$(ssh_node control 'head -n 1 /var/lib/virtax/installed-server-version-control') ||
        die "control: cannot read the release number"
    [[ $release == "$VIRTAX_VERSION" ]] || die "control runs virtax '$release', not $VIRTAX_VERSION"
    printf '%s, build %s' "$release" "$VIRTAX_BUILD"
}

# Железо узлов без имён и адресов; память — до ГиБ: MemTotal от загрузки к загрузке гуляет на килобайты. Без /dev/kvm на воркере чисел не пишем (ADR-0009).
hardware() {
    local node line list
    list=$(workers)
    for node in $list; do
        # shellcheck disable=SC2016
        line=$(ssh_node "$node" 'test -e /dev/kvm && echo "kernel $(uname -r), CPU $(nproc), $(awk "/^MemTotal/ { printf \"MemTotal: %.0f GiB\", \$2 / 1048576 }" /proc/meminfo), virtualization $(systemd-detect-virt || true)"') ||
            die "$node: no /dev/kvm, or the node does not answer over ssh"
        printf -- '- железо %s: %s\n' "$node" "$line"
    done
}

# result_start ИМЯ [ПАПКА] — ПАПКА/<время>-<имя>.md (без неё results/) с шапкой; путь — в $RESULT. Итог (и провал, и прерывание)
# дописывается при выходе, адреса и имена серверов из файла вычищаются (ADR-0010). Не собралась шапка — файла нет.
result_start() {
    local name=$1 dir=${2:-$ROOT/results} version commit hw now changes list node own
    version=$(cluster_version)
    commit=$(git -C "$ROOT" rev-parse --short HEAD)
    changes=$(git -C "$ROOT" status --porcelain -- . ':(exclude)results')
    [[ -z $changes ]] || commit+=" (есть незакоммиченные правки)"
    hw=$(hardware)
    list=$(nodes)
    for node in $list; do
        own=$(ssh_node "$node" 'uname -n; timeout 5 hostname -f 2>/dev/null || true') || die "$node: the node did not tell its name"
        mapfile -t -O "${#OWN_NAMES[@]}" OWN_NAMES <<<"$own"
    done
    now=$(date -u +%Y-%m-%dT%H%M%SZ)
    RUN_META=$(jq -n --arg date "$now" --arg commit "$commit" --arg virtax "$version" --arg layout "$LAZARUS_LAYOUT" \
        --arg hw "$hw" '{$date, $commit, $virtax, $layout, hardware: ($hw | split("\n") | map(ltrimstr("- железо ")))}')
    mkdir -p "$dir"
    RESULT=$dir/$now-$name.md
    printf '# %s\n\n- дата: %s\n- коммит: %s\n- virtax: %s\n%s\n- команда: %s\n\n' \
        "$name" "$now" "$commit" "$version" "$hw" "${0#"$ROOT"/}${RUN_ARGS[*]:+ ${RUN_ARGS[*]}}" >"$RESULT"
    trap result_finish EXIT
    set -E # ERR слышен и в функциях; срабатывает там же, где set -e прерывает скрипт
    trap 'WHY=$(why)' ERR
    # Без этих trap прерванный прогон попал бы в EXIT с кодом последней удачной команды. Первым делом обработчик
    # заглушает остальные: второй сигнал, пришедший вместе с первым, оборвал бы result_finish на входе.
    trap 'trap : INT TERM HUP PIPE; exit 130' INT
    trap 'trap : INT TERM HUP PIPE; exit 143' TERM
    trap 'trap : INT TERM HUP PIPE; exit 129' HUP
    trap 'trap : INT TERM HUP PIPE; exit 141' PIPE # читатель вывода ушёл раньше: deploy/run/<опыт>.sh | head
}

# why — где прервано, снаружи внутрь, и последняя ошибка vx.
why() {
    local i
    for ((i = ${#FUNCNAME[@]} - 1; i > 0; i--)); do
        printf '%s:%s ' "${BASH_SOURCE[i]##*/}" "${BASH_LINENO[i - 1]}"
    done
    [[ ! -s $VX_ERROR ]] || tr -s '\n ' ' ' <"$VX_ERROR"
}

# result_cleanup ФУНКЦИЯ — вызвать при выходе, до итога (убрать машины опыта и т. п.).
result_cleanup() { CLEANUPS+=("$1"); }

# Строки в файл результата: текст, строка таблицы, её шапка, вывод команды.
say() { printf '%s\n' "$*" >>"$RESULT"; }
row() {
    local cell line='|'
    for cell; do line+=" ${cell//$'\n'/ } |"; done # перевод строки в ошибке разорвал бы таблицу
    say "$line"
}
head_row() { say ""; row "$@"; row "${@//*/---}"; }
block() { say '```'; say "$1"; say '```'; }

result_finish() {
    local code=$? cleanup rc failed
    trap - ERR
    trap : INT TERM HUP PIPE # второй сигнал прерывает уборку, но не запись итога и не вычистку адресов
    for cleanup in "${CLEANUPS[@]}"; do
        # В подоболочке: die внутри уборки не должен отменить итог. Без «||» после неё: иначе set -e внутри не действует.
        # Вывод — в файл: в закрытый stdout (… | head) уборка умерла бы на первом же echo.
        set +e
        (set -e; "$cleanup") >>"$RESULT" 2>&1
        rc=$?
        set -e
        ((rc == 0)) || {
            failed="cleanup $cleanup failed with code $rc"
            printf '%s\n' "$failed" >>"$RESULT"
            printf '%s, details in %s\n' "$failed" "$RESULT" >&2 || true # stderr мог уже закрыться
            ((code)) || code=1
        }
    done
    trap '' INT TERM HUP PIPE # дальше сигналов не слышат и дочерние процессы: оборванный sed оставил бы пустой файл
    if ((code == 0)); then
        printf '\nитог: успех\n' >>"$RESULT"
    else
        printf '\nитог: ПРОВАЛ, код %s%s\n' "$code" "${WHY:+ — $WHY}" >>"$RESULT"
    fi
    scrub "$RESULT"
    exit "$code"
}

# --- папка прогона для lazarus-bench report: docs/modules/bench.md ----------------------------------------------------

now_us() { date +%s%6N; }

# dead_after — сколько секунд кластер ждёт воркер, прежде чем счесть мёртвым.
dead_after() {
    local dead
    # Только этот ключ: рядом в файле ключи кластера. Нет его — virtax берёт 30 (документация 0.1.18).
    dead=$(ssh_node control "sudo -n sed -n 's/^dead_after *= *//p' /etc/virtax/control.toml")
    [[ ${dead:=30} =~ ^[0-9]+$ ]] || die "control: cannot parse dead_after: '$dead'"
    echo "$dead"
}

# run_meta ПАПКА true|false — meta.json: шапка результата, dead_after и была ли защита. Звать после result_start.
run_meta() {
    local dead
    dead=$(dead_after)
    jq --argjson dead "$dead" --argjson protected "$2" '. + {dead_after_s: $dead, $protected}' \
        <<<"$RUN_META" >"$1/meta.json"
}

# clock_follow ФАЙЛ — раз в секунду, до уборки: когда спросили часы контроллера, что он ответил и когда ответ пришёл. Не
# ответил — строки нет.
clock_follow() {
    result_cleanup clock_stop
    while kill -0 $$ 2>/dev/null; do
        local sent now
        sent=$(now_us)
        if now=$(timeout 5 lazarus status --json 2>/dev/null | jq -er .now_us); then
            printf '{"sent_us":%s,"now_us":%s,"received_us":%s}\n' "$sent" "$now" "$(now_us)"
        fi
        sleep 1
    done >>"$1" &
    CLOCK=$!
}
clock_stop() { kill "$CLOCK" 2>/dev/null || true; }

# --- адреса стенда ----------------------------------------------------------------------------------------------------

# ssh_names ЦЕЛЬ — под какими именами ssh пишет о ней в своих ошибках: там не псевдоним из ~/.ssh/config, а логин и
# настоящее имя, и не только самого узла, но и промежуточных. Их тоже записывают псевдонимами. -G к узлам не ходит.
ssh_names() {
    local i key value login jump
    local -a ask=("$1")
    for ((i = 0; i < ${#ask[@]} && i < 16; i++)); do # предел — на случай промежуточных по кругу
        while read -r key value; do
            case $key in
                user) login=$value ;; # в ответе идёт раньше имён
                hostname | hostkeyalias) echo "$login@$value" ;;
                proxyjump)
                    for jump in ${value//,/ }; do
                        echo "$jump"
                        ask+=("ssh://${jump#ssh://}") # без ssh:// порт сочтут частью имени
                    done
                    ;;
            esac
        done < <(ssh -G -- "${ask[i]}" 2>/dev/null)
    done
}

# Всё, что выдаёт стенд, по одному в строке: адреса и имена из окружения, от ssh и от самих узлов.
stand_names() {
    local var
    printf '%s\n' "${OWN_NAMES[@]}"
    id -un # /home/<логин оператора> из ошибок ssh и скриптов
    for var in "${!LAZARUS_@}" VIRTAX_API; do
        case $var in
            VIRTAX_API | LAZARUS_*_SSH | LAZARUS_*_AT | LAZARUS_PUBLIC_ADDRESS | LAZARUS_CTRL | LAZARUS_NVME_PATH) ;;
            *) continue ;;
        esac
        printf '%s\n' "${!var:-}"
        [[ $var != LAZARUS_*_SSH || -z ${!var:-} ]] || ssh_names "${!var}"
    done
}

# scrub ФАЙЛ — заменяет на <адрес> всё из stand_names, логины при этих именах и всё похожее на IPv4 и IPv6. Имена узлов
# из cluster*.toml.example не тайна, и без них из вывода vx не понять, какой воркер умер.
scrub() {
    local file=$1 value host text LC_ALL=C # в UTF-8 замена по тексту квадратична: мегабайт журнала — минуты
    local -a hide=()
    while read -r value; do
        host=${value#*://}
        host=${host%%/*}
        [[ $host != *@* ]] || hide+=("${host%@*}") # логин встречается и сам по себе: /home/<логин>
        host=${host##*@}
        hide+=("$value" "$host")
        if [[ $host =~ ^([^:]+|\[.*\]):[0-9]+$ ]]; then hide+=("${BASH_REMATCH[1]}"); fi
    done < <(stand_names)
    # Длинные раньше коротких: иначе от ctl.example.net при коротком имени ctl останется домен.
    mapfile -t hide < <(printf '%s\n' "${hide[@]}" | awk '{ print length "\t" $0 }' | sort -rn | cut -f 2-)
    text=$(<"$file")
    for value in "${hide[@]}"; do
        case $value in
            # Короткое, имя роли и общие слова ничего не выдают, а текст портят.
            ?? | ? | '' | control | worker1 | worker2 | root | ubuntu | debian | admin | localhost | lazarus | virtax) ;;
            ctl-0 | ingress-0 | worker-[0-2]) ;;
            *) text=${text//"$value"/<адрес>} ;;
        esac
    done
    local h='[0-9a-fA-F]{1,4}' edge='[^[:alnum:]_:]'
    local v6="($h:){7}$h|$h(:$h){0,6}::($h(:$h){0,6})?|::$h(:$h){0,6}"
    sed -E -e 's/\b([0-9]{1,3}\.){3}[0-9]{1,3}\b/<адрес>/g' \
        -e ":again; s/(^|$edge)($v6)($edge|\$)/\\1<адрес>\\8/; t again" <<<"$text" >"$file"
}
