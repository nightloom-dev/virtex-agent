#!/usr/bin/env bash
# Проверки обвязки без стенда: shellcheck, отказ без переменных, оба шаблона, сертификаты, сухой прогон установщика.
# Работает в копии во временной папке. Скачивает virtax-install, если его там нет. Нужны shellcheck, openssl, python3.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/run/lib.sh"

need_cmd shellcheck openssl python3 curl
shellcheck -x -P "$ROOT" "$ROOT"/deploy/*.sh "$ROOT"/deploy/run/*.sh "$ROOT"/deploy/images/*.sh "$ROOT"/deploy/images/demo/*.sh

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
fails_naming LAZARUS_GUEST_IMAGE "$copy/deploy/images/build.sh"
fails_naming LAZARUS_GUEST_IMAGE "$copy/deploy/images/check.sh"
fails_naming LAZARUS_HOST_IMAGE LAZARUS_GUEST_IMAGE=r.example/g:1 "$copy/deploy/images/publish.sh"
fails_naming LAZARUS_DEMO_IMAGE "$copy/deploy/images/check-demo.sh"
fails_naming "не latest" LAZARUS_GUEST_IMAGE=r.example:5000/g LAZARUS_HOST_IMAGE=r.example/h:1 \
    LAZARUS_DEMO_IMAGE=r.example/d:1 "$copy/deploy/images/build.sh"
[[ ! -e $copy/cluster.toml && ! -e $copy/.virtax-state && ! -e $copy/.lazarus-state ]] || die "скрипт без переменных что-то создал"
# shellcheck disable=SC2016
fails_naming "not in the list" LAZARUS_LAYOUT=single bash -c '. "$0"; ssh_node worker2 true' "$copy/deploy/run/lib.sh"

clean "$copy/deploy/secrets.sh" 2>/dev/null
dir=$copy/.lazarus-state
openssl verify -x509_strict -purpose sslserver -verify_hostname lazarus-ctrl -CAfile "$dir/ca.pem" "$dir/ctrl.pem" >/dev/null
if cmp -s "$dir/host-token" "$dir/operator-token"; then die "токены совпали"; fi

# Файл результата и то, что уходит на узлы. vx и ssh здесь заменены заглушками — это не virtax. Ответ vx —
# дословный от virtax-control 0.1.18 (`vx cluster version --json`).
mkdir "$copy/stub"
cat >"$copy/stub/vx" <<'EOF'
#!/bin/sh
echo "{\"build\":\"${STUB_BUILD:-b987270b0e13a273}\",\"differing\":[${STUB_DIFFERING:-}],\"rules\":9}"
EOF
cat >"$copy/stub/ssh" <<'EOF'
#!/bin/sh
for last; do target=$prev prev=$last; done
# Ответ -G — как у настоящего ssh, только короче. Имя промежуточного он понимает лишь после ssh://, а перебирающий их
# по кругу здесь не остановится сам: outer ведёт обратно к bastion.
[ "$1" != -G ] || {
    case $last in
        ssh://op@bastion:2222 | ssh://bastion) printf 'user op\nhostname jump.example.org\nproxyjump outer\n' ;;
        ssh://outer) printf 'user op\nhostname outer-gate.example.org\nproxyjump bastion\n' ;;
        ssh://*) printf 'user op\nhostname %s\n' "${last#ssh://}" ;;
        *) printf 'user ops-login\nhostname real-name.example.net\nhostkeyalias key-alias\n'
            printf 'proxyjump op@bastion:2222,b2.example.org\n' ;;
    esac
    exit
}
case $last in
    *'uname -n'*)
        [ -z "${STUB_NO_NAME:-}" ] || exit 1
        # Узлы зовут себя и так же, как зовутся в virtax.
        case $target in
            u@w1) printf 'own-first\nworker-1\n' ;;
            u@w2) printf 'own-second\nworker-2\n' ;;
            *) printf 'own-name\nown-name.internal.example\nctl-0\ningress-0\nworker-0\n' ;;
        esac ;;
    *installed-server-version-control*) echo "${STUB_RELEASE:-0.1.18}" ;;
    *'tar -x'*) cat >"$HOME/stage.tar" ;;
    *'uname -r && '* | *'sudo -n true'*) echo 6.17.0 ;;
    *'echo "kernel'*) [ -z "${STUB_NO_KVM:-}" ] || exit 1
        echo "kernel 6.17.0, адреса 192.0.2.10 fd00::a1:2 2001:db8:0:0:0:0:0:1, имя stand-host.lab.example, время 12:34:56" ;;
    *apt-get*) [ -z "${STUB_NO_LISTS:-}" ] ;;
    *'ip -o -4 addr'*) echo "2: eth0    inet 192.0.2.10/24 scope global eth0"
        echo "3: eth1    inet 192.0.2.11/32 scope global eth1"
        echo "3: eth1    inet 192.0.2.12/32 scope global eth1" ;;
esac
EOF
# Оператор на этой машине — не root: его логин виден в путях.
cat >"$copy/stub/id" <<'EOF'
#!/bin/sh
[ "$*" != -un ] || { echo stand-operator; exit; }
exec /usr/bin/id "$@"
EOF
chmod +x "$copy/stub/vx" "$copy/stub/ssh" "$copy/stub/id"
git -C "$copy" init -q
printf '/stub/\n/late/\n/err\n/.lazarus-state/\n' >"$copy/.gitignore"
git -C "$copy" add .gitignore deploy
git -C "$copy" -c user.name=t -c user.email=t@example.com commit -q -m t
# Имя узла — начало имени API: вычистить надо оба целиком.
stubbed=(PATH="$copy/stub:$PATH" VIRTAX_API=https://stand-host.lab.example/ VIRTAX_API_KEY=x LAZARUS_LAYOUT=single
    LAZARUS_CONTROL_SSH=u@stand-host LAZARUS_CONTROL_AT=192.0.2.10)
cluster=(LAZARUS_LAYOUT=cluster LAZARUS_WORKER1_SSH=u@w1 LAZARUS_WORKER2_SSH=u@w2 LAZARUS_INGRESS_AT=192.0.2.11
    LAZARUS_PUBLIC_ADDRESS=192.0.2.12)

cat >"$copy/deploy/run/probe.sh" <<'EOF'
# shellcheck shell=bash
. "$(dirname "$0")/lib.sh"
mode=$1
result_start probe
tidy() {
    # Записанные ответы настоящего vx: имена узлов в них должны дожить до файла, адреса — нет.
    cat "$ROOT/deploy/run/testdata/vx/node-list-cluster.out" "$ROOT/deploy/run/testdata/vx/events-failover.out" \
        "$ROOT/deploy/run/testdata/vx/point-pin.out"
    echo "no such identity: /home/stand-operator/.ssh/id_ed25519" >&2
    # Так ssh называет узел и промежуточных, если LAZARUS_*_SSH — псевдоним из ~/.ssh/config.
    echo "ssh: connect to host real-name.example.net port 22: через outer-gate.example.org, jump.example.org, bastion" >&2
    echo "ops-login@real-name.example.net: Permission denied (key-alias), /home/ops-login" >&2
    echo "Dec 24 00:12:01 own-first lazarus-host[812]: own-second, own-name.internal.example, at-name.example.net"
    case $mode in
        tidy-fails) false ;;
        *-again) kill -INT 0; sleep 30 ;; # ещё один Ctrl-C: терминал шлёт его всей группе процессов
    esac
    echo "уборка выполнена"
}
result_cleanup tidy
broken() { false; }
case $mode in
    ok | tidy-fails | ok-again) echo "api stand-host.lab.example" >>"$RESULT" ;;
    fail) broken ;;
    die) word=$(die "слова причины") ;; # и внутри $(…) причина доходит до файла
    PIPE) while :; do echo "шаг"; done ;;
    TERM-storm) (while kill -TERM $$; do :; done) 2>/dev/null & # второй сигнал придёт и на входе в result_finish
        wait; while :; do :; done ;;
    *) kill -"${mode%-again}" $$ ;;
esac
[[ $mode == *ok* || $mode == tidy-fails ]] || echo "не должно дойти" >>"$RESULT"
EOF
git -C "$copy" add deploy && git -C "$copy" -c user.name=t -c user.email=t@example.com commit -q -m probe

# Ctrl-C и во время вычистки адресов: файл не должен остаться пустым.
mkdir "$copy/late"
printf '#!/bin/sh\nkill -INT 0\nexec %s "$@"\n' "$(command -v sed)" >"$copy/late/sed"
chmod +x "$copy/late/sed"

# probe АРГУМЕНТ КОД ИТОГ [ЧТО СКАЗАНО ОБ УБОРКЕ]. Читатель вывода уходит после первой строки; setsid — своя группа процессов.
probe() {
    local code=0 report tidied=${4:-$'connect to host <address> port 22: через <address>, <address>, <address>
<address>: Permission denied (<address>), /home/<address>
Dec 24 00:12:01 <address> lazarus-host[812]: <address>, <address>, <address>
уборка выполнена'}
    rm -rf "$copy/results"
    mkdir "$copy/results" && touch "$copy/results/earlier.md"
    # LAZARUS_CONTROL_AT здесь — имя, которое больше ниоткуда не известно.
    clean "${stubbed[@]}" "${cluster[@]}" LAZARUS_CONTROL_AT=at-name.example.net PATH="$copy/late:$copy/stub:$PATH" \
        setsid -w bash "$copy/deploy/run/probe.sh" "$1" 2>"$copy/err" | head -n 1 >/dev/null || code=$?
    ((code == $2)) || die "прогон $1: код $code вместо $2"
    [[ -z ${4:-} || $(<"$copy/err") == *"$4"* ]] || die "прогон $1: в stderr нет '$4': $(<"$copy/err")"
    report=$(cat "$copy"/results/*-probe.md)
    for want in "- date:" "- commit:" "- virtax: 0.1.18, build b987270b0e13a273" "- command: deploy/run/probe.sh $1" \
        "адреса <address> <address> <address>, имя <address>, время 12:34:56" "$tidied" "result: $3"; do
        [[ $report == *"$want"* ]] || die "прогон $1: в файле результата нет '$want': $report"
    done
    if [[ -z ${4:-} ]]; then
        for want in "no such identity: /home/<address>/.ssh/id_ed25519" '"at": "<address>"' '"name": "ctl-0"' \
            '"name": "worker-0"' '"name": "worker-1"' '"name": "ingress-0"' '"node":"worker-1"' '"worker-2"'; do
            [[ $report == *"$want"* ]] || die "прогон $1: в файле результата нет '$want': $report"
        done
    fi
    [[ $1 != die || $report == *"error: слова причины"* ]] || die "причины нет в файле результата: $report"
    for unwanted in "не должно дойти" "uncommitted" "stand-" ".example" "ops-login" "key-alias" "own-" "at-name" \
        "192.0.2" "fd00" "db8"; do
        [[ $report != *"$unwanted"* ]] || die "прогон $1: в файле результата есть '$unwanted': $report"
    done
}
probe ok 0 success
line() { grep -nF -- "$1" "$copy/deploy/run/probe.sh" | cut -d: -f1; }
probe fail 1 "FAILED, code 1 — probe.sh:$(line 'fail) broken') probe.sh:$(line 'broken() {')"
probe die 1 "FAILED, code 1 — probe.sh:$(line 'die) word')"
probe INT 130 "FAILED, code 130"
probe TERM 143 "FAILED, code 143"
probe HUP 129 "FAILED, code 129"
probe PIPE 141 "FAILED, code 141"
for _ in 1 2 3; do probe TERM-storm 143 "FAILED, code 143"; done # второй сигнал попадает в опасный миг не каждый раз
probe tidy-fails 1 "FAILED, code 1" "cleanup tidy failed with code 1"
probe HUP-again 129 "FAILED, code 129" "cleanup tidy failed with code 130"
probe ok-again 1 "FAILED, code 1" "cleanup tidy failed with code 130"

# Чужой кластер или воркер без KVM: прогон не начинается, файла нет, причина названа.
refuses() {
    local want=$1 out
    shift
    rm -rf "$copy/results"
    if out=$(clean "${stubbed[@]}" "$@" bash "$copy/deploy/run/probe.sh" ok 2>&1); then die "прошло: $*"; fi
    [[ $out == *"$want"* ]] || die "$*: нет '$want': $out"
    [[ ! -e $copy/results ]] || die "$*: появился файл результата"
}
refuses "does not run the virtax" STUB_BUILD=4c1d07e9a2b35f86
refuses "does not run the virtax" STUB_DIFFERING='"ctl-0"'
refuses "not 0.1.18" STUB_RELEASE=0.1.17
refuses "control: no /dev/kvm" STUB_NO_KVM=1
refuses "control: the node did not tell its name" STUB_NO_NAME=1

clean "${stubbed[@]}" "$copy/deploy/run/first-day.sh" >/dev/null || die "first-day не прошёл на годных узлах"
clean "${stubbed[@]}" "${cluster[@]}" LAZARUS_INGRESS_IF=eth1 "$copy/deploy/run/first-day.sh" >/dev/null ||
    die "first-day не прошёл на годном кластере"
fails_naming LAZARUS_INGRESS_IF "${stubbed[@]}" "${cluster[@]}" LAZARUS_INGRESS_IF=eth0 "$copy/deploy/run/first-day.sh"
if out=$(clean "${stubbed[@]}" STUB_NO_LISTS=1 "$copy/deploy/run/first-day.sh" 2>&1); then die "first-day без списков apt"; fi
[[ $out == *"apt-get update"* ]] || die "first-day не назвал команду: $out"

# На узлы уходят адреса, видимые с узлов, а не адреса оператора.
clean "${stubbed[@]}" LAZARUS_CTRL_BIN=/bin/true "$copy/deploy/ctrl-unit.sh"
env_file=$(tar -x -O -f "$copy/stage.tar" ./ctrl.env)
for want in VIRTAX_API=192.0.2.10 LAZARUS_WORKER_ADDRS=worker-0=192.0.2.10; do
    grep -qx "$want" <<<"$env_file" || die "в ctrl.env нет $want"
done
# Настройки контроллера: заданная доходит, незаданной и пустой строки нет.
tuning=(LAZARUS_WINDOW_MS LAZARUS_MERGE_MS LAZARUS_RELOCATE_EPOCHS)
for name in "${tuning[@]}"; do
    ! grep -q "^$name=" <<<"$env_file" || die "в ctrl.env есть $name, а его не задавали"
    clean "${stubbed[@]}" LAZARUS_CTRL_BIN=/bin/true "${tuning[@]/%/=}" "$name=70" "$copy/deploy/ctrl-unit.sh"
    got=$(tar -x -O -f "$copy/stage.tar" ./ctrl.env)
    [[ $(grep -E '_(MS|EPOCHS)=' <<<"$got") == "$name=70" ]] || die "в ctrl.env должна быть только настройка $name=70"
done

# Выдуманные значения: адреса из блоков для документации.
values=(LAZARUS_PUBLIC_ADDRESS=203.0.113.10 LAZARUS_OUTSIDE_IF=eth0 LAZARUS_DNS=192.0.2.53 LAZARUS_POOL_SIZE=200GiB
    LAZARUS_CONTROL_SSH=u@192.0.2.10 LAZARUS_CONTROL_AT=192.0.2.10 LAZARUS_INGRESS_AT=192.0.2.11
    LAZARUS_INGRESS_IF=eth1
    LAZARUS_WORKER1_SSH=u@192.0.2.20 LAZARUS_WORKER1_AT=192.0.2.20
    LAZARUS_WORKER2_SSH=u@192.0.2.21 LAZARUS_WORKER2_AT=192.0.2.21
    LAZARUS_WORKER1_HOST_ID=00000000-0000-4000-8000-000000000001
    LAZARUS_WORKER2_HOST_ID=00000000-0000-4000-8000-000000000002
    LAZARUS_NVME_PATH=192.0.2.30:4420 LAZARUS_NVME_SUBSYSTEM=nqn.2024-08.example:pool
    LAZARUS_NVME_NGUID=00000000-0000-4000-8000-0000000000aa LAZARUS_STORE_ID=sto_0123456789abcdef0123
    LAZARUS_HOST_IMAGE=registry.example.com/lazarus-host:t LAZARUS_GUEST_IMAGE=registry.example.com/lazarus-guest:t)

# В файле CA кроме сертификата бывают текст и ключ: на узлы уходит только тело сертификата.
{ openssl x509 -in "$dir/ca.pem" -text && cat "$dir/ctrl.key"; } >"$copy/ca-text-key.pem"
values+=(LAZARUS_CA="$copy/ca-text-key.pem")

# Часть правил (два узла на одном адресе) установщик проверяет только в настоящем up, после осмотра узлов. Заглушка ssh
# отвечает на этот осмотр («сервер и его boot_id» по ssh-цели), на остальные скрипты молча и ничего не выполняет.
# Дальше сверки ключей кластера up с ней не идёт.
mkdir "$copy/nodes"
cat >"$copy/nodes/ssh" <<'EOF'
#!/bin/sh
for last; do target=$prev prev=$last; done
case $(cat) in
    *os-release*) echo "host $target $target" ;;
esac
EOF
chmod +x "$copy/nodes/ssh"
up_stubbed() {
    clean PATH="$copy/nodes:$PATH" "$copy/.lazarus-state/bin/virtax-install-$VIRTAX_VERSION" up "$copy/cluster.toml" \
        --state "$(mktemp -d "$copy/state.XXXXXX")" 2>&1 || true
}

for layout in single cluster; do
    for mode in base full; do
        clean "${values[@]}" LAZARUS_LAYOUT=$layout "$copy/deploy/install.sh" $mode --dry-run >"$copy/log" 2>&1 ||
            { cat "$copy/log" >&2; die "$layout $mode: установщик не принял файл"; }
        python3 -I - "$copy/cluster.toml" "$dir/ca.pem" $mode $layout <<'PY'
import sys, tomllib
text = open(sys.argv[1]).read()
assert "-----BEGIN" not in text, "PEM в cluster.toml: следующий up установщик откажется делать"
file = tomllib.loads(text)
cluster = file["cluster"]
# Без edge порты молча не работают, а на одном сервере карту ingress настраивает сам установщик.
assert file["ingress"][0].get("edge") == (["eth1"] if sys.argv[4] == "cluster" else None)
if sys.argv[3] == "full":
    config = cluster["host_services"][0]["config"]
    pem = open(sys.argv[2]).read().split("-----")
    assert config["ca"] == pem[2].replace("\n", ""), "CA исказился"
    assert config["ctrl"] == "https://192.0.2.10:7600", config["ctrl"]
else:
    assert "host_services" not in cluster and "guest_services" not in cluster
PY
        out=$(up_stubbed)
        [[ $out == *"the state is not the one"* ]] || die "$layout $mode: up не прошёл осмотр узлов: $out"
        echo "$layout $mode: принят virtax-install $VIRTAX_VERSION (--dry-run и проверки up до изменений)"
    done
done
# Заглушка и правда доводит до проверки адресов: с одним адресом на ctl-0 и ingress-0 up отказывает.
clean "${values[@]}" LAZARUS_LAYOUT=cluster LAZARUS_INGRESS_AT=192.0.2.10 "$copy/deploy/render.sh" base
out=$(up_stubbed)
[[ $out == *"both listen on"* ]] || die "установщик не заметил общий адрес: $out"

# install.sh после up ставит raft-watch на control в обоих режимах, а layers — на каждый воркер кластера; --dry-run —
# ничего. Установщик, ssh и sudo — подставные.
mkdir "$copy/unit"
cat >"$copy/unit/ssh" <<'EOF'
#!/bin/sh
for last; do target=$prev prev=$last; done
echo "ssh $target" >>"$CALLS"
exec sh -c "$last"
EOF
cat >"$copy/unit/sudo" <<'EOF'
#!/bin/sh
echo "$*" >>"$CALLS"
[ "$1" != install ] || [ -f "$4" ]
EOF
# shellcheck disable=SC2016
printf '#!/bin/sh\necho "installer $*" >>"$CALLS"\n' >"$copy/.lazarus-state/bin/virtax-install-$VIRTAX_VERSION"
chmod +x "$copy/unit/ssh" "$copy/unit/sudo"
# node_calls ЦЕЛЬ — что выполнено на узле.
node_calls() { awk -v head="ssh $1" '/^(ssh|installer) / { on = $0 == head; next } on' "$copy/calls"; }
for layout in single cluster; do
    for mode in base full; do
        for dry in "" --dry-run; do
            : >"$copy/calls"
            clean "${values[@]}" LAZARUS_LAYOUT=$layout CALLS="$copy/calls" PATH="$copy/unit:$PATH" \
                "$copy/deploy/install.sh" $mode $dry || die "install.sh $layout $mode $dry не прошёл"
            calls=$(<"$copy/calls")
            if [[ -n $dry ]]; then
                [[ $calls == "installer up "*--dry-run && $calls != *$'\n'* ]] ||
                    die "$layout $mode --dry-run что-то ставит: $calls"
                continue
            fi
            [[ $calls == "installer up "*$'\n'"ssh u@192.0.2.10"$'\n'* ]] ||
                die "$layout $mode: служба ставится не после up: $calls"
            control=$(node_calls u@192.0.2.10)
            for want in " /usr/local/bin/lazarus-raft-watch" "lazarus-raft-watch.service /etc/systemd/system/" \
                "systemctl enable lazarus-raft-watch" "systemctl restart lazarus-raft-watch"; do
                [[ $control == *"$want"* ]] || die "$layout $mode: при установке нет '$want': $calls"
            done
            [[ $control != *lazarus-layers* ]] || die "$layout $mode: layers ставится на control: $calls"
            if [[ $layout == single ]]; then
                [[ $calls != *lazarus-layers* ]] || die "$mode: layers ставится на одном сервере: $calls"
                continue
            fi
            for node in u@192.0.2.20 u@192.0.2.21; do
                worker=$(node_calls $node)
                for want in "/layers.sh /usr/local/bin/lazarus-layers" "lazarus-layers.service /etc/systemd/system/" \
                    $'systemctl daemon-reload\nsystemctl enable --now lazarus-layers'; do
                    [[ $worker == *"$want"* ]] || die "$mode: на воркере $node нет '$want': $calls"
                done
                [[ $worker != *restart* && $worker != *raft-watch* ]] || die "$mode: лишнее на воркере $node: $calls"
            done
        done
    done
done

# layers.sh на подставных systemctl и sync — не systemd и не потеря питания. sync пишет свои аргументы и есть ли метка.
mkdir "$copy/layers" "$copy/layers/stub" "$copy/layers/broken"
cat >"$copy/layers/stub/systemctl" <<'EOF'
#!/bin/sh
[ "$*" = "is-active --quiet virtax-storage" ] && exit "${STUB_ACTIVE:-3}"
exit 1
EOF
cat >"$copy/layers/stub/sync" <<'EOF'
#!/bin/sh
mark=нет
[ ! -e "$LAZARUS_LAYERS_MARK" ] || mark=есть
echo "sync $* метка=$mark" >>"$SYNCS"
EOF
printf '#!/bin/sh\nexit 1\n' >"$copy/layers/broken/mv"
chmod +x "$copy/layers/stub/systemctl" "$copy/layers/stub/sync" "$copy/layers/broken/mv"
w=$copy/layers/worker
# Диск воркера заново: в layers один слой, метки и отложенного нет.
worker_disk() {
    rm -rf "$w"
    mkdir -p "$w/storage/layers"
    echo first >"$w/storage/layers/layer"
}
# layers start|stop [ОКРУЖЕНИЕ…]
layers() {
    local verb=$1
    shift
    : >"$copy/syncs"
    (umask 077 && clean PATH="$copy/layers/stub:$PATH" LAZARUS_LAYERS_DIR="$w/storage/layers" \
        LAZARUS_LAYERS_MARK="$w/clean" SYNCS="$copy/syncs" "$@" "$copy/deploy/layers.sh" "$verb" >"$copy/log" 2>&1)
}

# Метка есть: убрана, и это записано на диск; копии на месте.
worker_disk
: >"$w/clean"
layers start || die "layers, метка есть: $(<"$copy/log")"
[[ ! -e $w/clean && $(<"$w/storage/layers/layer") == first && ! -e $w/storage/layers.unclean ]] ||
    die "layers, метка есть: $(ls -R "$w")"
[[ $(<"$copy/syncs") == "sync $w метка=нет" ]] || die "layers, метка есть: снятие не записано: $(<"$copy/syncs")"

# Метки нет: копии отложены, на их месте пустой каталог, в журнале сказано.
worker_disk
layers start || die "layers, метки нет: $(<"$copy/log")"
[[ $(<"$w/storage/layers.unclean/layer") == first && -z $(ls -A "$w/storage/layers") ]] ||
    die "layers, метки нет: $(ls -R "$w")"
[[ $(stat -c %a "$w/storage/layers") == 755 ]] || die "layers, метки нет: права нового каталога"
[[ $(<"$copy/syncs") == "sync $w/storage метка=нет" ]] || die "layers, метки нет: не записано: $(<"$copy/syncs")"
[[ $(<"$copy/log") == *"остановлен нечисто"*"$w/storage/layers.unclean"* ]] || die "layers молчит: $(<"$copy/log")"

# Второй нечистый старт: прежнее отложенное удалено, отложено новое.
echo second >"$w/storage/layers/layer2"
layers start || die "layers, второй нечистый старт: $(<"$copy/log")"
[[ $(ls -A "$w/storage/layers.unclean") == layer2 && -z $(ls -A "$w/storage/layers") ]] ||
    die "layers, второй нечистый старт: $(ls -R "$w")"

# virtax-storage уже работает: копии не трогаем, старую метку снимаем.
worker_disk
layers start STUB_ACTIVE=0 || die "layers, storage работает: $(<"$copy/log")"
[[ $(<"$w/storage/layers/layer") == first && ! -e $w/storage/layers.unclean ]] ||
    die "layers, storage работает: копии тронуты: $(ls -R "$w")"
: >"$w/clean"
layers start STUB_ACTIVE=0 || die "layers, storage работает: $(<"$copy/log")"
[[ ! -e $w/clean && $(<"$w/storage/layers/layer") == first && ! -e $w/storage/layers.unclean ]] ||
    die "layers, storage работает, метка есть: $(ls -R "$w")"
[[ $(<"$copy/syncs") == "sync $w метка=нет" ]] || die "layers, storage работает: снятие не записано: $(<"$copy/syncs")"

# Каталога layers ещё нет: ничего не создаём и отложенное не теряем.
worker_disk
mv "$w/storage/layers" "$w/storage/layers.unclean"
layers start || die "layers, каталога ещё нет: $(<"$copy/log")"
[[ ! -e $w/storage/layers && $(<"$w/storage/layers.unclean/layer") == first ]] ||
    die "layers, каталога ещё нет: $(ls -R "$w")"

# Остановка: всё на диск, потом метка, потом она сама на диск.
worker_disk
layers stop || die "layers stop: $(<"$copy/log")"
[[ $(<"$copy/syncs") == "sync  метка=нет"$'\n'"sync $w/clean $w метка=есть" ]] ||
    die "layers stop: порядок: $(<"$copy/syncs")"

# Не отложилось — код не 0: тогда и virtax-storage не стартует.
worker_disk
if layers start PATH="$copy/layers/broken:$copy/layers/stub:$PATH"; then die "layers: сбой mv прошёл молча"; fi
[[ $(<"$w/storage/layers/layer") == first ]] || die "layers, сбой mv: $(ls -R "$w")"

# Служба: порядок и связь с virtax-storage; systemd здесь их не выполняет.
unit=$copy/deploy/lazarus-layers.service
for want in Before=virtax-storage.service RequiredBy=virtax-storage.service WantedBy=multi-user.target \
    RequiresMountsFor=/var/lib/virtax/storage Type=oneshot RemainAfterExit=yes \
    "ExecStart=/usr/local/bin/lazarus-layers start" "ExecStop=/usr/local/bin/lazarus-layers stop"; do
    grep -qxF "$want" "$unit" || die "в lazarus-layers.service нет $want"
done
if command -v systemd-analyze >/dev/null; then
    # По пути установки здесь пусто: подставляем скрипт из копии.
    sed "s|/usr/local/bin/lazarus-layers|$copy/deploy/layers.sh|" "$unit" >"$copy/layers/lazarus-layers.service"
    out=$(systemd-analyze verify "$copy/layers/lazarus-layers.service" 2>&1) || die "systemd-analyze: $out"
    [[ $out != *lazarus-layers* ]] || die "systemd-analyze: $out"
else
    echo "не прогнано: systemd-analyze verify — нет программы" >&2
fi

# raft-watch.sh на подставном ss — не ядро. sleep пускает один проход цикла. Записи — как у ss -Htin: вторая строка с
# табуляцией, нулевые поля пропущены. ss -K, как настоящий, ругается и при удаче; с STUB_NO_DESTROY молча не закрывает.
mkdir "$copy/watch"
cat >"$copy/watch/sleep" <<'EOF'
#!/bin/sh
[ ! -e "$W/slept" ] && : >"$W/slept"
EOF
cat >"$copy/watch/ss" <<'EOF'
#!/bin/bash
conn() { # СВОЙ_ПОРТ ЧУЖОЙ_ПОРТ СВЕДЕНИЯ
    printf '0 0 192.0.2.10:%s 192.0.2.20:%s\n\t cubic rto:204 %s rcv_space:14480\n' "$@"
}
case $* in
    "-Htin state established dport = :"*)
        for c in "40001 7402 lastsnd:25000 lastrcv:31000 lastack:31000" "40002 7402 lastsnd:12 lastrcv:31000" \
            "40003 7402 lastsnd:31000 lastrcv:8" "40004 7402 lastsnd:31000" "40005 7402 lastrcv:31000" \
            "40006 7403 lastsnd:90000 lastrcv:90000" "40007 7402 lastsnd:31034 lastrcv:31000" \
            "40008 7402 lastsnd:31000 lastrcv:31000"; do
            read -r own port info <<<"$c"
            [[ $* != *":$port" ]] || conn "$own" "$port" "$info"
        done ;;
    "-K src "*)
        echo "$3 $5" >>"$W/killed"
        [ -n "${STUB_NO_DESTROY:-}" ] || echo "RTNETLINK answers: Invalid argument" >&2 ;;
    "-Htn state established src "*)
        [ -z "${STUB_NO_DESTROY:-}" ] || echo "0 0 $5 $7" ;;
    *) echo "подставной ss: $*" >&2; exit 1 ;;
esac
EOF
chmod +x "$copy/watch/sleep" "$copy/watch/ss"
raft_watch() {
    rm -f "$copy/slept" "$copy/killed"
    clean W="$copy" PATH="$copy/watch:$PATH" "$@" "$copy/deploy/raft-watch.sh" >"$copy/log" 2>"$copy/err" ||
        die "raft-watch: $(<"$copy/err")"
    [[ -s $copy/killed ]] || die "raft-watch ничего не закрыл: $(<"$copy/log") $(<"$copy/err")"
    # 40007 простаивает, но ответ получен после запроса; у 40008 то и другое в одну миллисекунду.
    [[ $(<"$copy/killed") == $'192.0.2.10:40001 192.0.2.20:7402\n192.0.2.10:40008 192.0.2.20:7402' ]] ||
        die "raft-watch закрыл не то: $(<"$copy/killed")"
    [[ $(<"$copy/log") == *"192.0.2.20:7402 молчит 31000 мс"* ]] || die "raft-watch не назвал соединение: $(<"$copy/log")"
}
raft_watch
[[ ! -s $copy/err ]] || die "raft-watch: ошибка при удачном закрытии: $(<"$copy/err")"
raft_watch STUB_NO_DESTROY=1
[[ $(<"$copy/err") == *"ошибка: соединение 192.0.2.10:40001"*"не закрылось"* ]] || die "raft-watch молчит: $(<"$copy/err")"

"$ROOT/deploy/test-faults.sh"
"$ROOT/deploy/test-exp-1.sh"
"$ROOT/deploy/test-exp-2.sh"
"$ROOT/deploy/test-exp-3.sh"
"$ROOT/deploy/test-exp-4.sh"
"$ROOT/deploy/test-exp-5.sh"
python3 -B "$ROOT/deploy/test_demo.py"
python3 -B "$ROOT/deploy/test_english.py"
