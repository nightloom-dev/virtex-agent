#!/usr/bin/env bash
# Образы lazarus-guest, lazarus-host и lazarus-demo. Первые два — из scratch и целиком статические: корень сервису virtax
# не меняет, и библиотеки брались бы из машины приложения. Имена образов — из окружения; в реестр не отправляет (это publish.sh).
# Нужны cargo, musl-gcc, make, curl, заголовки ядра, readelf и docker с buildx.
# shellcheck source=deploy/run/lib.sh
. "$(dirname "$0")/../run/lib.sh"

# Для агента (ADR-0012). Только legacy: nft-очередей в гостевом ядре virtax нет.
IPTABLES_VERSION=1.8.11
IPTABLES_SHA256=d87303d55ef8c92bcad4dd3f978b26d272013642b029425775f5bad1009fe7b2
TARGET=x86_64-unknown-linux-musl

need LAZARUS_GUEST_IMAGE LAZARUS_HOST_IMAGE LAZARUS_DEMO_IMAGE
# Воркер не берёт новый образ под старым тегом (проверено в эмуляции), поэтому тег — коммит.
for name in LAZARUS_GUEST_IMAGE LAZARUS_HOST_IMAGE LAZARUS_DEMO_IMAGE; do
    ref=${!name}
    [[ ${ref##*/} == *:* && $ref != *:latest ]] || die "$name: нужен свой тег, не latest (например, коммит)"
done
need_cmd cargo musl-gcc make curl sha256sum tar gcc readelf docker
docker buildx version >/dev/null || die "нет docker buildx"

out=$ROOT/target/images
mkdir -p "$out"
work=$(mktemp -d "$out/work-XXXXXX")
trap 'rm -rf "$work"' EXIT

IPTABLES_URL=https://www.netfilter.org/projects/iptables/files/iptables-$IPTABLES_VERSION.tar.xz
build_iptables() {
    local tar=$work/iptables.tar.xz src=$work/iptables-$IPTABLES_VERSION headers=$work/include
    curl -fsSL -o "$tar" "$IPTABLES_URL"
    sha256sum --quiet -c <<<"$IPTABLES_SHA256  $tar" || die "iptables: контрольная сумма исходников не совпала"
    tar -x -J -f "$tar" -C "$work"
    # musl-gcc не видит заголовков ядра; весь /usr/include ему давать нельзя — там glibc.
    mkdir "$headers"
    ln -s /usr/include/linux /usr/include/asm-generic "/usr/include/$(gcc -print-multiarch)/asm" "$headers/"
    (
        cd "$src"
        ./configure --host=x86_64-linux-musl CC=musl-gcc CFLAGS="-O2 -idirafter $headers" \
            --enable-static --disable-shared --disable-nftables --disable-devel --disable-libipq
        make -j"$(nproc)" LDFLAGS=-all-static
        strip iptables/xtables-legacy-multi
    ) >"$work/iptables.log" 2>&1 || { tail -n 30 "$work/iptables.log" >&2; die "iptables не собрался"; }
    mv "$src/COPYING" "$multi.COPYING"
    mv "$src/iptables/xtables-legacy-multi" "$multi"
}

multi=$out/xtables-legacy-multi-$IPTABLES_VERSION-${IPTABLES_SHA256:0:12}
[[ -x $multi && -f $multi.COPYING ]] || build_iptables

(cd "$ROOT" && cargo build --release --locked --target $TARGET --target-dir "$ROOT/target" \
    -p lazarus-guest -p lazarus-host)
bin=$ROOT/target/$TARGET/release

# Агент ищет iptables и ip6tables рядом с собой; программа выбирает себя по имени.
mkdir "$work/guest" "$work/host"
cp "$bin/lazarus-guest" "$work/guest/lazarus-guest"
cp "$multi" "$work/guest/iptables"
cp "$multi" "$work/guest/ip6tables"
cp "$bin/lazarus-host" "$work/host/lazarus-host"

for file in "$work"/guest/* "$work"/host/*; do
    elf=$(LC_ALL=C readelf -W -l -d "$file")
    [[ $elf != *INTERP* && $elf != *"(NEEDED)"* ]] || die "${file##*/}: есть динамические зависимости"
done

# iptables под GPL-2.0: вместе с бинарником отдаём текст лицензии и адрес исходников.
mkdir "$work/guest/licenses"
cp "$multi.COPYING" "$work/guest/licenses/iptables.COPYING"
printf 'iptables %s, GPL-2.0, без правок. Исходники: %s\nsha256: %s\nСборка: deploy/images/build.sh\n' \
    "$IPTABLES_VERSION" "$IPTABLES_URL" "$IPTABLES_SHA256" >"$work/guest/licenses/iptables.SOURCE"

for service in guest host; do
    name=LAZARUS_${service^^}_IMAGE
    printf 'FROM scratch\nCOPY . /\n' |
        docker buildx build --load --provenance=false --platform linux/amd64 -t "${!name}" -f - "$work/$service"
done
# Демо-машина — обычная Ubuntu с пакетами.
docker buildx build --load --provenance=false --platform linux/amd64 -t "$LAZARUS_DEMO_IMAGE" \
    "$ROOT/deploy/images/demo"
echo "образы собраны; проверить: just check-images, отправить в реестр: just publish"
