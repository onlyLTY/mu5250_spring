# MU5250 实机插线验收清单（Deployment Checklist）

本清单面向 **ZTE MU5250 / U60 Pro（基线固件 `BD_CNMU5250V1.0.0B31`）**，按**从只读到软接管、从基础功能到还原演练**的顺序编写，所有命令均可直接复制执行。

> **约定**
> - `[宿主机]` 表示在开发机终端执行（仓库根目录 `/Users/onlylty/code/mu5250_spring`）。
> - `[设备端]` 表示已通过 `ssh root@192.168.0.1` 或 `adb shell` 登录到 MU5250 后执行。
> - 若通过 USB ADB 接入而非 SSH，请将 `./scripts/deploy.sh` 中的默认参数替换为 `--adb`（或 `--adb <serial>`）。

---

## 阶段 1：宿主机构建与设备连通性检查

### 1.1 构建并校验 AArch64 产物

```sh
# [宿主机] 运行单元测试并构建 Release 产物
cargo test --workspace
./scripts/build-release.sh
ls -lh dist/
```

- [ ] `cargo test --workspace` 全绿通过。
- [ ] `dist/` 下共生成 7 个文件：`mu5250-boot`、`mu5250-bootctl`、`mu5250-ctl`、`mu5250-qmi-cli`、`mu5250-ui`、`mu5250d`（均为 `ARM aarch64, statically linked`）与 `libmu5250_ipacm_shim.so`（`ARM aarch64, shared object`），总体积约 11.6 MiB。

### 1.2 验证设备连通性与原厂基线环境

```sh
# [宿主机] 检查 SSH（或改用 adb devices && adb shell ...）
ssh root@192.168.0.1 '
  uname -a
  df -h /data
  ls -l /etc/rc.common /data/vendor/wifi/hostapd-wlan2.conf /usr/bin/ipacm /usr/sbin/hostapd
  grep -E "^[[:space:]]*gpio-?93[[:space:]:]" /sys/kernel/debug/gpio || true
'
```

- [ ] 可正常以 `root` 登录设备（SSH 或 ADB）。
- [ ] `/data` 剩余空间充足（建议 ≥ 100 MiB）。
- [ ] `/etc/rc.common`、`/data/vendor/wifi/hostapd-wlan2.conf`、`/usr/bin/ipacm`、`/usr/sbin/hostapd` 均存在。
- [ ] （可选）检查原厂进程数与内存基线，便于阶段 4 对比：
  ```sh
  # [设备端] 记录原厂基线
  free -m
  ps | wc -l
  ```

---

## 阶段 2：非侵入 `monitor` 模式验收（QMI / eSIM / UI / Web）

此阶段**不修改 `/etc/rc.common`**，不中断原厂业务。

### 2.1 部署产物并执行自动健康探测

```sh
# [宿主机] 干跑预览后正式部署并跑 monitor 健康检查（已构建可加 --skip-build）
./scripts/deploy.sh --skip-build --dry-run --monitor
./scripts/deploy.sh --skip-build --monitor
# 若使用 ADB：
# ./scripts/deploy.sh --adb --skip-build --monitor
```

- [ ] 输出包含 `"ok":true` 与 `"mode":"monitor"`，脚本退出码为 `0`，临时进程和套接字已清理。
- [ ] 设备端已生成 `/data/mu5250_spring/config.toml`（且权限 `0600`），并已自动从原厂 `hostapd-wlan2.conf` 迁移 SSID 与口令：
  ```sh
  # [设备端]
  ls -la /data/mu5250_spring/ /data/mu5250_spring/bin/ /data/mu5250_spring/lib/
  /data/mu5250_spring/bin/mu5250-bootctl status
  ```
  - 确认 `hook_installed=false`、`boot_mode=stock`、`running_mode=stock`。

### 2.2 QMI 与 eSIM 只读链路验收

```sh
# [设备端]
export PATH="/data/mu5250_spring/bin:$PATH"

mu5250-qmi-cli info
mu5250-qmi-cli signal
mu5250-qmi-cli band
mu5250-qmi-cli wda-check
mu5250-qmi-cli sim-status
mu5250-qmi-cli sms-list

# 按实际插卡槽位（1 为外插，2 为内置 eUICC）读取 eUICC 信息与 Profile 列表
mu5250-qmi-cli euicc-info 2
mu5250-qmi-cli euicc-profiles 2
mu5250-qmi-cli euicc-notifications 2
```

- [ ] `info` 返回设备型号/IMEI，`signal` / `band` 返回有效 RSRP/RSRQ/SINR 与频段/载波信息。
- [ ] `wda-check` 返回 `raw-ip` + `QMAPv5` 数据格式。
- [ ] `sim-status` 正确识别双卡槽与活跃槽位。
- [ ] `euicc-info` / `euicc-profiles` 正确返回 EID、NVM 剩余空间及 Profile 列表（若 Slot 1 插有外插 eSIM 可同样测 `1`）。
- [ ] Slot 1 插普通实体 USIM 时，`mu5250-qmi-cli euicc-info 1` 提示 `not_euicc` 和未检测到 ISD-R 应用。

### 2.3 小屏离屏渲染压测验收

```sh
# [设备端] 不抢占原厂屏幕，纯内存 60 帧全屏软件渲染压测
/data/mu5250_spring/bin/mu5250-ui --bench
```

- [ ] 输出类似 `320x480 RGB565, 60 full frames (6 screens): mean ... ms, p95 ... ms, max ... ms, ... fps`，确认帧耗时满足 60fps 交互预算（典型 mean < 16.7 ms）。

### 2.4 `monitor` 模式 Web UI 与 IPC 验收

```sh
# [设备端] 前台启动只读监测模式（使用 18080 端口避开原厂 80）
/data/mu5250_spring/bin/mu5250d --mode monitor \
  --config /data/mu5250_spring/config.toml \
  --socket /tmp/mu5250-monitor.sock \
  --http-addr 127.0.0.1:18080
```

另开宿主机终端验证本地 IPC 与 Web 控制台：

```sh
# [宿主机] 终端 A：校验 IPC 状态快照
ssh root@192.168.0.1 '/data/mu5250_spring/bin/mu5250-ctl --socket /tmp/mu5250-monitor.sock status'

# [宿主机] 终端 B：建立端口转发后用浏览器打开 http://127.0.0.1:18080/
ssh -N -L 18080:127.0.0.1:18080 root@192.168.0.1
```

- [ ] 浏览器访问 `http://127.0.0.1:18080/` 正常加载登录框，使用初始口令 `mu5250` 可成功登录。
- [ ] 右上角状态徽章显示 `Stock · 监测` 且 WebSocket 指示灯为在线，信号、速率、电池、温区、eSIM 卡片均有数据。
- [ ] 对照设备端的 `ip addr show dev rmnet_data0`，确认快照和 Web 中的 WAN 地址与 `scope global` 一致。仅有 IPv4 或仅有 IPv6 时均显示已连接。
- [ ] 对照 `iw dev wlan2 info` 或 `iw dev wlan0 info`，确认热点名称、信道及带宽与 Web 显示一致。双频同时开启时优先显示 `wlan2`。
- [ ] 验证防 DNS Rebinding 生效（非法 `Host` 头被拒）：
  ```sh
  # [宿主机] 预期返回 HTTP 403
  curl -i -s -H 'Host: evil.example.com' http://127.0.0.1:18080/api/health | head -n 5
  ```
- [ ] 验证完成后，在设备端 `Ctrl+C` 停止 `monitor` 模式的 `mu5250d` 并断开端口转发。

---

## 阶段 3：启用 `once` 安全软接管并重启

```sh
# [宿主机] 写入 /etc/rc.common 分流入口并设置下一次开机为 once + promote_on_healthy
./scripts/deploy.sh --skip-build --enable-takeover
# 若使用 ADB：
# ./scripts/deploy.sh --adb --skip-build --enable-takeover
```

确认脚本输出满足以下全部条件后再重启：

- [ ] `mu5250-boot decide-boot --dry-run` 输出 `custom STARTING_ONCE`。
- [ ] `mu5250-bootctl status` 显示：
  - `hook_installed=true`
  - `boot_mode=once`
  - `promote_on_healthy=true`
  - `disabled=false`
- [ ] 设备端确认原厂脚本已完整备份：
  ```sh
  # [设备端]
  ls -l /etc/rc.common /etc/rc.common.stock
  ```
- [ ] 执行重启，观察机身小屏开机画面与进度：
  ```sh
  # [设备端]
  reboot
  ```

---

## 阶段 4：90s 看门狗、健康晋升与资源释放验收

设备重启完成后（通常 25–45 秒内小屏进入主界面、Wi-Fi 恢复广播），重新通过 Wi-Fi 或 USB 连接并 SSH 登录 `root@192.168.0.1`：

```sh
# [设备端]
export PATH="/data/mu5250_spring/bin:$PATH"

mu5250-bootctl status
cat /data/mu5250_spring/state/last_boot_status
cat /tmp/.mu5250-boot-decision
cat /sys/module/qcom_dload_mode/parameters/download_mode

# 检查核心进程与内存释放效果
ps | grep -E 'mu5250|hostapd|ipacm|dnsmasq|dropbear|adbd' | grep -v grep
ps | wc -l
free -m

# 检查健康接口与监听端口
curl -s http://127.0.0.1/api/health && echo
netstat -lntp 2>/dev/null || ss -lntp 2>/dev/null || cat /proc/net/tcp
```

- [ ] 通过 USB 连接设备后，在宿主机执行 `adb shell id`，确认接管后仍能独立使用 ADB。
- [ ] `mu5250-bootctl status` 显示：
  - `running_mode=custom`
  - `boot_mode=persistent`（证明已在 90 秒内通过看门狗四项校验并自动从 `once` 晋升）
  - `promote_on_healthy=false`
  - `boot_fail_count=0`
- [ ] `state/last_boot_status` 以 `HEALTHY ` 开头，且未生成错误回退报告。
- [ ] `download_mode` 为 `0`（Sahara RAMDUMP 已关闭）。
- [ ] `mu5250-boot`、`mu5250d`、`mu5250-ui`、`dnsmasq` 和 SSH 运行正常。启用 Wi-Fi 时确认 `hostapd` 正在运行且热点已启用。`ipacm` 单独在 5.3 节验收。
- [ ] `http://127.0.0.1/api/health` 返回 `{"mode":"takeover","ok":true}`。
- [ ] **立即修改 Web 管理口令**：浏览器打开 `http://192.168.0.1/`，用初始口令 `mu5250` 登录后，进入 **「电源与系统」→「管理口令」** 修改为自定义强口令，验证旧会话被踢出且新口令可正常登录、`/data/mu5250_spring/state/admin_password` 权限为 `0600`。

---

## 阶段 5：核心业务与硬件能力逐项验收

### 5.1 5G 双栈拨号、IPv6 委派与锁频急救

```sh
# [设备端] 检查 WAN 双栈与 LAN IPv6 /64 委派
ip -4 addr show dev rmnet_data0
ip -6 addr show dev rmnet_data0
ip -4 addr show dev br-lan
ip -6 addr show dev br-lan
grep -E '^enable-ra$|^dhcp-range=::|^dhcp-option=option6:' /tmp/mu5250/dnsmasq.conf
ip -4 route show default
ip -6 route show default

# 连通性测试
ping -c 3 223.5.5.5
ping6 -c 3 2400:3200::1 || ping -6 -c 3 2400:3200::1

# 锁频与解锁测试（验证后务必解锁恢复全频段）
mu5250-ctl lock-bands - 41,78
sleep 3
mu5250-ctl status
mu5250-ctl unlock-bands
mu5250-ctl redial
```

- [ ] `rmnet_data0` 同时获取公网/运营商 IPv4 与 IPv6 地址。
- [ ] `br-lan` 自动分配全球单播 IPv6 `/64` 地址，连接 Wi-Fi 的手机/电脑通过 SLAAC 拿到 IPv6 且双栈均可正常上网。
- [ ] `lock-bands` / `unlock-bands` / `redial` 均返回成功，重拨后网络自动恢复。

### 5.2 Wi-Fi 7（WCN7851）与终端接入

```sh
# [设备端] 检查 RAM bind mount 与 Wi-Fi 状态
mount | grep -E 'WCNSS_qcom_cfg.ini|IPACM_cfg.xml'
grep -E 'gIPAConfig|TSOEnable' /etc/misc/wifi/WCNSS_qcom_cfg.ini
ls -d /sys/module/cnss2 /sys/module/wlan /sys/class/net/wlan0
cat /sys/class/net/wlan2/operstate
iw dev wlan2 info
if command -v hostapd_cli >/dev/null; then
  hostapd_cli -p /tmp/mu5250/hostapd -i wlan2 status | grep -E 'state=|ssid|channel|ieee80211be'
fi
```

- [ ] `WCNSS_qcom_cfg.ini` 已通过 RAM bind mount 生效，内容含 `gIPAConfig=0x6d` 与 `TSOEnable=0`。
- [ ] `wlan2` 工作在 5 GHz（默认信道 149、EHT80），手机/电脑连接正常，Web UI「Wi-Fi 7 与终端」可实时看到在线客户端 IP、MAC 与信号强度。

### 5.3 IPAv5.5 硬件卸载（含 `libmu5250_ipacm_shim.so`）

热点启用后检查硬件卸载。`ipacm` 退出时由内核继续转发，守护进程两次启动尝试至少间隔 15 秒，健康检查仍以核心服务为准。

```sh
# [设备端] 确认 ipacm 已加载 shim 且核心 conntrack 参数到位
pid=$(pidof ipacm)
echo "ipacm pid=$pid"
grep -i mu5250_ipacm_shim "/proc/$pid/maps" | head -n 3
cat /proc/sys/net/netfilter/nf_conntrack_tcp_be_liberal
cat /proc/sys/net/netfilter/nf_conntrack_acct
cat /proc/sys/net/netfilter/nf_conntrack_pkt_threshold
nft list table inet mu5250 | head -n 35
```

- [ ] `ipacm` 进程运行正常，`/proc/<pid>/maps` 中可见 `libmu5250_ipacm_shim.so`（且其他进程未注入 `LD_PRELOAD`）。
- [ ] `nf_conntrack_pkt_threshold` 为 `5`，`nft list table inet mu5250` 规则完整生效。
- [ ] Wi-Fi 客户端执行高速测速（如 Speedtest / iperf3），观察 `top` / `mpstat` 中 CPU 占用保持低位，验证 IPA 硬件卸载工作正常。

### 5.4 （可选）Mihomo / sing-box 透明代理与 IPA 共存

仅在已将 `mihomo` 或 `sing-box` 二进制放入 `/data/mu5250_spring/bin/` 且在 `/data/mu5250_spring/proxy/` 放置有效配置（或通过 Web UI 订阅拉取）时执行：

```sh
# [设备端]
mu5250-ctl proxy start mihomo      # 或 sing-box
mu5250-ctl proxy mode rule
mu5250-ctl proxy status
nft list table inet mu5250 | grep -E 'tproxy|0x162|china_ip_route' | head -n 10

# 验收完毕可关闭代理验证规则清理干净
mu5250-ctl proxy stop
nft list table inet mu5250 | grep -c 'tproxy' || true
```

- [ ] 代理启动后 `proxy status` 显示运行中、模式与当前节点，TPROXY 端口 `7895` 与 `0x162` 标记生效。
- [ ] `rule` 模式下国内流量命中 `china_ip_route` / `china_ipv6_route` 直连不经代理，代理流量正常出站。
- [ ] `proxy stop` 后 `tproxy` 规则被彻底移除，网络无缝恢复直连。

### 5.5 三档充电保护与 0mA 真旁路验收

插入外接 USB 充电器（确认当前电量 > 15%），依次测试三档策略：

```sh
# [设备端]
show_chg() {
  echo "policy=$1 | cap=$(cat /sys/class/power_supply/battery/capacity)% | cur=$(cat /sys/class/power_supply/battery/current_now)uA | restrict_chg=$(cat /sys/class/qcom-battery/restrict_chg) | restrict_cur=$(cat /sys/class/qcom-battery/restrict_cur)"
}

mu5250-ctl charge bypass && sleep 3 && show_chg bypass
mu5250-ctl charge limited && sleep 3 && show_chg limited
mu5250-ctl charge normal && sleep 3 && show_chg normal
```

- [ ] `bypass`（档位 `2`）：`restrict_chg=1`、`restrict_cur=0`，电池 `current_now` 稳定趋近 `0 mA`（仅由 USB 直供整机，电池不充不放）。
- [ ] `limited`（档位 `1`）：电量到 80% 自动停止充电并保持在 79%–80% 区间，低于 79% 恢复补电。
- [ ] `normal`（档位 `0`）：`restrict_chg=0`、`restrict_cur=1000000`，恢复常规充电。

### 5.6 小屏交互、息屏浅睡与深睡唤醒验收

```sh
# [设备端] 验证背光调节与息屏/亮屏控制
mu5250-ctl brightness 30
sleep 1
mu5250-ctl brightness 80
mu5250-ctl screen off
sleep 2
cat /sys/class/leds/led:lcd/brightness
mu5250-ctl screen on
```

- [ ] 触摸滑动切换全部页面流畅（方向与旋转 180° 完全对齐，无倒置偏移）。
- [ ] 息屏（或按一下电源键进入浅睡）后背光渐灭归 `0`、`/sys/power/wake_lock` 中不再持有 `mu5250_screen_on`；双击屏幕或按电源键可立刻唤醒重绘。
- [ ] 浅睡静置超过 **10 分钟**进入深睡：确认触控节点（`/sys/sitronix_ts_attrs/stmt` 与 `/sys/bus/i2c/devices/1-0055/sitronix_ts_i2c.0/gesture`）变为 `0`（双击不再误触），按下**电源键**后立即完整亮屏且无花屏/黑屏（验证未调用 `SETCRTC(0)`）。
- [ ] （可选）插电状态下执行 `mu5250-ctl shutdown` 或 `mu5250-bootctl poweroff`，确认自动复位充电限制并进入独立低功耗关机充电界面；长按电源键可正常开机。

---

## 阶段 6：切回原厂与卸载还原演练（必测）

在正式长期使用前，建议至少完整演练一次热回退与卸载还原，确保应急逃生路径 100% 可靠。

### 6.1 演练在线热回退到原厂

```sh
# [设备端] 触发热回退（无需重启，由 mu5250-boot 清理接管并重放原厂服务）
/data/mu5250_spring/bin/mu5250-ctl switch-stock
```

等待约 15–30 秒后重新登录检查：

```sh
# [设备端]
/data/mu5250_spring/bin/mu5250-bootctl status
head -n 30 /data/mu5250_spring/state/last_rollback_report.log
mount | grep -E 'WCNSS_qcom_cfg.ini|IPACM_cfg.xml' || echo "RAM mounts cleared"
nft list table inet mu5250 2>/dev/null || echo "nft table mu5250 cleared"
```

- [ ] `mu5250-bootctl status` 显示 `running_mode=stock`、`boot_mode=stock`。
- [ ] `state/last_rollback_report.log` 已生成，记录 `reason=switch-stock` 与完整诊断信息。
- [ ] RAM bind mounts 与 `inet mu5250` 防火墙表均已卸载清理，原厂 Web/Wi-Fi/蜂窝服务恢复正常。

### 6.2 演练彻底卸载与重新启用

```sh
# [设备端] 还原原厂 /etc/rc.common
/data/mu5250_spring/bin/mu5250-bootctl uninstall
/data/mu5250_spring/bin/mu5250-bootctl status
diff -u /etc/rc.common /etc/rc.common.stock && echo "rc.common identical to stock"
```

- [ ] `hook_installed=false` 且 `/etc/rc.common` 与 `/etc/rc.common.stock` 逐字节一致。
- [ ] （可选）验证硬件复位孔逃生：先 `mu5250-bootctl enable` 后重启，在上电阶段持续按住 Reset 复位孔，开机后检查 `state/last_fallback_reason` 为 `gpio-93` 且系统运行在 `stock` 模式。
- [ ] 演练全部通过后，如需继续长期使用 `mu5250_spring`，执行：
  ```sh
  # [设备端] 重新挂载接管入口并试跑一次后自动转持久接管
  /data/mu5250_spring/bin/mu5250-bootctl enable
  reboot
  ```
