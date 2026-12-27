#!/usr/bin/env bash
# Ставит lazarus-ctrl на control-узел: бинарник, сертификат, окружение и systemd-юнит.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/run/lib.sh"

need LAZARUS_LAYOUT LAZARUS_CONTROL_SSH LAZARUS_CONTROL_AT LAZARUS_CTRL_BIN VIRTAX_API_KEY
# Один сервер: в Cluster/Nodes у воркера адрес, выданный установщиком, а не адрес сервера, и контроллеру нужна таблица.
case $LAZARUS_LAYOUT in
    single) worker_addrs=worker-0=$LAZARUS_CONTROL_AT ;;
    cluster) worker_addrs= ;;
    *) die "LAZARUS_LAYOUT: single или cluster, а не '$LAZARUS_LAYOUT'" ;;
esac
need_cmd ssh tar
[[ -x $LAZARUS_CTRL_BIN ]] || die "LAZARUS_CTRL_BIN: нет исполняемого файла $LAZARUS_CTRL_BIN"
for file in ctrl.pem ctrl.key host-token operator-token; do
    [[ -s $SECRETS/$file ]] || die "нет $SECRETS/$file (сначала just secrets)"
done

umask 077
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cp "$LAZARUS_CTRL_BIN" "$stage/lazarus-ctrl"
cp "$SECRETS/ctrl.pem" "$SECRETS/ctrl.key" "$ROOT/deploy/lazarus-ctrl.service" "$stage/"
host=$(<"$SECRETS/host-token")
operator=$(<"$SECRETS/operator-token")
# Контроллер ходит в API с control-узла: VIRTAX_API оператора (туннель, внешний адрес) оттуда не годится.
printf '%s\n' "VIRTAX_API=$LAZARUS_CONTROL_AT" "LAZARUS_WORKER_ADDRS=$worker_addrs" "VIRTAX_API_KEY=$VIRTAX_API_KEY" \
    "LAZARUS_TLS_CERT=/etc/lazarus/ctrl.pem" "LAZARUS_TLS_KEY=/etc/lazarus/ctrl.key" \
    "LAZARUS_HOST_TOKEN=$host" "LAZARUS_OPERATOR_TOKEN=$operator" >"$stage/ctrl.env"
# Настройки по желанию: не задана — строки нет, и контроллер берёт своё значение. Разбирает их он.
for name in LAZARUS_WINDOW_MS LAZARUS_MERGE_MS LAZARUS_RELOCATE_EPOCHS; do
    [[ -z ${!name:-} ]] || echo "$name=${!name}" >>"$stage/ctrl.env"
done

# shellcheck disable=SC2016
remote='set -eu
d=$(mktemp -d); trap "rm -rf $d" EXIT
tar -x -C "$d"
id lazarus >/dev/null 2>&1 || sudo useradd --system --no-create-home lazarus
sudo install -d -m 0750 -g lazarus /etc/lazarus
sudo install -m 0755 "$d/lazarus-ctrl" /usr/local/bin/lazarus-ctrl
sudo install -m 0640 -g lazarus "$d/ctrl.pem" "$d/ctrl.key" /etc/lazarus/
sudo install -m 0600 "$d/ctrl.env" /etc/lazarus/ctrl.env
sudo install -m 0644 "$d/lazarus-ctrl.service" /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable lazarus-ctrl
sudo systemctl restart lazarus-ctrl'
tar -c -C "$stage" . | ssh_node control "$remote"
