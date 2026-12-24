#!/bin/sh
# 默认只更新 /data 下的产物和缺失的配置。enable 仅安排下次开机试跑。
set -eu
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."

usage() {
    echo '用法: scripts/deploy.sh [--host root@192.168.0.1 | --adb [serial]]
         [--skip-build] [--with-mihomo] [--dry-run] [--monitor | --enable-takeover]'
}

host=root@192.168.0.1
transport=
serial=
build=1
with_mihomo=0
dry=0
action=upload
while [ "$#" -gt 0 ]; do
    case "$1" in
        --host)
            [ "$#" -ge 2 ] && [ -z "$transport" ] || { usage >&2; exit 2; }
            case "$2" in ''|-*) usage >&2; exit 2;; esac
            transport=ssh
            host=$2
            shift ;;
        --adb)
            [ -z "$transport" ] || { usage >&2; exit 2; }
            transport=adb
            case "${2:-}" in ''|-*) ;; *) serial=$2; shift;; esac ;;
        --skip-build) build=0 ;;
        --with-mihomo) with_mihomo=1 ;;
        --dry-run) dry=1 ;;
        --monitor|--enable-takeover)
            [ "$action" = upload ] || { usage >&2; exit 2; }
            action=$1 ;;
        --help|-h) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
    shift
done

base=/data/mu5250_spring
files='bin/mu5250d bin/mu5250-ui bin/mu5250-ctl bin/mu5250-qmi-cli bin/mu5250-bootctl lib/libmu5250_ipacm_shim.so bin/mu5250-boot'
if [ "$transport" = adb ]; then
    echo "ADB ${serial:-默认设备}"
else
    echo "SSH $host"
fi
if [ "$dry" = 1 ]; then
    [ "$build" = 0 ] || echo './scripts/build-release.sh'
    for file in $files; do
        echo "dist/${file##*/} -> $base/$file.tmp -> $base/$file"
    done
    echo '缺少 config.toml 时从 /data/vendor/wifi/hostapd-wlan2.conf 初始化'
    case "$action" in
        --monitor) echo 'mu5250d --mode monitor，检查 http://127.0.0.1:18080/api/health 后退出' ;;
        --enable-takeover) echo 'mu5250-bootctl enable，下一次重启试跑 once，健康后提升为 persistent' ;;
    esac
    exit 0
fi

if [ "$build" = 1 ]; then
    ./scripts/build-release.sh
fi
if [ "$with_mihomo" = 1 ]; then
    [ -s dist/mihomo ] || ./scripts/fetch-mihomo.sh
    files="$files bin/mihomo"
fi
for file in $files; do
    artifact=dist/${file##*/}
    case "$(file -b "$artifact")" in
        *ELF*ARM\ aarch64*statically\ linked*|*ELF*ARM\ aarch64*static-pie\ linked*) ;;
        *ELF*shared\ object*ARM\ aarch64*) [ "$file" = lib/libmu5250_ipacm_shim.so ] || exit 1 ;;
        *) echo "缺失或架构错误，$artifact" >&2; exit 1 ;;
    esac
done

device_adb() {
    if [ -n "$serial" ]; then
        adb -s "$serial" "$@"
    else
        adb "$@"
    fi
}
remote() {
    if [ "$transport" = adb ]; then
        _cmd="$(cat)"
        device_adb shell "$_cmd"
    else
        ssh -T "$host" sh -s
    fi
}

remote <<'PREPARE'
set -eu
umask 077
base=/data/mu5250_spring
mkdir -p "$base/bin" "$base/lib" "$base/state" "$base/proxy"
PREPARE

# 先完成全部上传，再逐个同目录替换，最后更新启动入口。
for file in $files; do
    artifact=dist/${file##*/}
    if [ "$transport" = adb ]; then
        device_adb push "$artifact" "$base/$file.tmp"
    else
        ssh "$host" "cat > '$base/$file.tmp'" < "$artifact"
    fi
done
if [ "$with_mihomo" = 1 ]; then
    for db in geoip.metadb geosite.dat country.mmdb; do
        [ -s "dist/proxy/$db" ] || continue
        if [ "$transport" = adb ]; then
            device_adb push "dist/proxy/$db" "$base/proxy/$db.tmp"
        else
            ssh "$host" "cat > '$base/proxy/$db.tmp'" < "dist/proxy/$db"
        fi
    done
fi
remote <<INSTALL
set -eu
cd "$base"
for file in $files; do
    test -s "\$file.tmp"
    chmod 755 "\$file.tmp"
done
for file in $files; do mv -f "\$file.tmp" "\$file"; done
if [ "$with_mihomo" = 1 ]; then
    for db in geoip.metadb geosite.dat country.mmdb; do
        [ -s "proxy/\$db.tmp" ] && mv -f "proxy/\$db.tmp" "proxy/\$db"
    done
fi
sync
if [ ! -e config.toml ]; then
    bin/mu5250-bootctl init-config
fi
INSTALL

case "$action" in
    --monitor)
        remote <<'MONITOR'
set -eu
umask 077
cd /data/mu5250_spring
socket=/tmp/.mu5250-monitor-$$.sock
bin/mu5250d --mode monitor --config "$PWD/config.toml" --socket "$socket" \
    --http-addr 127.0.0.1:18080 >state/monitor.log 2>&1 </dev/null &
pid=$!
cleanup() {
    kill -TERM "$pid" 2>/dev/null || :
    wait "$pid" 2>/dev/null || :
    rm -f "$socket"
}
trap cleanup 0
trap 'exit 1' HUP INT TERM
url=http://127.0.0.1:18080/api/health
i=0
while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 15 ]; do
    if [ -S "$socket" ]; then
        response=$(curl -fsS --max-time 2 "$url" 2>/dev/null || wget -T 2 -qO- "$url" 2>/dev/null || :)
        case "$response" in
            *'"mode":"monitor"'*'"ok":true'*|*'"ok":true'*'"mode":"monitor"'*)
                echo "$response"; exit 0 ;;
        esac
    fi
    i=$((i+1))
    sleep 1
done
echo 'monitor 健康检查失败，请检查 state/monitor.log' >&2
exit 1
MONITOR
        ;;
    --enable-takeover)
        remote <<'ENABLE'
set -eu
cd /data/mu5250_spring
bin/mu5250-bootctl enable
bin/mu5250-boot decide-boot --dry-run
bin/mu5250-bootctl status
ENABLE
        ;;
esac
