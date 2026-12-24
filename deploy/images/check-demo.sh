#!/usr/bin/env bash
# Собранный образ lazarus-demo в обычном контейнере: сервисы отвечают, до и после перезапуска; секретов в слоях нет.
# Это docker на ядре Linux, не virtax и без агента. Нужны docker, ssh, ssh-keygen и tar.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/../run/lib.sh"

need LAZARUS_DEMO_IMAGE
need_cmd docker ssh ssh-keygen tar

work=$(mktemp -d)
box=lazarus-check-demo-$$
trap 'docker rm -f "$box" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT

mkdir "$work/image" "$work/names"
docker save "$LAZARUS_DEMO_IMAGE" | tar -x -C "$work/image"
layers=0
for blob in "$work"/image/blobs/sha256/*; do
    # Среди блобов есть и JSON: слои — те, что читаются как tar.
    tar -tf "$blob" >"$work/names/list" 2>/dev/null || continue
    layers=$((layers + 1))
    if grep -E 'ssh_host_|authorized_keys|ssl-cert-snakeoil\.key|PG_VERSION' "$work/names/list" >&2; then
        die "в слое образа остались ключи или база"
    fi
done
((layers > 0)) || die "не нашёл слоёв образа"
# shellcheck disable=SC2016
if docker run --rm "$LAZARUS_DEMO_IMAGE" grep -E '^[^:]*:\$' /etc/shadow; then die "в образе есть хеш пароля"; fi

ssh-keygen -q -t ed25519 -N "" -f "$work/id"
password=check-$RANDOM$RANDOM
docker run -d --name "$box" --tmpfs /run --tmpfs /tmp -e LAZARUS_DEMO_PASSWORD="$password" \
    -e LAZARUS_SSH_KEY="$(<"$work/id.pub")" "$LAZARUS_DEMO_IMAGE" >/dev/null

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
