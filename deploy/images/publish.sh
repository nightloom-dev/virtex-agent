#!/usr/bin/env bash
# Отправляет собранные образы в реестр. Только по прямой команде человека: сборка сама ничего не отправляет.
# Вход в реестр (docker login) — заранее.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/../run/lib.sh"

need LAZARUS_GUEST_IMAGE LAZARUS_HOST_IMAGE LAZARUS_DEMO_IMAGE
need_cmd docker
docker push "$LAZARUS_GUEST_IMAGE"
docker push "$LAZARUS_HOST_IMAGE"
docker push "$LAZARUS_DEMO_IMAGE"
