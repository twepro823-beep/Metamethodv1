#!/usr/bin/env bash
# Compila o Mocktail direto da fonte (tag `continuous`), sem instalar nada no
# sistema: o binário fica em $MOCKTAIL_DIR/build/mocktail e é aberto por
# scripts/abrir_mocktail_local.sh.
#
# Por que não usar o pacote: o /usr/bin/mocktail é a 1.0.5, e queremos comparar
# o `continuous` de upstream (o "arrumado") com ele sem mexer no que está
# instalado.
#
# Uso:
#   tools/build_mocktail_local.sh              # clona (se preciso) e compila
#   tools/build_mocktail_local.sh --reconfig   # refaz o cmake e compila
#   tools/build_mocktail_local.sh --clean      # apaga a árvore e começa do zero
#
# Variáveis:
#   MOCKTAIL_DIR   onde fica a fonte/build (default: /tmp/op/mocktail-src)
#   MOCKTAIL_TAG   tag a compilar (default: continuous)
#   JOBS           paralelismo do make (default: nproc)
#
# Duas diferenças em relação ao PKGBUILD do AUR, ambas por causa do sistema:
#   * Unix Makefiles em vez de Ninja (o Ninja não está instalado aqui);
#   * o `add_subdirectory(third_party/Vulkan-Headers ...)` é trocado por
#     find_package(VulkanHeaders), que é o mesmo patch que o PKGBUILD aplica.
set -euo pipefail

DIR="${MOCKTAIL_DIR:-/tmp/op/mocktail-src}"
TAG="${MOCKTAIL_TAG:-continuous}"
JOBS="${JOBS:-$(nproc)}"
URL="https://github.com/komaruworld/mocktail.git"

reconfig=0
for arg in "$@"; do
    case "$arg" in
        --reconfig) reconfig=1 ;;
        --clean)    rm -rf "$DIR"; reconfig=1 ;;
        *) echo "argumento desconhecido: $arg" >&2; exit 2 ;;
    esac
done

if ! [ -d "$DIR/.git" ]; then
    echo "clonando $URL ($TAG) em $DIR"
    mkdir -p "$(dirname "$DIR")"
    git clone --depth 1 --branch "$TAG" "$URL" "$DIR"
else
    echo "usando fonte existente em $DIR ($(git -C "$DIR" log -1 --format='%h %s'))"
fi

# O patch do PKGBUILD: os headers Vulkan vêm do pacote do sistema.
if grep -q 'add_subdirectory(third_party/Vulkan-Headers' "$DIR/CMakeLists.txt"; then
    sed -i 's|add_subdirectory(third_party/Vulkan-Headers EXCLUDE_FROM_ALL)|find_package(VulkanHeaders CONFIG REQUIRED)|' \
        "$DIR/CMakeLists.txt"
fi

if [ "$reconfig" -eq 1 ] || ! [ -f "$DIR/build/CMakeCache.txt" ]; then
    cmake -S "$DIR" -B "$DIR/build" -G "Unix Makefiles" \
        -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_INSTALL_PREFIX=/usr \
        -DCMAKE_INSTALL_LIBDIR=lib \
        -DMOCKTAIL_DEFAULT_COMPATIBILITY_MANIFEST=/usr/share/mocktail/metadata/roblox_compatibility.json \
        -DMOCKTAIL_DEFAULT_SIGNING_TRUST_MANIFEST=/usr/share/mocktail/metadata/roblox_signing_certificates.json \
        -DMOCKTAIL_ENABLE_UPSTREAM_JNIVM=OFF \
        -DBUILD_TESTING=OFF
fi

make -C "$DIR/build" -j"$JOBS"

echo
echo "binário: $DIR/build/mocktail"
echo "abrir:   scripts/abrir_mocktail_local.sh"
