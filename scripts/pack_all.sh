#!/usr/bin/env bash
# Pack the seven default applications and any explicitly requested additions.
# Usage:
#   SIGN_KEY=~/plaidbox-keys/myrepo.key bash scripts/pack_all.sh [out_dir]
#   REPO_BASE_URL=https://repo.example.com/apps SIGN_KEY=... bash scripts/pack_all.sh dist
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
OUT_DIR="${1:-$REPO_ROOT/dist}"
PKGS_DIR="$OUT_DIR/pkgs"
mkdir -p "$PKGS_DIR"

export COPYFILE_DISABLE=1
SIGN_ARGS=()
if [ -n "${SIGN_KEY:-}" ]; then
    SIGN_ARGS=(--sign-key "$SIGN_KEY")
fi

apps=(tesla.toolbox sys.hud root.cockpit zerotier.one tailscale.vpn carplay.native remote.desktop)
if [[ "${INCLUDE_MOONLIGHT:-0}" == 1 ]]; then
    for name in moonlightd moonlight-core; do
        if [[ ! -s "$REPO_ROOT/apps/moonlight.stream/bin/$name" ]]; then
            echo "Missing $name. Run scripts/build_moonlight_bin.sh --fetch first." >&2
            exit 1
        fi
    done
    apps+=(moonlight.stream)
fi

if [[ ! -s "$REPO_ROOT/apps/remote.desktop/bin/remotedesk-d" ]]; then
    echo "Missing apps/remote.desktop/bin/remotedesk-d. Run scripts/build_remotedesk_bin.sh first." >&2
    exit 1
fi

for app in "${apps[@]}"; do
    echo "==> Packing $app..."
    python3 "$REPO_ROOT/sdk/tesla_app_sdk.py" pack "$REPO_ROOT/apps/$app" -o "$PKGS_DIR" "${SIGN_ARGS[@]+"${SIGN_ARGS[@]}"}"
done

if [ -n "${REPO_BASE_URL:-}" ]; then
    REPO_DIR="$OUT_DIR/repo"
    echo "==> Building TeslaRepoIndex v2 static repository -> $REPO_DIR..."
    python3 "$REPO_ROOT/sdk/tesla_app_sdk.py" repo-build "$PKGS_DIR" \
        -o "$REPO_DIR" \
        --repo-id "${REPO_ID:-plaidbox-apps}" \
        --repo-name "${REPO_NAME:-PlaidBox Apps}" \
        --maintainer "${REPO_MAINTAINER:-PlaidBox Community}" \
        --base-url "$REPO_BASE_URL" \
        "${SIGN_ARGS[@]+"${SIGN_ARGS[@]}"}"
    python3 "$REPO_ROOT/sdk/tesla_app_sdk.py" repo-report "$REPO_DIR/index.json" \
        -o "$OUT_DIR/REPO_COMPATIBILITY_REPORT_CN.md"
fi

ls -lh "$PKGS_DIR"
echo "PACK_ALL_OK: $PKGS_DIR"
