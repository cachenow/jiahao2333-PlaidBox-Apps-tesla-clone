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

docker run --rm --platform linux/amd64 \
    -v "$REPO_ROOT:/src" \
    -w /src \
    "$BUILDER_IMAGE" \
    sh -eu -c "
        cc -std=c11 -O2 -Wall -Wextra -Werror -D_GNU_SOURCE \\
            -march=x86-64 -mtune=generic -fcf-protection=none \\
            -Isrc/remote_desktop \\
            src/remote_desktop/crypto.c \\
            src/remote_desktop/touch.c \\
            src/remote_desktop/x11vnc_mgr.c \\
            src/remote_desktop/rfb_client.c \\
            src/remote_desktop/vnc_proxy.c \\
            src/remote_desktop/web_server.c \\
            src/remote_desktop/main.c \\
            -o /src/$OUT_REL -static -pthread -ljpeg -lz -lm
        strip --strip-unneeded /src/$OUT_REL
        chmod 755 /src/$OUT_REL
    "

file "$OUT_BIN"
ls -lh "$OUT_BIN"
echo "BUILT_REMOTE_DESKTOP_OK: $OUT_BIN"
