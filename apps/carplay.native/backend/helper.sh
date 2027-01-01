#!/bin/bash
# PlaidBox Native CarPlay L4 Helper (Switch Center, Cleanup & Diagnostics)
set -euo pipefail
exec 6>&- 7>&- 8>&- 9>&- 2>/dev/null || true

ACT="${1:-status}"
SVC_DIR="/run/appstore/services/carplay.native"
DATA_DIR="/opt/games/var/Plugin.carplay.native"
INSTALLED_FILE="/opt/games/usr/appstore/state/installed.json"

case "$ACT" in
  auth-token)
    if [ -f "$INSTALLED_FILE" ]; then
        /bin/cat "$INSTALLED_FILE" | /usr/bin/jq -r '."carplay.native".bridge_token // ""' 2>/dev/null || true
    fi
    ;;
  status)
    if curl -fsS --max-time 2 http://127.0.0.1:49530/api/status 2>/dev/null; then
        exit 0
    fi
    printf '{"ok":false,"running":false,"data_dir":"%s"}\n' "$DATA_DIR"
    ;;
  on-stop|on-uninstall|disable|stop)
    if [ -f "$SVC_DIR/service.pid" ]; then
        pid="$(cat "$SVC_DIR/service.pid" 2>/dev/null || true)"
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            kill -TERM -- "-$pid" 2>/dev/null || true
            kill -TERM "$pid" 2>/dev/null || true
            for _ in 1 2 3 4 5 6 7 8 9 10; do
                kill -0 "$pid" 2>/dev/null || break
                sleep 0.15
            done
            if kill -0 "$pid" 2>/dev/null; then
                kill -KILL -- "-$pid" 2>/dev/null || true
                kill -KILL "$pid" 2>/dev/null || true
            fi
        fi
    fi
    killall -TERM carplay-d 2>/dev/null || true
    sleep 0.2
    killall -KILL carplay-d 2>/dev/null || true
    if [ -d /sys/class/net/ve-cp0 ]; then
        /sbin/ip link set dev ve-cp0 down 2>/dev/null || true
        /usr/sbin/iw dev ve-cp0 set type __ap 2>/dev/null || true
        /usr/sbin/iw dev ve-cp0 del 2>/dev/null || true
    fi
    rm -f /run/appstore/bt-s3-suspended
    if [ "$ACT" = "on-uninstall" ] || [ "$ACT" = "disable" ]; then
        if [ -x /run/appstore/bin/carplay-d ]; then
            /run/appstore/bin/carplay-d --bt-rollback 2>/dev/null || true
        else
            _had_bt_mount=0
            for _t in /usr/bin/bt-power-mcu /usr/bin/bt-power-tcu /usr/bin/bt-type; do
                for _i in 1 2 3 4 5; do
                    grep -qs " $_t " /proc/mounts 2>/dev/null || break
                    _had_bt_mount=1
                    /bin/umount -l "$_t" 2>/dev/null || true
                    sleep 0.1
                done
            done
            rm -f /run/appstore/bt-type-bluez /run/appstore/bt-power-mcu-bluez /run/appstore/bt-power-tcu-bluez /run/appstore/front-bt.complain.profile /run/appstore/front-bt.xpin
            _stopped_btd=0
            if [ -f /var/lib/btd/.plaidbox-synergy-bt_devices.xml ]; then
                /sbin/sv stop btd >/dev/null 2>&1 || true
                _stopped_btd=1
                if [ ! -f /var/lib/btd/bt_devices.xml ]; then
                    mv -n /var/lib/btd/.plaidbox-synergy-bt_devices.xml /var/lib/btd/bt_devices.xml 2>/dev/null || true
                elif grep -qs 'X_CYPRESS_COM_BluetoothAdapter' /var/lib/btd/bt_devices.xml 2>/dev/null; then
                    mv -f /var/lib/btd/bt_devices.xml /var/lib/btd/.plaidbox-lgit-bt_devices.xml 2>/dev/null || true
                    mv -n /var/lib/btd/.plaidbox-synergy-bt_devices.xml /var/lib/btd/bt_devices.xml 2>/dev/null || true
                elif tr '\r\n' '  ' < /var/lib/btd/bt_devices.xml 2>/dev/null | grep -Eq '^[[:space:]]*(<\?xml[^?]*\?>[[:space:]]*)?<bt_devices([[:space:]][^>]*)?(/>|>[[:space:]]*</bt_devices>)[[:space:]]*$'; then
                    mv -f /var/lib/btd/bt_devices.xml /var/lib/btd/.plaidbox-empty-synergy-bt_devices.xml 2>/dev/null || true
                    mv -n /var/lib/btd/.plaidbox-synergy-bt_devices.xml /var/lib/btd/bt_devices.xml 2>/dev/null || true
                fi
            fi
            if [ "$_had_bt_mount" = "1" ]; then
                if [ -d /sys/bus/platform/devices/TCU0001:00 ]; then
                    /sbin/sv restart btd >/dev/null 2>&1 || /sbin/sv start btd >/dev/null 2>&1 || true
                    /sbin/sv restart qtcar-bluetooth >/dev/null 2>&1 || true
                else
                    [ "$_stopped_btd" = "1" ] && (/sbin/sv start btd >/dev/null 2>&1 || true)
                    /usr/bin/bt-power cycle >/dev/null 2>&1 || true
                    /sbin/sv start qtcar-bluetooth >/dev/null 2>&1 || true
                fi
            elif [ "$_stopped_btd" = "1" ]; then
                /sbin/sv start btd >/dev/null 2>&1 || true
            fi
        fi
    fi
    rm -f /run/appstore/statusbar/carplay.native.json "$SVC_DIR/heartbeat.json"
    echo '{"ok":true,"action":"stopped"}'
    ;;
  restart)
    curl -fsS --max-time 4 -X POST -H 'Content-Type: application/json' -d '{"action":"restart"}' http://127.0.0.1:49530/api/control 2>/dev/null || true
    ;;
  diagnostic-ping)
    echo "[helper] carplay.native v1.0.22 uid=$(id -u) host=$(hostname) time=$(date -Iseconds)"
    ;;
  *)
    echo '{"ok":false,"error":"unknown action"}'
    exit 1
    ;;
esac
