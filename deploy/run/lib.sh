# shellcheck shell=bash
# shellcheck disable=SC2034  # STATE, SECRETS, VIRTAX_VERSION читают те, кто подключает
# Общее для скриптов стенда: проверка окружения, ssh только к узлам из списка, файл результата.
# Подключать: . "$(dirname "$0")/run/lib.sh" (из deploy/run/ — . "$(dirname "$0")/lib.sh").
set -euo pipefail
shopt -s inherit_errexit

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
# Оба каталога в .gitignore. .virtax-state принадлежит virtax-install: чужие файлы в нём он считает порчей состояния.
STATE=$ROOT/.virtax-state
SECRETS=$ROOT/.lazarus-state   # наши ключи, токены, скачанный установщик
# shellcheck disable=SC2034
VIRTAX_VERSION=0.1.18

die() { printf 'ошибка: %s\n' "$*" >&2; exit 1; }

# need ИМЯ… — все переменные заданы; иначе называет все пропущенные. Звать до первого действия.
need() {
    local name missing=()
    for name in "$@"; do
        [[ -n ${!name:-} ]] || missing+=("$name")
    done
    ((${#missing[@]} == 0)) || die "не заданы переменные окружения: ${missing[*]} (см. .env.example)"
}

need_cmd() {
    local cmd
    for cmd in "$@"; do
        command -v "$cmd" >/dev/null || die "нет программы $cmd"
    done
}

# Список узлов стенда по LAZARUS_LAYOUT. К другим скрипты не ходят (ADR-0007).
nodes() {
    need LAZARUS_LAYOUT
    case $LAZARUS_LAYOUT in
        single) echo control ;;
        cluster) echo control worker1 worker2 ;;
        *) die "LAZARUS_LAYOUT: single или cluster, а не '$LAZARUS_LAYOUT'" ;;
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
    [[ " $list " == *" $node "* ]] || die "узла '$node' нет в списке стенда: $list"
    var=LAZARUS_${node^^}_SSH
    need "$var"
    ssh -o BatchMode=yes -o ConnectTimeout=10 -- "${!var}" "$@"
}

# Версию называет сам кластер. Нужны vx, VIRTAX_API и VIRTAX_API_KEY.
cluster_version() {
    local out
    need VIRTAX_API VIRTAX_API_KEY
    need_cmd vx
    out=$(vx cluster version)
    [[ $out == *"$VIRTAX_VERSION"* ]] || die "в кластере не virtax $VIRTAX_VERSION: $out"
    printf '%s' "$out" | tr '\n' ' '
}

# Железо узлов без имён и адресов. Без /dev/kvm на воркере чисел не пишем (ADR-0009).
hardware() {
    local node line list
    list=$(workers)
    for node in $list; do
        # shellcheck disable=SC2016
        line=$(ssh_node "$node" 'test -e /dev/kvm && echo "ядро $(uname -r), CPU $(nproc), $(grep MemTotal /proc/meminfo | tr -s " "), виртуализация $(systemd-detect-virt || true)"')
        printf -- '- железо %s: %s\n' "$node" "$line"
    done
}

# result_start ИМЯ — results/<время>-<имя>.md с шапкой; путь — в $RESULT. Итог (и провал тоже)
# дописывается при выходе, адреса из файла вычищаются (ADR-0010). Не собралась шапка — файла нет.
result_start() {
    local name=$1 version commit hw now
    version=$(cluster_version)
    commit=$(git -C "$ROOT" rev-parse --short HEAD)
    [[ -z $(git -C "$ROOT" status --porcelain) ]] || commit+=" (есть незакоммиченные правки)"
    hw=$(hardware)
    now=$(date -u +%Y-%m-%dT%H%M%SZ)
    mkdir -p "$ROOT/results"
    RESULT=$ROOT/results/$now-$name.md
    printf '# %s\n\n- дата: %s\n- коммит: %s\n- virtax: %s\n%s\n- команда: %s\n\n' \
        "$name" "$now" "$commit" "$version" "$hw" "${0#"$ROOT"/}" >"$RESULT"
    trap result_finish EXIT
}

result_finish() {
    local code=$?
    if ((code == 0)); then
        printf '\nитог: успех\n' >>"$RESULT"
    else
        printf '\nитог: ПРОВАЛ, код %s\n' "$code" >>"$RESULT"
    fi
    sed -i -E 's/\b([0-9]{1,3}\.){3}[0-9]{1,3}\b/<адрес>/g' "$RESULT"
}
