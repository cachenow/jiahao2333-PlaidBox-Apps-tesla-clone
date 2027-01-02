#!/bin/bash
exec 6>&- 7>&- 8>&- 9>&- 2>/dev/null || true
set -euo pipefail
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:${PATH:-}"

# Pure-pipe jq wrapper for Tesla OS AppArmor (`usr.bin.jq` pure-pipe confinement)
jq() {
    local args=() files=() filter_seen=0 has_null_in=0
    while [ $# -gt 0 ]; do
        if [ "$filter_seen" -eq 0 ]; then
            case "$1" in
                --arg|--argjson) args+=("$1" "${2:-}" "${3:-}"); shift 3 || break ;;
                --indent)        args+=("$1" "${2:-}"); shift 2 || break ;;
                --null-input)    has_null_in=1; args+=("$1"); shift ;;
                --) shift; if [ $# -gt 0 ]; then args+=("$1"); filter_seen=1; shift; fi; while [ $# -gt 0 ]; do files+=("$1"); shift; done; break ;;
                -?*) case "$1" in *n*) has_null_in=1 ;; esac; args+=("$1"); shift ;;
                *)   args+=("$1"); filter_seen=1; shift ;;
            esac
        else
            files+=("$1"); shift
        fi
    done
    local rc=0
    if [ "${#files[@]}" -gt 0 ]; then
        local f
        for f in "${files[@]}"; do
            if [ ! -r "$f" ]; then echo "jq: error: Could not open file $f" >&2; return 2; fi
        done
        if [ "${#files[@]}" -eq 1 ]; then
            if /bin/cat -- "${files[0]}" | /usr/bin/jq "${args[@]}" 9>&- | /bin/cat; then rc=0; else rc="${PIPESTATUS[1]:-1}"; [ "$rc" -ne 0 ] || rc=1; fi
        else
            if { for f in "${files[@]}"; do /bin/cat -- "$f"; printf '\n'; done; } | /usr/bin/jq "${args[@]}" 9>&- | /bin/cat; then rc=0; else rc="${PIPESTATUS[1]:-1}"; [ "$rc" -ne 0 ] || rc=1; fi
        fi
    elif [ "$has_null_in" -eq 1 ]; then
        if printf '' | /usr/bin/jq "${args[@]}" 9>&- | /bin/cat; then rc=0; else rc="${PIPESTATUS[1]:-1}"; [ "$rc" -ne 0 ] || rc=1; fi
    else
        if /bin/cat | /usr/bin/jq "${args[@]}" 9>&- | /bin/cat; then rc=0; else rc="${PIPESTATUS[1]:-1}"; [ "$rc" -ne 0 ] || rc=1; fi
    fi
    return "$rc"
}

APP_ID="remote.desktop"
SVC_DIR="/run/appstore/services/${APP_ID}"
DATA_DIR="/opt/games/var/Plugin.${APP_ID}"
INSTALLED_FILE="/opt/games/usr/appstore/state/installed.json"
FW_RECORD="${SVC_DIR}/fw_rules.txt"
SB_FILE="/run/appstore/statusbar/${APP_ID}.json"
CTRL_URL="http://127.0.0.1:49560"

ctrl_token() {
    if [ -f "$INSTALLED_FILE" ]; then
        jq -r '."remote.desktop".bridge_token // ""' "$INSTALLED_FILE" 2>/dev/null || true
    fi
}

ctrl_request() {
    local method="$1" path="$2" body="${3:-}" token
    token="$(ctrl_token)"
    [ -n "$token" ] || { echo '{"ok":false,"message":"missing bridge token"}'; return 1; }
    if [ -n "$body" ]; then
        curl -fsS --http1.1 --connect-timeout 2 --max-time 8 \
            -X "$method" -H "Content-Type: application/json" -H "X-Auth-Token: $token" \
            --data-binary "$body" "${CTRL_URL}${path}"
    else
        curl -fsS --http1.1 --connect-timeout 2 --max-time 8 \
            -X "$method" -H "Content-Type: application/json" -H "X-Auth-Token: $token" \
            "${CTRL_URL}${path}"
    fi
}

remove_fw() {
    command -v iptables >/dev/null 2>&1 || return 0
    if [ -f "$FW_RECORD" ]; then
        while IFS= read -r rule; do
            [ -n "$rule" ] || continue
            # shellcheck disable=SC2086
            while iptables -D INPUT $rule 2>/dev/null; do :; done
        done < "$FW_RECORD"
        rm -f "$FW_RECORD"
    fi
    local nums
    nums="$(iptables -L INPUT --line-numbers -n 2>/dev/null | awk '/plaidbox-remote-desktop/{print $1}' | sort -rn || true)"
    for n in $nums; do
        iptables -D INPUT "$n" 2>/dev/null || true
    done
}

apply_fw() {
    command -v iptables >/dev/null 2>&1 || return 0
    remove_fw
    local web_port=6080 vnc_port=5900 vnc_en="true"
    if [ -f "$DATA_DIR/config.json" ]; then
        web_port="$(jq -r '.web_port // 6080' "$DATA_DIR/config.json" 2>/dev/null || echo 6080)"
        vnc_port="$(jq -r '.vnc_port // 5900' "$DATA_DIR/config.json" 2>/dev/null || echo 5900)"
        vnc_en="$(jq -r 'if .vnc_enabled == false then "false" else "true" end' "$DATA_DIR/config.json" 2>/dev/null || echo true)"
    fi
    local ports="$web_port"
    if [ "$vnc_en" = "true" ] && [ "${vnc_port:-0}" -gt 0 ]; then
        ports="$ports $vnc_port"
    fi
    mkdir -p "$SVC_DIR"
    : > "$FW_RECORD"
    for p in $ports; do
        for iface in lo wlan+ tailscale+ zt+; do
            local spec="-i ${iface} -p tcp --dport ${p} -j ACCEPT"
            local cspec="-i ${iface} -p tcp --dport ${p} -m comment --comment plaidbox-remote-desktop -j ACCEPT"
            if iptables -C INPUT -i "$iface" -p tcp --dport "$p" -m comment --comment "plaidbox-remote-desktop" -j ACCEPT 2>/dev/null; then
                printf '%s\n' "$cspec" >> "$FW_RECORD"
            elif iptables -I INPUT 1 -i "$iface" -p tcp --dport "$p" -m comment --comment "plaidbox-remote-desktop" -j ACCEPT 2>/dev/null; then
                printf '%s\n' "$cspec" >> "$FW_RECORD"
            elif iptables -C INPUT -i "$iface" -p tcp --dport "$p" -j ACCEPT 2>/dev/null; then
                printf '%s\n' "$spec" >> "$FW_RECORD"
            elif iptables -I INPUT 1 -i "$iface" -p tcp --dport "$p" -j ACCEPT 2>/dev/null; then
                printf '%s\n' "$spec" >> "$FW_RECORD"
            fi
        done
    done
}

release_display_keepalive() {
    if [ -x /usr/local/bin/sdv ]; then
        if command -v timeout >/dev/null 2>&1; then
            timeout 3 /usr/local/bin/sdv GUI_fullScreenAppMode false >/dev/null 2>&1 || true
            timeout 3 /usr/local/bin/sdv GUI_enableDisplayKeepAlive false >/dev/null 2>&1 || true
        else
            /usr/local/bin/sdv GUI_fullScreenAppMode false >/dev/null 2>&1 || true
            /usr/local/bin/sdv GUI_enableDisplayKeepAlive false >/dev/null 2>&1 || true
        fi
    fi
}

case "${1:-}" in
    auth-token)
        if [ -f "$INSTALLED_FILE" ]; then
            jq -r '."remote.desktop".bridge_token // ""' "$INSTALLED_FILE" 2>/dev/null || true
        fi
        ;;
    info)
        tok=""
        if [ -f "$INSTALLED_FILE" ]; then
            tok="$(jq -r '."remote.desktop".bridge_token // ""' "$INSTALLED_FILE" 2>/dev/null || true)"
        fi
        ips_json="[]"
        if command -v ip >/dev/null 2>&1; then
            ips_json="$(ip -4 -o addr show 2>/dev/null | awk '
                {
                    iface=$2; addr=$4; sub(/\/.*/, "", addr);
                    if (iface ~ /^wlan/)       label="Wi-Fi";
                    else if (iface ~ /^tailscale/) label="Tailscale";
                    else if (iface ~ /^zt/)    label="ZeroTier";
                    else next;
                    print iface "|" addr "|" label;
                }
            ' | jq -R -s '
                split("\n") | map(select(length > 0) | split("|") | {iface:.[0], ip:.[1], label:.[2]})
            ' 2>/dev/null || echo '[]')"
        fi
        svc_running="false"
        if [ -f "$SVC_DIR/heartbeat.json" ]; then
            pid="$(jq -r '.pid // 0' "$SVC_DIR/heartbeat.json" 2>/dev/null || echo 0)"
            if [ "${pid:-0}" -gt 0 ] && kill -0 "$pid" 2>/dev/null; then
                svc_running="true"
            fi
        fi
        x11vnc_ok="false"
        [ -x /usr/bin/x11vnc ] && x11vnc_ok="true"
        fw_ver="$(cat /etc/customer-version 2>/dev/null | tr -d ' \r\n' || echo '')"
        jq -n --arg tok "$tok" --argjson ips "$ips_json" \
              --argjson running "$svc_running" --argjson x11vnc "$x11vnc_ok" \
              --arg fw "$fw_ver" \
              '{ok:true, token:$tok, ips:$ips, service_running:$running, x11vnc_present:$x11vnc, fw:$fw}'
        ;;
    refresh-fw)
        apply_fw
        echo '{"ok":true}'
        ;;
    ctrl-status)
        ctrl_request GET /api/ctrl/status
        ;;
    ctrl-config)
        [ -n "${2:-}" ] || { echo '{"ok":false,"message":"missing config payload"}'; exit 1; }
        body="$(printf '%s' "$2" | base64 -d 2>/dev/null)" || { echo '{"ok":false,"message":"invalid config payload"}'; exit 1; }
        ctrl_request POST /api/ctrl/config "$body"
        ;;
    ctrl-rotate-pin)
        ctrl_request POST /api/ctrl/rotate-pin '{}'
        ;;
    ctrl-kick-all)
        ctrl_request POST /api/ctrl/kick-all '{}'
        ;;
    on-stop|on-uninstall)
        if [ -f "$SVC_DIR/service.pid" ]; then
            pid="$(tr -dc '0-9' < "$SVC_DIR/service.pid" 2>/dev/null || true)"
            if [ -n "$pid" ] && [ "$pid" -gt 1 ] && [ "$pid" -ne "$$" ] && kill -0 "$pid" 2>/dev/null; then
                self_pgid="$(ps -o pgid= -p "$$" 2>/dev/null | tr -dc '0-9' || true)"
                target_pgid="$(ps -o pgid= -p "$pid" 2>/dev/null | tr -dc '0-9' || true)"
                if [ -n "$target_pgid" ] && [ "$target_pgid" = "$pid" ] && [ "$target_pgid" != "$self_pgid" ]; then
                    kill -TERM -- "-$pid" 2>/dev/null || true
                else
                    kill -TERM "$pid" 2>/dev/null || true
                fi
                for _ in 1 2 3 4 5 6 7 8 9 10; do
                    kill -0 "$pid" 2>/dev/null || break
                    sleep 0.15
                done
                if kill -0 "$pid" 2>/dev/null; then
                    if [ -n "$target_pgid" ] && [ "$target_pgid" = "$pid" ] && [ "$target_pgid" != "$self_pgid" ]; then
                        kill -KILL -- "-$pid" 2>/dev/null || true
                    else
                        kill -KILL "$pid" 2>/dev/null || true
                    fi
                fi
            fi
        fi
        killall -TERM remotedesk-d 2>/dev/null || true
        pkill -f 'x11vnc.*-localhost.*-rfbport' 2>/dev/null || true
        sleep 0.1
        killall -KILL remotedesk-d 2>/dev/null || true
        release_display_keepalive
        remove_fw
        rm -f "$SVC_DIR/service.pid" "$SVC_DIR/heartbeat.json" "$SVC_DIR/remotedesk-d" "$SVC_DIR/x11vnc.log" "$SVC_DIR/remotedesk.log" "$SB_FILE"
        echo "[${APP_ID}] cleaned up (${1})"
        ;;
    *)
        echo '{"ok":false,"message":"usage: helper.sh {auth-token|info|refresh-fw|on-stop|on-uninstall}"}'
        ;;
esac
