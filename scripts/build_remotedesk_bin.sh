#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
OUT_BIN="${1:-$REPO_ROOT/apps/remote.desktop/bin/remotedesk-d}"
BUILDER_IMAGE="${REMOTEDESK_BUILDER_IMAGE:-local/plaidbox-remotedesk-builder:alpine3.22}"

case "$OUT_BIN" in
    /*) ;;
    *) OUT_BIN="$REPO_ROOT/$OUT_BIN" ;;
esac
case "$OUT_BIN" in
    "$REPO_ROOT"/*) ;;
    *) echo "Output path must be inside the repository: $OUT_BIN" >&2; exit 1 ;;
esac

OUT_REL="${OUT_BIN#$REPO_ROOT/}"
mkdir -p "$(dirname "$OUT_BIN")"

if ! docker image inspect "$BUILDER_IMAGE" >/dev/null 2>&1; then
    docker build --platform linux/amd64 -f "$REPO_ROOT/Dockerfile.remotedesk" -t "$BUILDER_IMAGE" "$REPO_ROOT"
fi

BUILD_SCRIPT=$(cat <<'SH'
set -eu
OUT_REL="$1"
OBJ_DIR="$(mktemp -d)"
trap 'rm -rf "$OBJ_DIR"' EXIT

CFLAGS="-std=c11 -O2 -Wall -Wextra -Werror -D_GNU_SOURCE -march=x86-64 -mtune=generic -fcf-protection=none -Isrc/remote_desktop"
OBJS=""

for name in crypto touch x11vnc_mgr rfb_client vnc_proxy web_server main; do
    obj="$OBJ_DIR/${name}.o"
    cc $CFLAGS -c "src/remote_desktop/${name}.c" -o "$obj"
    bad="$(objdump -d "$obj" | awk -F'\t' '
        NF >= 3 {
            insn = $3
            sub(/#.*/, "", insn)
            gsub(/<[^>]*>/, "", insn)
            if (insn ~ /(^|[^a-zA-Z0-9_])(vmov|vpxor|vpadd|vpmov|vzeroupper|vfmadd|ymm[0-9]*|zmm[0-9]*|tzcnt|lzcnt|shlx|shrx|sarx|mulx)/) {
                print $0
            }
        }
    ')"
    if [ -n "$bad" ]; then
        echo "ERROR: ${name}.o contains forbidden AVX/AVX2/BMI instructions (Intel Atom ice incompatible):" >&2
        printf '%s\n' "$bad" | head -n 10 >&2
        exit 1
    fi
    OBJS="$OBJS $obj"
done
echo "OBJ_ISA_AUDIT_PASS: 7 remote_desktop objects verified zero AVX/AVX2/BMI"

cc $CFLAGS $OBJS -o "/src/$OUT_REL" -static -pthread -ljpeg -lz -lm
strip --strip-unneeded "/src/$OUT_REL"
chmod 755 "/src/$OUT_REL"
SH
)

docker run --rm --platform linux/amd64 \
    -v "$REPO_ROOT:/src" \
    -w /src \
    "$BUILDER_IMAGE" \
    sh -eu -c "$BUILD_SCRIPT" _ "$OUT_REL"

file "$OUT_BIN"
ls -lh "$OUT_BIN"
echo "BUILT_REMOTE_DESKTOP_OK: $OUT_BIN"
