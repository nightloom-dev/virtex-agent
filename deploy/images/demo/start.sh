#!/bin/bash
# Главный процесс машины lazarus-demo. Из окружения: LAZARUS_DEMO_PASSWORD (пароль postgres) и LAZARUS_SSH_KEY
# (открытый ключ для входа root).
set -euo pipefail

# /etc, /root и /var/log — ссылки в /run (tmpfs, его видят и init, и сессии exec), поэтому до этой копии нет и
# /etc/passwd. Что там уже положил init, не затираем. Копия — по пути ссылки: docker свой /etc делает каталогом.
mkdir -p /run/etc /run/root /run/log
cp -a --update=none /etc.disk/. /etc/
cp -a --update=none /root.disk/. /root/
cp -a --update=none /var/log.disk/. /var/log/
mount -o remount,noatime / || echo "lazarus-demo: / остаётся без noatime" >&2

password=${LAZARUS_DEMO_PASSWORD:?не задана переменная окружения LAZARUS_DEMO_PASSWORD}
key=${LAZARUS_SSH_KEY:?не задана переменная окружения LAZARUS_SSH_KEY}
unset LAZARUS_DEMO_PASSWORD LAZARUS_SSH_KEY # сервисам и сессиям они не нужны

# /run и /tmp — tmpfs: после каждого запуска пусты.
install -d -m 755 /run/sshd
install -d -o postgres -g postgres -m 2775 /run/postgresql

install -d -m 700 /root/.ssh
(umask 077 && printf '%s\n' "$key" >/root/.ssh/authorized_keys)
ssh-keygen -A # только недостающие: ключи делает первый запуск
cp -a --update=none /etc/ssh/ssh_host_* /etc.disk/ssh/ # и после перезапуска они те же
sync -f /etc.disk

# Предел повторов TCP ставит агент, а слушающий сокет, открытый раньше него, живёт со старым (ADR-0018).
rto=/proc/sys/net/ipv4/tcp_rto_max_ms
for ((i = 0; i < 100; i++)); do
    [[ $(cat $rto 2>/dev/null) == 1000 ]] && break
    sleep 0.1
done
((i < 100)) || echo "lazarus-demo: за 10 с net.ipv4.tcp_rto_max_ms не стал 1000, открываю порты без него" >&2

# Пользователь redis, а не root: порт без пароля.
setpriv --reuid=redis --regid=redis --init-groups \
    redis-server --save "" --appendonly no --protected-mode no --dir /tmp &

# PGDATA на tmpfs (SPEC §4.4): база живёт в памяти машины, и хранит её точка. Слой диску каждый Capture добавляет всё
# равно (A-37), но данных базы в нём нет.
pg=/usr/lib/postgresql/16/bin
data=/run/postgresql/data
if [[ ! -s $data/PG_VERSION ]]; then
    (umask 077 && printf '%s\n' "$password" >/run/postgresql/pwfile)
    chown postgres /run/postgresql/pwfile
    runuser -u postgres -- $pg/initdb -D $data -E UTF8 --locale=C.UTF-8 --auth-local=peer \
        --auth-host=scram-sha-256 --pwfile=/run/postgresql/pwfile
    rm /run/postgresql/pwfile
    echo 'host all all all scram-sha-256' >>$data/pg_hba.conf
fi
# Предел WAL — чтобы нагрузка не заняла память машины.
runuser -u postgres -- $pg/pg_ctl -D $data -w -o "-c listen_addresses=* -c max_wal_size=256MB" start

/usr/sbin/sshd -D -e &

# Не sshd: смерть одного сервиса не должна гасить всю машину.
exec sleep infinity
