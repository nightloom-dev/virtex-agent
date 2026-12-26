#!/usr/bin/env bash
# AC-12, что видно только на стенде: отказ узлу не из списка отклонён, контроллер не отвечает на чужой токен, ключа
# Control API нет ни в машине, ни на её воркере. Остальное из AC-12 — тесты crates/host и crates/ctrl.
# shellcheck disable=SC2317,SC2031 # функции зовут по имени; отказ пробует подоболочка, её переменные здесь не нужны
# shellcheck source=e2e/lib.sh
. "$(dirname "$0")/lib.sh"
code=0

# check ЧТО КОМАНДА… — строка в результат; не вышло — провал, но остальные проверки всё равно идут.
check() {
    local what=$1 verdict=да
    shift
    "$@" || { verdict='НЕТ, это НАРУШЕНИЕ' && code=1; }
    printf '%s: %s\n' "$what" "$verdict" | tee -a "$RESULT"
}
no() { ! "$@"; }

boot_of() { ssh_node "$1" 'cat /proc/sys/kernel/random/boot_id'; }
# fault_refused СПИСОК УЗЕЛ — функция отказа обязана упасть раньше, чем коснётся узла.
fault_refused() {
    local why boot
    boot=$(boot_of "$NODE") && [[ -n $boot ]] || return
    # shellcheck source=deploy/run/faults.sh
    ! why=$(LAZARUS_FAULT_NODES=$1 && . "$ROOT/deploy/run/faults.sh" && fault_reboot "$2" 2>&1) || return
    [[ $why == *"node '$2' may not be brought down"* && $(boot_of "$NODE") == "$boot" ]]
}
stranger_refused() {
    local why
    ! why=$(LAZARUS_TOKEN=$(openssl rand -hex 32) lazarus status --json 2>&1) || return
    [[ $why == *"rejected the token"* ]]
}

# guest_dump — всё, что видно из машины: окружение и команды процессов, файлы вне /usr. Ищем уже у себя: сам ключ в
# машину не отправляем.
guest_dump() {
    guest "$MACHINE" 'cat /proc/[0-9]*/environ /proc/[0-9]*/cmdline 2>/dev/null
find / /run /tmp /dev/shm -xdev \( -path /proc -o -path /sys -o -path /usr \) -prune -o -type f -size -4096k -print0 |
xargs -0 cat 2>/dev/null; true' >"$OWNED/guest"
}
guest_has() { grep -qaF -- "$1" "$OWNED/guest"; }
guest_marks() { guest_has "process-$MARK" && guest_has "file-$MARK"; }

# node_has СТРОКА — есть ли она на воркере: окружение и команды процессов, файлы, журнал. На одном сервере рядом и
# контроллер со своим ключом: там смотрим только на lazarus-host. Строка уходит через stdin, иначе нашли бы сами себя.
node_has() {
    local rc=0
    { printf 'what=%q\n' "$1" && cat <<'X'; } | ssh_node "$NODE" "sudo -n bash -s $LAZARUS_LAYOUT" || rc=$?
has() { grep -saqF -f <(printf '%s\n' "$what") "$@"; }
if [[ $1 == single ]]; then
    has -r /proc/"$(pgrep -xo lazarus-host)"/{environ,cmdline} /var/lib/virtax/services && exit 10
else
    has -r -D skip /proc/[0-9]*/{environ,cmdline} /etc /run /root /home /var/log /var/lib/virtax/services && exit 10
    journalctl -b -o cat --no-pager | has && exit 10
fi
exit 0
X
    ((rc == 0 || rc == 10)) || die "$NODE: не посмотреть, что лежит на узле, код $rc"
    ((rc == 10))
}

e2e_start ac-12
need_cmd openssl
MARK=$(openssl rand -hex 16)
machine_up --env "LAZARUS_MARK=process-$MARK" "${REDIS[@]}"
guest "$MACHINE" "echo file-$MARK >/root/mark"
protect
list=$(workers) stranger=worker1 # на одном сервере чужой — любой воркер кластера
[[ $LAZARUS_LAYOUT == single ]] || list=${list/$NODE/} stranger=$NODE
check "отказ узлу не из LAZARUS_FAULT_NODES отклонён" fault_refused "$list" "$stranger"
check "на чужой токен контроллер не отвечает" stranger_refused
guest_dump
check "в машине видны и процессы, и файлы: обе метки нашлись" guest_marks
check "ключа Control API в машине нет" no guest_has "$VIRTAX_API_KEY"
check "на $NODE видно, что есть у lazarus-host: его токен нашёлся" node_has "$(<"$SECRETS/host-token")"
check "ключа Control API на $NODE нет" no node_has "$VIRTAX_API_KEY"
exit "$code"
