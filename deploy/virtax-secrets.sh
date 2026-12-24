#!/usr/bin/env bash
# Токен хоста -> хранилище секретов virtax `lazarus`, secret `host-token`; id хранилища -> .lazarus-state/store-id.
# Значение идёт через stdin, не через аргументы.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/run/lib.sh"

need VIRTAX_API VIRTAX_API_KEY
need_cmd vx jq
token=$SECRETS/host-token
[[ -s $token ]] || die "нет $token (сначала just secrets)"

stores=$(vx secret store list --json)
store=$(jq -r '[.stores[] | select(.name == "lazarus") | .id] | if length > 1 then error("два хранилища lazarus") else .[0] // "" end' <<<"$stores")
if [[ -z $store ]]; then
    created=$(vx secret store create --name lazarus --secret host-token=- --json <"$token")
    store=$(jq -er .id <<<"$created")
else
    vx secret set "$store/host-token" <"$token"
fi
printf '%s' "$store" >"$SECRETS/store-id"
