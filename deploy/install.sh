#!/usr/bin/env bash
# install.sh base|full [--dry-run]: собрать cluster.toml и отдать virtax-install 0.1.18.
# full перезапускает control-узлы и освобождает воркеры: на одном сервере сначала остановить машины.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/run/lib.sh"

mode=${1:-}
dry=${2:-}
[[ -z $dry || $dry == --dry-run ]] || die "install.sh base|full [--dry-run]"
"$ROOT/deploy/render.sh" "$mode"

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
