#!/usr/bin/env bash
# Собранный образ lazarus-demo в обычном контейнере: сервисы отвечают, до и после перезапуска; секретов в слоях нет.
# Это docker на ядре Linux, не virtax и без агента. Нужны docker, jq, ssh, ssh-keygen и tar.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/../run/lib.sh"

need LAZARUS_DEMO_IMAGE
need_cmd docker jq ssh ssh-keygen tar

work=$(mktemp -d)
box=lazarus-check-demo-$$
trap 'docker rm -f "$box" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT

mkdir "$work/image"
docker save "$LAZARUS_DEMO_IMAGE" | tar -x -C "$work/image"
jq -r '.[].Layers[]' "$work/image/manifest.json" >"$work/layers"
[[ -s $work/layers ]] || die "не нашёл слоёв образа"
while read -r layer; do
    tar -tf "$work/image/$layer" >"$work/names" || die "слой образа не прочитан: $layer"
    if grep -E 'ssh_host_|authorized_keys|ssl-cert-snakeoil\.key|PG_VERSION' "$work/names" >&2; then
        die "в слое образа остались ключи или база"
    fi
    tar -tvf "$work/image/$layer" >>"$work/listing"
done <"$work/layers"
grep -q ' etc -> /run$' "$work/listing" || die "в образе /etc — не ссылка на /run"
# Без start.sh /etc пуст: читаем копию на диске. Годится только код 1 — файл прочитан, хешей нет.
rc=0
# shellcheck disable=SC2016
docker run --rm "$LAZARUS_DEMO_IMAGE" grep -E '^[^:]*:\$' /etc.disk/shadow || rc=$?
((rc == 1)) || die "в образе есть хеш пароля или /etc.disk/shadow не прочитан"

ssh-keygen -q -t ed25519 -N "" -f "$work/id"
password=check-$RANDOM$RANDOM
# docker заменяет ссылку /etc из образа каталогом со своими монтированиями. Возвращаем ссылку, как в образе, и отнимаем
# CAP_SYS_ADMIN, нужный только для этого: start.sh стартует с пустым /run и без права на remount. mkdir -p до него — как
# virtax-init: на ссылке в никуда он падает.
# shellcheck disable=SC2016
relink='[ -L /etc ] || { umount /etc/hosts /etc/hostname /etc/resolv.conf && rm -rf /etc && ln -s /run /etc; } || exit 1
mkdir -p /etc || exit 1
exec setpriv --bounding-set=-sys_admin /start.sh'
docker run -d --name "$box" --cap-add SYS_ADMIN --security-opt apparmor=unconfined --tmpfs /run --tmpfs /tmp \
    -e LAZARUS_DEMO_PASSWORD="$password" -e LAZARUS_SSH_KEY="$(<"$work/id.pub")" \
    "$LAZARUS_DEMO_IMAGE" bash -c "$relink" >/dev/null

check() { # когда
    local ip i out
    ip=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$box")
    # HostKeyAlias: после перезапуска ключ хоста должен остаться тем же.
    local opts=(-F /dev/null -o BatchMode=yes -o ConnectTimeout=2 -o HostKeyAlias=demo
        -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile="$work/known_hosts" -o LogLevel=ERROR)
    for ((i = 0; i < 60; i++)); do
        ssh "${opts[@]}" -i "$work/id" "root@$ip" true 2>/dev/null && break
        sleep 0.5
    done
    ((i < 60)) || { docker logs "$box" >&2; die "$1: ssh с ключом не пускает"; }

    for i in /etc /root /var/log; do
        [[ $(docker exec "$box" sh -c "test -L $i && readlink -f $i") =~ ^/run(/|$) ]] ||
            die "$1: $i — не ссылка в /run"
    done
    [[ $(docker exec "$box" cat /root/.ssh/authorized_keys) == "$(<"$work/id.pub")" ]] ||
        die "$1: authorized_keys не на месте"

    # По адресу контейнера, а не через lo: так видно и чужого клиента.
    [[ $(docker exec "$box" redis-cli -h "$ip" ping) == PONG ]] || die "$1: redis не отвечает"
    [[ $(docker exec -e PGPASSWORD="$password" "$box" psql -h "$ip" -U postgres -Atc 'select 6*7') == 42 ]] ||
        die "$1: psql с паролем не отвечает"
    if docker exec -e PGPASSWORD=wrong "$box" psql -h "$ip" -U postgres -Atc 'select 1' >/dev/null 2>&1; then
        die "$1: postgres пустил с чужим паролем"
    fi
    if out=$(ssh "${opts[@]}" -o PubkeyAuthentication=no "root@$ip" true 2>&1); then die "$1: ssh пустил без ключа"; fi
    [[ $out == *"Permission denied (publickey)."* ]] || die "$1: ssh предлагает не только ключ: $out"

    # Набираем в vim, как человек: пауза — пока он откроется.
    { sleep 2; printf 'ilazarus\033:wq\r'; } |
        timeout 20 ssh "${opts[@]}" -tt -i "$work/id" "root@$ip" 'TERM=xterm vim /tmp/typed' >/dev/null ||
        die "$1: vim в ssh -tt не отработал"
    [[ $(ssh "${opts[@]}" -i "$work/id" "root@$ip" cat /tmp/typed) == lazarus ]] || die "$1: vim не записал набранное"
    echo "$1: redis, ssh по ключу (без ключа отказ), vim, psql с паролем — отвечают"
}
check "первый запуск"
docker stop -t 2 "$box" >/dev/null
docker start "$box" >/dev/null
check "после перезапуска"
echo "в слоях нет ключей хоста ssh, паролей и базы"
