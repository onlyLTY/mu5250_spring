#!/bin/sh
# 下载官方 MetaCubeX/mihomo ARM64 静态二进制及 GeoIP/GeoSite 数据库到 dist/（不提交进 Git）。
set -eu
cd "$(dirname "$0")/.."

MIHOMO_VERSION="${MIHOMO_VERSION:-v1.19.35}"
FORCE=0
[ "${1:-}" = "--force" ] && FORCE=1

mkdir -p dist/proxy

fetch_file() {
    url="$1"
    dest="$2"
    if [ "$FORCE" = 0 ] && [ -s "$dest" ]; then
        echo "已存在，跳过: $dest"
        return 0
    fi
    echo "下载: $url -> $dest"
    tmp="${dest}.tmp"
    curl -fSL --retry 3 --connect-timeout 15 --max-time 300 -o "$tmp" "$url"
    mv -f "$tmp" "$dest"
}

if [ "$FORCE" = 1 ] || [ ! -s dist/mihomo ]; then
    url="https://github.com/MetaCubeX/mihomo/releases/download/${MIHOMO_VERSION}/mihomo-linux-arm64-${MIHOMO_VERSION}.gz"
    echo "下载: $url -> dist/mihomo"
    tmp_gz="dist/mihomo.gz.tmp"
    tmp_bin="dist/mihomo.tmp"
    curl -fSL --retry 3 --connect-timeout 15 --max-time 300 -o "$tmp_gz" "$url"
    gzip -dc "$tmp_gz" > "$tmp_bin"
    rm -f "$tmp_gz"
    chmod 755 "$tmp_bin"
    case "$(file -b "$tmp_bin")" in
        *ELF*ARM\ aarch64*) ;;
        *) rm -f "$tmp_bin"; echo "架构校验失败: dist/mihomo" >&2; exit 1 ;;
    esac
    mv -f "$tmp_bin" dist/mihomo
else
    echo "已存在，跳过: dist/mihomo"
fi

for db in geoip.metadb geosite.dat country.mmdb; do
    fetch_file "https://github.com/MetaCubeX/meta-rules-dat/releases/download/latest/${db}" "dist/proxy/${db}"
done

ls -lh dist/mihomo dist/proxy/
file dist/mihomo
