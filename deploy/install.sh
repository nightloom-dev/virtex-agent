#!/usr/bin/env bash
# install.sh base|full [--dry-run]: собрать cluster.toml и отдать virtax-install 0.1.18.
# full перезапускает control-узлы и освобождает воркеры: на одном сервере сначала остановить машины.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/run/lib.sh"

mode=${1:-}
dry=${2:-}
[[ -z $dry || $dry == --dry-run ]] || die "install.sh base|full [--dry-run]"
"$ROOT/deploy/render.sh" "$mode"
[[ -n $dry ]] || { need LAZARUS_CONTROL_SSH; need_cmd ssh tar; }

installer=$SECRETS/bin/virtax-install-$VIRTAX_VERSION
sha=36f63eda8b32c4a8466a4496db59e1fe8140e31deeaac90f904c1c2c4d36a663
if [[ ! -x $installer ]]; then
    [[ $(uname -sm) == "Linux x86_64" ]] || die "установщик закреплён только для Linux x86_64"
    need_cmd curl sha256sum
    mkdir -p "$SECRETS/bin"
    curl -fsSL -o "$installer.part" \
        "https://storage.googleapis.com/virtax-releases/releases/$VIRTAX_VERSION/virtax-install-linux-x86_64"
    sha256sum -c <<<"$sha  $installer.part" >/dev/null || die "контрольная сумма virtax-install не сошлась"
    chmod +x "$installer.part"
    mv "$installer.part" "$installer"
fi
"$installer" up "$ROOT/cluster.toml" --state "$STATE" ${dry:+"$dry"}
[[ -z $dry ]] || exit 0

# put_service УЗЕЛ ИМЯ КОМАНДА — deploy/ИМЯ.sh и deploy/lazarus-ИМЯ.service на узел; КОМАНДА запускает службу.
put_service() {
    local remote="set -eu
d=\$(mktemp -d); trap \"rm -rf \$d\" EXIT
tar -x -C \"\$d\"
sudo install -m 0755 \"\$d/$2.sh\" /usr/local/bin/lazarus-$2
sudo install -m 0644 \"\$d/lazarus-$2.service\" /etc/systemd/system/
sudo systemctl daemon-reload
$3"
    tar -c -C "$ROOT/deploy" "$2.sh" "lazarus-$2.service" | ssh_node "$1" "$remote"
}

# Обход зависшего Raft нужен и без сервисов lazarus, поэтому ставится в обоих режимах.
put_service control raft-watch 'sudo systemctl enable lazarus-raft-watch
sudo systemctl restart lazarus-raft-watch'

# Локальные копии слоёв после потери питания (ADR-0024). На одном сервере вместе с воркером теряет питание и пул — это
# не лечится. Без restart: вместе со службой остановился бы и virtax-storage.
if [[ $LAZARUS_LAYOUT == cluster ]]; then
    for node in $(workers); do
        put_service "$node" layers 'sudo systemctl enable --now lazarus-layers'
    done
fi
