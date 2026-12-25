#!/usr/bin/env bash
# Шаблон cluster.toml + окружение -> cluster.toml в корне (в .gitignore).
# render.sh base — без сервисов lazarus (образов и секрета ещё нет); full — с ними.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/run/lib.sh"

mode=${1:-}
[[ $mode == base || $mode == full ]] || die "render.sh base|full"
need LAZARUS_LAYOUT
case $LAZARUS_LAYOUT in
    single) template=$ROOT/deploy/cluster-single.toml.example ;;
    cluster) template=$ROOT/deploy/cluster.toml.example ;;
    *) die "LAZARUS_LAYOUT: single или cluster, а не '$LAZARUS_LAYOUT'" ;;
esac

text=$(<"$template")
if [[ $mode == base ]]; then
    text=$(sed '/^# >>> services/,/^# <<< services/d' <<<"$text")
else
    LAZARUS_CA=${LAZARUS_CA:-$SECRETS/ca.pem}
    [[ -r $LAZARUS_CA ]] || die "LAZARUS_CA: нет файла $LAZARUS_CA (сначала just secrets)"
    [[ $(grep -c '^-----BEGIN CERTIFICATE-----' "$LAZARUS_CA") == 1 ]] ||
        die "LAZARUS_CA: в $LAZARUS_CA нужен ровно один сертификат"
    # Без строк BEGIN и END: по первому PEM в настройках узла virtax-install узнаёт свой кластер.
    # shellcheck disable=SC2034  # читается как ${!name} ниже
    LAZARUS_CA_BODY=$(sed -n '/^-----BEGIN CERTIFICATE/,/^-----END CERTIFICATE/{//!p}' "$LAZARUS_CA" | tr -d '\r\n')
    if [[ -z ${LAZARUS_STORE_ID:-} && -r $SECRETS/store-id ]]; then
        LAZARUS_STORE_ID=$(<"$SECRETS/store-id")
    fi
    [[ -n ${LAZARUS_STORE_ID:-} ]] || die "нет LAZARUS_STORE_ID: сначала just virtax-secrets"
fi

# shellcheck disable=SC2016
mapfile -t names < <(grep -v '^#' <<<"$text" | grep -o '\${[A-Z0-9_]*}' | tr -d '${}' | sort -u)
need "${names[@]}"
for name in "${names[@]}"; do
    value=${!name}
    value=${value//\\/\\\\}
    value=${value//\"/\\\"}
    value=${value//$'\n'/\\n}
    text=${text//"\${$name}"/"$value"}
done

umask 077
printf '%s\n' "$text" >"$ROOT/cluster.toml"
