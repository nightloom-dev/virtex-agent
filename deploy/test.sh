#!/usr/bin/env bash
# Проверки обвязки без стенда: shellcheck, отказ без переменных, оба шаблона, сертификаты, сухой прогон установщика.
# Работает в копии во временной папке. Скачивает virtax-install, если его там нет. Нужны shellcheck, openssl, python3.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/run/lib.sh"

need_cmd shellcheck openssl python3 curl
shellcheck -x -P "$ROOT" "$ROOT"/deploy/*.sh "$ROOT"/deploy/run/*.sh

copy=$(mktemp -d)
trap 'rm -rf "$copy"' EXIT
cp -r "$ROOT/deploy" "$copy/"
clean() { env -i PATH="$PATH" HOME="$copy" ${HTTPS_PROXY:+HTTPS_PROXY="$HTTPS_PROXY"} "$@"; }

# Без переменной — её имя и никаких действий.
fails_naming() {
    local name=$1 out
    shift
    if out=$(clean "$@" 2>&1); then die "прошло без $name: $*"; fi
    [[ $out == *"$name"* ]] || die "$*: не назвал $name: $out"
}
fails_naming LAZARUS_LAYOUT "$copy/deploy/render.sh" base
fails_naming LAZARUS_PUBLIC_ADDRESS LAZARUS_LAYOUT=single "$copy/deploy/install.sh" base
fails_naming VIRTAX_API "$copy/deploy/virtax-secrets.sh"
fails_naming LAZARUS_CTRL_BIN "$copy/deploy/ctrl-unit.sh"
fails_naming LAZARUS_CONTROL_SSH LAZARUS_LAYOUT=single "$copy/deploy/run/first-day.sh"
[[ ! -e $copy/cluster.toml && ! -e $copy/.virtax-state && ! -e $copy/.lazarus-state ]] || die "скрипт без переменных что-то создал"
# shellcheck disable=SC2016
fails_naming "нет в списке" LAZARUS_LAYOUT=single bash -c '. "$0"; ssh_node worker2 true' "$copy/deploy/run/lib.sh"

clean "$copy/deploy/secrets.sh" 2>/dev/null
dir=$copy/.lazarus-state
openssl verify -x509_strict -purpose sslserver -verify_hostname lazarus-ctrl -CAfile "$dir/ca.pem" "$dir/ctrl.pem" >/dev/null
if cmp -s "$dir/host-token" "$dir/operator-token"; then die "токены совпали"; fi

# Файл результата: шапка, итог при провале, без адресов. vx и ssh здесь заменены заглушками — это не virtax.
mkdir "$copy/stub"
printf '#!/bin/sh\necho release 0.1.18\n' >"$copy/stub/vx"
printf '#!/bin/sh\necho "ядро 6.17.0, адрес 192.0.2.10"\n' >"$copy/stub/ssh"
chmod +x "$copy/stub/vx" "$copy/stub/ssh"
git -C "$copy" init -q
git -C "$copy" -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m t
run_result() {
    # shellcheck disable=SC2016
    clean PATH="$copy/stub:$PATH" VIRTAX_API=x VIRTAX_API_KEY=x LAZARUS_LAYOUT=single LAZARUS_CONTROL_SSH=x \
        bash -c '. "$0"; result_start probe; false; echo "не должно дойти" >>"$RESULT"' "$copy/deploy/run/lib.sh"
}
if run_result; then die "ошибка не остановила прогон"; fi
report=$(cat "$copy"/results/*-probe.md)
for want in "- дата:" "- коммит:" "- virtax: release 0.1.18" "- железо control: ядро 6.17.0, адрес <адрес>" "ПРОВАЛ, код 1"; do
    [[ $report == *"$want"* ]] || die "в файле результата нет '$want': $report"
done
[[ $report != *"не должно дойти"* ]] || die "прогон продолжился после ошибки"

# Выдуманные значения: адреса из блоков для документации.
values=(LAZARUS_PUBLIC_ADDRESS=203.0.113.10 LAZARUS_OUTSIDE_IF=eth0 LAZARUS_DNS=192.0.2.53 LAZARUS_POOL_SIZE=200GiB
    LAZARUS_CONTROL_SSH=u@192.0.2.10 LAZARUS_CONTROL_AT=192.0.2.10
    LAZARUS_WORKER1_SSH=u@192.0.2.20 LAZARUS_WORKER1_AT=192.0.2.20
    LAZARUS_WORKER2_SSH=u@192.0.2.21 LAZARUS_WORKER2_AT=192.0.2.21
    LAZARUS_WORKER1_HOST_ID=00000000-0000-4000-8000-000000000001
    LAZARUS_WORKER2_HOST_ID=00000000-0000-4000-8000-000000000002
    LAZARUS_NVME_PATH=192.0.2.30:4420 LAZARUS_NVME_SUBSYSTEM=nqn.2024-08.example:pool
    LAZARUS_NVME_NGUID=00000000-0000-4000-8000-0000000000aa
    LAZARUS_CTRL=192.0.2.10:7600 LAZARUS_STORE_ID=sto_0123456789abcdef0123
    LAZARUS_HOST_IMAGE=registry.example.com/lazarus-host:t LAZARUS_GUEST_IMAGE=registry.example.com/lazarus-guest:t)
for layout in single cluster; do
    for mode in base full; do
        clean "${values[@]}" LAZARUS_LAYOUT=$layout "$copy/deploy/install.sh" $mode --dry-run >"$copy/log" 2>&1 ||
            { cat "$copy/log" >&2; die "$layout $mode: установщик не принял файл"; }
        python3 -I - "$copy/cluster.toml" "$dir/ca.pem" $mode <<'PY'
import sys, tomllib
cluster = tomllib.load(open(sys.argv[1], "rb"))["cluster"]
if sys.argv[3] == "full":
    assert cluster["host_services"][0]["config"]["ca"] == open(sys.argv[2]).read(), "CA исказился"
else:
    assert "host_services" not in cluster and "guest_services" not in cluster
PY
        echo "$layout $mode: принят virtax-install $VIRTAX_VERSION --dry-run"
    done
done
