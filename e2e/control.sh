#!/usr/bin/env bash
# control.sh — сверка подделки с настоящим virtax-control 0.1.18 (ADR-0015). Стенд, root и ключи не нужны: один узел
# управления без воркеров поднимается здесь же, на свободном адресе 127.x.y.z, и после прогона исчезает.
# Выпуск virtax скачивается один раз (55 МБ, PolyForm Noncommercial) в .lazarus-state/bin: в репозитории его нет.
# Код 0 — все ответы и события сценария crates/fake/tests/control.rs совпали; разошлись — неправа подделка.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/../deploy/run/lib.sh"

: "${CONTROL_WAIT_S:=60}" # столько ждём, пока узел начнёт отвечать
SHA=94096379270c213a70db60043c48a14eb0cee588a1b011752c13e8525b53c7f1 # из SHA256SUMS выпуска
need_cmd curl sha256sum tar cargo
[[ $(uname -sm) == "Linux x86_64" ]] || die "выпуск закреплён только для Linux x86_64"

archive=$SECRETS/bin/virtax-server-$VIRTAX_VERSION.tar.gz
if [[ ! -e $archive ]]; then
    mkdir -p "$SECRETS/bin"
    curl -fsSL --retry 3 -o "$archive.part" \
        "https://storage.googleapis.com/virtax-releases/releases/$VIRTAX_VERSION/virtax-server-linux-x86_64.tar.gz"
    mv "$archive.part" "$archive"
fi
sha256sum --quiet -c <<<"$SHA  $archive" || die "$archive: контрольная сумма не сошлась, файл удали сам"

work=$(mktemp -d)
node=''
finish() {
    [[ -z $node ]] || { kill "$node" && wait "$node"; } 2>/dev/null || true
    rm -rf "$work"
}
trap finish EXIT
trap 'exit 130' INT TERM
tar -xzf "$archive" -C "$work" --strip-components=2 --wildcards '*/bin/virtax-control'

# Свой адрес на каждый прогон: рядом могут идти тесты с подделкой, а порт API у virtax один.
at=127.$((RANDOM % 254 + 1)).$((RANDOM % 254 + 1)).$((RANDOM % 254 + 1))
# Порты раздаёт диапазон из сценария. keep пустой: на втором прогоне по тому же узлу номера уже другие.
cat >"$work/control.toml" <<TOML
[common]
kek = ""
node_key = ""
raise_after = 0
controls = [{ name = "ctl-0", at = "$at" }]

[[common.ranges]]
name = "public"
use = "ports"
blocks = ["203.0.113.1/32"]

[own]
name = "ctl-0"
at = "$at"
listen = "$at"
keep = "$work/keep"
TOML
"$work/virtax-control" --config "$work/control.toml" >"$work/log" 2>&1 &
node=$!

key=''
for ((i = 0; i < CONTROL_WAIT_S * 2; i++)); do
    kill -0 "$node" 2>/dev/null || break
    key=$("$work/virtax-control" --config "$work/control.toml" key --name control-sh 2>/dev/null |
        grep -om1 'vxk_[^[:space:]]*') && break
    sleep 0.5
done
[[ $key ]] || { tail -n 20 "$work/log" >&2; die "virtax-control за $CONTROL_WAIT_S с ключа не дал"; }

LAZARUS_TEST_VIRTAX=$at LAZARUS_TEST_VIRTAX_KEY=$key \
    cargo test --locked --manifest-path "$ROOT/Cargo.toml" -p lazarus-fake-virtax --test control ||
    die "сверка с virtax-control $VIRTAX_VERSION не прошла: что разошлось, выше"
echo "подделка отвечает, как virtax-control $VIRTAX_VERSION"
