#!/bin/sh
# layers.sh start|stop — служба воркера вокруг virtax-storage (deploy/lazarus-layers.service, ADR-0024). virtax 0.1.18
# пишет локальные копии слоёв без fsync: после потери питания они бывают с дырами. Без метки чистой остановки старт
# откладывает их, и слои читаются из пула.
set -eu
dir=${LAZARUS_LAYERS_DIR:-/var/lib/virtax/storage/layers}
mark=${LAZARUS_LAYERS_MARK:-/var/lib/virtax/lazarus-clean}

case $1 in
    start)
        # Службу поставили на живой воркер: копии под работающими машинами не трогаем. Старая метка неверна: копии
        # писали и после неё.
        if systemctl is-active --quiet virtax-storage; then
            rm -f "$mark"
            sync "${mark%/*}"
            exit 0
        fi
        if [ -e "$mark" ]; then
            rm "$mark"
            sync "${mark%/*}" # иначе следующая потеря питания сойдёт за чистую остановку
            exit 0
        fi
        [ -d "$dir" ] || exit 0
        rm -rf "$dir.unclean"
        mv "$dir" "$dir.unclean"
        mkdir -m 755 "$dir"
        sync "${dir%/*}"
        echo "воркер остановлен нечисто: локальные копии слоёв отложены в $dir.unclean, читаем из пула"
        ;;
    stop)
        sync # метка не должна лечь на диск раньше самих копий
        : >"$mark"
        sync "$mark" "${mark%/*}"
        ;;
esac
