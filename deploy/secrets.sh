#!/usr/bin/env bash
# CA, сертификат контроллера на имя lazarus-ctrl и два токена (ADR-0014) в .lazarus-state/.
# Что уже есть — не перевыпускает.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/run/lib.sh"

need_cmd openssl
umask 077
mkdir -p "$SECRETS"
cd "$SECRETS" || die "нет $SECRETS"

newkey() { openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$1"; }

if [[ ! -s ca.pem ]]; then
    newkey ca.key
    openssl req -x509 -new -key ca.key -days 90 -subj "/CN=lazarus CA" \
        -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" -out ca.pem
    rm -f ctrl.pem
fi
if [[ ! -s ctrl.pem ]]; then
    newkey ctrl.key
    openssl req -new -key ctrl.key -subj "/CN=lazarus-ctrl" |
        openssl x509 -req -CA ca.pem -CAkey ca.key -days 90 -out ctrl.pem -extfile <(printf '%s\n' \
            "basicConstraints=critical,CA:FALSE" "keyUsage=critical,digitalSignature" \
            "extendedKeyUsage=serverAuth" "subjectAltName=DNS:lazarus-ctrl" "authorityKeyIdentifier=keyid")
fi
for token in host-token operator-token; do
    if [[ ! -s $token ]]; then
        value=$(openssl rand -hex 32)
        printf '%s' "$value" >"$token"
    fi
done
