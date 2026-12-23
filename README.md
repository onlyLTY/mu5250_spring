# mu5250_spring

面向中兴 **ZTE MU5250 / U60 Pro**（高通 SDX75 + WCN7851，固件基线 `BD_CNMU5250V1.0.0B31` / OpenWrt 23.05.4）的**纯 Rust 轻量原生用户态软接管方案**。

项目完整保留原厂引导链、内核、基带固件、硬件驱动以及原厂 `hostapd` / `ipacm` 能力，仅在 `/etc/rc.common` 白名单分流原厂冗重的业务栈，以全静态链接的 Rust 原生二进制组接管蜂窝拨号、Wi-Fi 7、电源/充电、320×480 小屏、eSIM LPA、透明代理与 Web 控制台，整套部署产物仅 **~11.6 MiB**（`11.64 MiB`），且内置四重无损防砖与一键回退机制。

---

## 核心特性总览

- **纯 Rust 轻量原生软接管（~11.6 MiB 总占用）**：6 个静态链接 AArch64 musl 二进制 + 1 个 9.7 KiB C 适配共享库，全部署于 `/data/mu5250_spring`，不修改内核与系统分区底层文件。
- **Slint 60fps 320×480 原生小屏 UI**：`mu5250-ui` 基于 `MinimalSoftwareWindow`（RGB565、180° 旋转、双缓冲脏区刷新）直驱 `/dev/dri/card0`（`drm_qpic`）与 `sitronix_ts_i2c` 触摸屏，支持开机画面（`--bootsplash`）、独立关机充电界面（`--charger`）、浅睡双击唤醒与深睡省电（绝不调用 `SETCRTC(0)`）。
- **纯 Rust QRTR/QMI 蜂窝双栈与地铁急救**：通过 `AF_QIPCRTR` 直连 Node 3（DMS / NAS / WDS / WMS / UIM / WDA / DSD / DPM），实现 IPv4/IPv6 双栈拨号、`br-lan` `/64` IPv6 前缀委派、被动断流检测与重拨、制式切换及 LTE/NR 频段锁定与一键解锁。
- **纯 Rust SGP.22 eSIM LPA**：统一管理 Slot 1（外插卡/外插 eUICC）与 Slot 2（内置 eUICC），经 QMI UIM 逻辑通道 APDU（ES10a/b/c）与 `reqwest` + `rustls`（ES9+）完成 Profile 枚举、启用/禁用、重命名、删除、下载安装与通知上报；内嵌 **GSMA / 中国 / Entrust** 根证书包（亦支持 `system` 系统证书）。
- **IPAv5.5 硬件加速 + `libmu5250_ipacm_shim.so`**：原生 netlink/ioctl 驱动 SDX75 `rmnet_ipa0` / `rmnet_data0`，并以 RAM bind mount 注入 `IPACM_cfg.xml`、通过仅限单进程的 `LD_PRELOAD` 适配层复用原厂 `/usr/bin/ipacm`，保留千兆级硬件 NAT / IPv6 CT 卸载。
- **WCN7851 Wi-Fi 7**：启动前将原厂 `WCNSS_qcom_cfg.ini` 复制到 RAM 并注入 `gIPAConfig=0x6d` 与 `TSOEnable=0`（只读挂载原厂文件不落盘修改），默认在 `wlan2` 启用 5 GHz 信道 149 / EHT80（支持 WPA2/WPA3-SAE 与 EHT20/40/80/160），自动迁移原厂 SSID、口令与 MAC。
- **三档充电保护与 0mA 真旁路**：支持 `0`（常规满充）、`1`（80% 电池保护，带 79% 滞回）、`2`（0mA 真旁路直供；插电且电量 ≤15% 时自动保护性恢复充电防掉电）；异常退出、重启与关机时自动复位充电芯片限制。
- **Mihomo / sing-box 透明代理与 IPA 共存**：通过独立 `nftables` 表 `inet mu5250` 与 TPROXY（端口 `7895`，fwmark `0x162`）分流代理流量，支持 `direct` / `rule` / `global` 模式与 HTTPS 订阅拉取校验；`rule` 模式基于 APNIC 国内路由集（`chnroute.txt` / `chnroute6.txt`）使直连流量继续走 IPA 硬件卸载。
- **零外链安全 PWA Web 控制台**：单文件内嵌于 `mu5250d`（无外部 CDN），支持 WebSocket 实时遥测与全功能管控；采用 **PBKDF2-HMAC-SHA256**（100,000 轮随机盐）口令认证、`HttpOnly + SameSite=Strict` 会话 Cookie、暴力破解指数退避，以及严格的 `Host` / `Origin` 校验防 **DNS Rebinding** 与跨站请求。

详细架构设计与硬件映射见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)，实机插线逐项验收流程见 [docs/DEPLOYMENT_CHECKLIST.md](docs/DEPLOYMENT_CHECKLIST.md)。

---

## 交叉编译与构建产物

### 开发机依赖

构建主机需安装 Rust 工具链、`aarch64-unknown-linux-musl` target、Zig、`cargo-zigbuild`、Make、`file` 及系统字体（Slint 软件渲染在编译期嵌入字形）。

```sh
export PATH="$HOME/.cargo/bin:$PATH"
rustup target add aarch64-unknown-linux-musl
cargo install cargo-zigbuild --locked  # 已安装可跳过

# 运行工作区单元测试
cargo test --workspace

# 一键构建全部 Release 产物（6 个静态 musl 二进制 + IPACM shim）
./scripts/build-release.sh
```

`./scripts/build-release.sh` 会将编译产物输出至 `dist/`，并自动运行 `make -C native/ipacm-shim` 及 `file` 校验目标架构（全部为 `ARM aarch64`）。

### 构建产物对照表（`dist/`）

| 产物文件 | 类型 | 体积（Release） | 设备端部署路径 | 职责说明 |
| --- | --- | ---: | --- | --- |
| `dist/mu5250d` | AArch64 静态可执行 | ~4.46 MiB | `/data/mu5250_spring/bin/mu5250d` | 核心守护进程：QMI/WDS/eSIM/短信、Wi-Fi/LAN/IPA、代理、电源遥测、Unix IPC 与 Web UI |
| `dist/mu5250-qmi-cli` | AArch64 静态可执行 | ~2.46 MiB | `/data/mu5250_spring/bin/mu5250-qmi-cli` | 独立 QRTR/QMI 蜂窝诊断、拨号与 SGP.22 eSIM 命令行工具 |
| `dist/mu5250-ui` | AArch64 静态可执行 | ~2.10 MiB | `/data/mu5250_spring/bin/mu5250-ui` | 320×480 RGB565 DRM 小屏 Slint 界面（主界面、开机画面、关机充电、渲染压测） |
| `dist/mu5250-boot` | AArch64 静态可执行 | ~1.03 MiB | `/data/mu5250_spring/bin/mu5250-boot` | 独立启动决策器（`decide-boot`）与 90s 看门狗/热回退监管器（`launch`） |
| `dist/mu5250-ctl` | AArch64 静态可执行 | ~0.80 MiB | `/data/mu5250_spring/bin/mu5250-ctl` | 本地 Unix Socket（`/var/run/mu5250d.sock`）业务控制客户端 |
| `dist/mu5250-bootctl` | AArch64 静态可执行 | ~0.77 MiB | `/data/mu5250_spring/bin/mu5250-bootctl` | 启动意图、`/etc/rc.common` 挂载/卸载、配置初始化与切回原厂控制工具 |
| `dist/libmu5250_ipacm_shim.so` | AArch64 共享库 | ~9.7 KiB | `/data/mu5250_spring/lib/libmu5250_ipacm_shim.so` | 仅对 `/usr/bin/ipacm` 注入 `LD_PRELOAD` 的 IPAv5.5 兼容适配层 |
| **合计** | **7 个文件** | **~11.64 MiB** | `/data/mu5250_spring/{bin,lib}` | 全静态无外部库依赖（除原厂 `ipacm` 适配库） |

> **关于 Slint 版本锁定**：本仓库将 `slint` / `slint-build` 固定为 **1.13.1**（禁用默认特性，仅启用 `compat-1-2`、`renderer-software`、`std`），避免高版本 `fontique` 引入 `yeslogic-fontconfig-sys` 导致裸 Zig musl 交叉链接失败。

---

## 两步无损实机上手教程

确保已获取 MU5250 的 root SSH（默认 `root@192.168.0.1`）或 USB ADB 调试权限。SSH 部署通过标准输入将文件传给原厂 Dropbear 的远端 `cat` 命令。两种传输方式均先写入同目录 `.tmp` 文件，校验非空并设置权限后再原子替换。

脚本完整用法：

```sh
./scripts/deploy.sh [--host root@192.168.0.1 | --adb [serial]] \
  [--skip-build] [--dry-run] [--monitor | --enable-takeover]
```

### Step 1：原厂底盘只读 / 监测模式试跑（零侵入）

此步骤**不修改 `/etc/rc.common`**、**不接管网络和硬件写操作**，仅将产物上传至 `/data/mu5250_spring`，在缺少 `config.toml` 时自动从原厂 `/data/vendor/wifi/hostapd-wlan2.conf` 初始化配置，随后临时启动 `mu5250d --mode monitor`（监听 `127.0.0.1:18080` 与临时套接字）验证 `/api/health` 后自动干净退出：

```sh
# 方式 A：通过 SSH 部署并运行 monitor 健康检查（默认 host 为 root@192.168.0.1）
./scripts/deploy.sh --monitor

# 如需指定其他 SSH 地址，或已构建好 dist/ 跳过重新编译：
./scripts/deploy.sh --host root@192.168.0.1 --skip-build --monitor

# 方式 B：通过 USB ADB 部署并运行 monitor 健康检查
./scripts/deploy.sh --adb --monitor
```

若想在原厂底盘下长期以只读 `monitor` 模式体验 Web 控制台（例如经 SSH 隧道在电脑访问 `http://127.0.0.1:18080/`），可在设备上手动运行：

```sh
# 在设备端执行（Ctrl+C 退出，不干扰原厂 80 端口服务）
/data/mu5250_spring/bin/mu5250d --mode monitor \
  --config /data/mu5250_spring/config.toml \
  --socket /tmp/mu5250-monitor.sock \
  --http-addr 127.0.0.1:18080
```

在开发机另开终端执行 `ssh -L 18080:127.0.0.1:18080 root@192.168.0.1`，即可在浏览器打开 `http://127.0.0.1:18080/` 查看信号、载波、WAN 地址、Wi-Fi 热点、电池、温区与 eSIM 信息。`monitor` 每两秒读取一次原厂网络状态，`rmnet_data0` 上有任一 `scope global` 地址即显示已连接。小屏的 Quick 页也显示 WAN 地址与热点信息，双频同时开启时优先显示 `wlan2`。

### Step 2：启用带 90s 看门狗与自动回退的安全 `once` 接管

确认 Step 1 正常后，执行以下命令安装 `/etc/rc.common` 白名单分流入口（自动先备份原件至 `/etc/rc.common.stock`），并将下一次开机设为**一次性试跑（`once` + `promote_on_healthy`）**：

```sh
# 通过 SSH 启用（如已构建好产物可加 --skip-build）
./scripts/deploy.sh --enable-takeover

# 或通过 ADB 启用
./scripts/deploy.sh --adb --enable-takeover
```

脚本会自动打印 `mu5250-boot decide-boot --dry-run`（预期输出 `custom STARTING_ONCE`）与 `mu5250-bootctl status` 结果，**不会自动重启**。确认无误后手动重启设备即可进入首次受保护接管：

```sh
ssh root@192.168.0.1 reboot
# 或：adb shell reboot
```

重启后的安全流转如下：
1. `mu5250-boot decide-boot` 先将持久启动模式写回 `stock` 并落盘同步，再放行本次 `custom` 启动。启动白名单保留原厂 `S10adbd.init`，可通过 USB ADB 独立访问设备。
2. `mu5250-boot launch` 启动 `mu5250d --mode takeover` 与 `mu5250-ui`，并在 **90 秒**内循环核验四项就绪指标：`mu5250d` 存活、`br-lan` 已配置 `192.168.0.1`、SSH 22 端口可连（必要时自动拉起保底 dropbear）、`http://127.0.0.1:80/api/health` 返回 200。
3. **若 90 秒内全部就绪**：自动清零失败计数、确认 A/B 槽位成功（`/sbin/abctl --set_success`），并将启动模式由 `once` 正式提升为 `persistent`（后续开机持续接管）。
4. **若超时或进程异常**：自动中止接管、复位充电芯片与网络挂载、按原厂顺序热重放被跳过的服务，并写入 `/data/mu5250_spring/state/last_rollback_report.log`；因为持久模式在步骤 1 已写回 `stock`，再次重启也会稳妥回到原厂。

---

## Web 管理界面登录与安全说明

设备进入接管模式后，连接设备 Wi-Fi 或 USB 网卡，在浏览器访问：

- **管理地址**：`http://192.168.0.1/`（默认监听 `0.0.0.0:80`，随 `config.toml` 中 `lan.address` 变化）
- **默认初始口令**：`mu5250`
- **首次登录必做**：登录后请立即前往左侧/底部导航栏的 **「电源与系统」→「管理口令」** 卡片修改密码（新口令不能为空且不能等于默认口令 `mu5250`；修改后所有已有会话将立即注销，口令以 100,000 轮加盐 PBKDF2-HMAC-SHA256 保存在 `/data/mu5250_spring/state/admin_password`，权限 `0600`）。
- **防 DNS Rebinding 提示**：服务端强制校验 `Host` 头，仅放行 `127.0.0.1`、`[::1]`、`localhost` 以及当前配置的 `lan.address`（默认 `192.168.0.1`，可带端口）；通过未授权域名或代理 Host 访问将返回 `HTTP 403`。

---

## CLI 速查表

所有二进制默认位于 `/data/mu5250_spring/bin/`（可在设备端 `export PATH="/data/mu5250_spring/bin:$PATH"` 后直接调用）。

### 1. `mu5250-bootctl`（启动模式与生命周期管理）

| 命令 | 说明 |
| --- | --- |
| `mu5250-bootctl status [--json]` | 查看当前运行模式、下次启动模式、失败计数、看门狗秒数、挂钩状态与回退报告路径 |
| `mu5250-bootctl enable` | 备份 `/etc/rc.common` → `/etc/rc.common.stock`，安装接管挂钩并设置 `once --promote` |
| `mu5250-bootctl disable` | 写入 `/data/mu5250_spring/DISABLE` 哨兵并将启动模式重置为 `stock` |
| `mu5250-bootctl mode <stock\|once\|persistent> [--promote]` | 手动切换下次启动模式（`--promote` 仅可与 `once` 同用） |
| `mu5250-bootctl init-config` | 从 `/data/vendor/wifi/hostapd-wlan2.conf` 初始化缺失的 `/data/mu5250_spring/config.toml` |
| `mu5250-bootctl render-rc-common` | 输出生成的 `/etc/rc.common` 包装脚本（只读预览） |
| `mu5250-bootctl switch-stock [--no-reboot]` | 设为 `stock`、复位充电限制并重启（加 `--no-reboot` 仅切配置不重启） |
| `mu5250-bootctl poweroff` | 复位充电限制、记录插电关机充电标志并安全关机 |
| `mu5250-bootctl uninstall` | 从 `/etc/rc.common.stock` 还原原厂 `/etc/rc.common` 并移除 `DISABLE` |

> 附：`mu5250-boot` 提供 `mu5250-boot decide-boot [--dry-run]`（预演/执行启动决策）与 `mu5250-boot launch`（由 `S98postboot.init` 触发的监管入口）。

### 2. `mu5250-ctl`（守护进程业务控制，默认套接字 `/var/run/mu5250d.sock`）

通用前置选项：`[--socket <path>] [--json]`。

| 分类 | 命令 |
| --- | --- |
| 状态与重拨 | `mu5250-ctl status` / `mu5250-ctl redial` |
| 制式与锁频 | `mu5250-ctl mode <auto\|4g\|5g\|prefer_5g>`<br>`mu5250-ctl lock-bands <LTE列表\|-> <NR列表\|->`（逗号分隔，如 `lock-bands - 41,78`）<br>`mu5250-ctl unlock-bands` |
| Wi-Fi 7 | `mu5250-ctl wifi <on\|off>`<br>`mu5250-ctl wifi config '<JSON>'` |
| 充电保护 | `mu5250-ctl charge <normal\|limited\|bypass\|0\|1\|2>` |
| 透明代理 | `mu5250-ctl proxy start [mihomo\|sing-box]` / `mu5250-ctl proxy stop`<br>`mu5250-ctl proxy mode <direct\|rule\|global>` / `mu5250-ctl proxy status` |
| 短信收发 | `mu5250-ctl sms list <1\|2>` / `mu5250-ctl sms send <1\|2> <号码> <正文>` / `mu5250-ctl sms delete <1\|2> <ID>` |
| 双卡与 eSIM | `mu5250-ctl sim slots` / `mu5250-ctl sim switch <1\|2>`<br>`mu5250-ctl esim info\|profiles\|notifications <1\|2>`<br>`mu5250-ctl esim enable\|disable\|delete <1\|2> <ICCID>`<br>`mu5250-ctl esim rename <1\|2> <ICCID> <昵称>`<br>`mu5250-ctl esim download <1\|2> <激活码\|-> [确认码\|-]`（`-` 从 stdin 读一行）<br>`mu5250-ctl esim report <1\|2> <通知序号>` |
| 屏幕与系统 | `mu5250-ctl brightness <0–100>` / `mu5250-ctl screen <on\|off>`<br>`mu5250-ctl switch-stock` / `mu5250-ctl reboot` / `mu5250-ctl shutdown` |

### 3. `mu5250-qmi-cli`（底层 QRTR/QMI 独立诊断工具）

无需启动 `mu5250d` 即可直接与基带 Node 3 通信（在原厂系统或 `monitor` 模式下均可运行，JSON 输出）：

| 分类 | 命令 |
| --- | --- |
| 基带信息 | `mu5250-qmi-cli info` / `signal` / `band` / `wda-check` |
| SIM 与短信 | `mu5250-qmi-cli sim-status` / `sim-switch <1\|2>`<br>`mu5250-qmi-cli sms-list` / `sms-send <号码> <正文>` / `sms-delete <ID>` |
| 制式与锁频 | `mu5250-qmi-cli set-mode <auto\|prefer_5g\|5g\|4g>`<br>`mu5250-qmi-cli set-bands <LTE> [NR-SA] [NR-NSA]`（`-` 保持原值，省略 NSA 时复用 SA）<br>`mu5250-qmi-cli reset-bands` / `reset-all` |
| 手动双栈拨号 | `mu5250-qmi-cli dial [APN\|-] [Profile\|-] [1\|2]`（`Ctrl+C` 停止双栈会话） |
| 底层 eSIM LPA | `mu5250-qmi-cli euicc-info [1\|2]` / `euicc-profiles <1\|2>`<br>`mu5250-qmi-cli euicc-enable\|euicc-disable\|euicc-delete <1\|2> <ICCID>`<br>`mu5250-qmi-cli euicc-nickname <1\|2> <ICCID> <昵称>`<br>`mu5250-qmi-cli euicc-download <1\|2> <激活码\|-> [确认码\|-]`<br>`mu5250-qmi-cli euicc-notifications <1\|2>` / `euicc-report <1\|2> <序号>` |

> 环境变量 `MU5250_ESIM_TRUST` 可选 `gsma`（默认）、`china`、`entrust` 或 `system`，用于选择 ES9+ 校验根证书集。

### 4. `mu5250-ui`（小屏渲染与压测）

```sh
mu5250-ui [--socket <path>] [--bootsplash | --charger | --bench]
```

- 无模式参数：连接 `--socket`（默认 `/var/run/mu5250d.sock`）运行 320×480 实时交互主界面。
- `--bootsplash` / `--charger`：分别运行开机进度画面与离线充电界面（由 `mu5250-boot` 调度）。
- `--bench`：离屏渲染 60 帧全屏（覆盖 6 个页面），输出平均/P95/最大帧耗时与等效 FPS。

### 5. `mu5250d`（守护进程启动参数）

```sh
mu5250d [--config <path>] [--socket <path>] [--http-addr <addr>] [--mode monitor|takeover]
```

默认值：`--config /data/mu5250_spring/config.toml`、`--socket /var/run/mu5250d.sock`、`--http-addr 0.0.0.0:80`、`--mode monitor`。

---

## 四重防砖与应急恢复指南

本方案按“物理优先 > 静态哨兵 > 自动看门狗 > 主动切回/卸载”建立四道独立防线，任一业务进程崩溃都不会导致设备变砖或失联：

### 1. 硬件复位孔 `gpio-93`（最高优先级，无需网络或屏幕）
- 关机或重启上电瞬间，用卡针按住机身 **Reset 复位孔**。按下时 `/sys/kernel/debug/gpio` 显示 `gpio93 : in low`（B31 TLMM）或 `gpio-93 ... in lo`（gpiolib）。
- `mu5250-boot decide-boot` 检测到低电平后立即将启动模式重置为 `stock`、清零失败计数并放行原厂 OpenWrt 完整启动。

### 2. `DISABLE` 持久化哨兵
- 只要存在 `/data/mu5250_spring/DISABLE` 文件，启动器将无条件跳过接管、直接走原厂流程。
- 任意有 Shell（SSH / ADB）的时机均可快速熔断：
  ```sh
  /data/mu5250_spring/bin/mu5250-bootctl disable
  # 或在二进制异常时直接手动创建：
  touch /data/mu5250_spring/DISABLE && sync && reboot
  ```

### 3. 90s 看门狗、2-Strike 熔断与 `last_rollback_report.log`
- **首次试跑保护**：`once` 模式启动前即写回 `stock`，彻底杜绝反复重启死循环。
- **90 秒启动看门狗**：接管启动 90 秒内若 `mu5250d` 早退、`br-lan` 未就绪、SSH 22 未监听或 `http://127.0.0.1:80/api/health` 未返回 200，监管进程 `mu5250-boot` 自动终止业务进程组、复位充电芯片、卸载 RAM bind mounts 与 `inet mu5250` 防火墙表，并**在本次开机内直接热重放原厂服务**恢复可用状态。
- **2-Strike 熔断**：`persistent` 模式下每次启动递增 `state/boot_fail_count`（健康就绪后清零）；若连续 2 次未能健康启动（默认 `strike_limit = 2`），自动重置回 `stock`。运行期间若 `mu5250d` 在 5 分钟内连续崩溃 4 次，同样触发热回退并累记失败。
- **回退诊断报告**：每次自动或手动热回退均会原子落盘 `/data/mu5250_spring/state/last_rollback_report.log`，内含时间戳、回退原因、`boot_fail_count`、`br-lan` 状态、监听端口、进程快照及 `state/boot.log` 尾部 16 KiB，便于第一时间排查问题。

### 4. 主动切回原厂与彻底卸载还原
- **在线热切回原厂（不重启）**：
  ```sh
  /data/mu5250_spring/bin/mu5250-ctl switch-stock
  ```
- **切换为原厂模式并重启**：
  ```sh
  /data/mu5250_spring/bin/mu5250-bootctl switch-stock
  # 若仅修改下次启动模式而不立即重启：
  /data/mu5250_spring/bin/mu5250-bootctl switch-stock --no-reboot
  ```
- **彻底卸载启动挂钩（恢复原厂 `/etc/rc.common`）**：
  ```sh
  /data/mu5250_spring/bin/mu5250-bootctl uninstall
  # 校验已还原后重启（/data/mu5250_spring/ 目录可按需手动删除）
  /data/mu5250_spring/bin/mu5250-bootctl status
  reboot
  ```

> **提示**：接管启动时会自动关闭 Sahara RAMDUMP（`/sys/module/qcom_dload_mode/parameters/download_mode = 0`）并保持 MSS `recovery = enabled`，避免基带异常时卡死在 9008/RAMDUMP 模式。

## IPC 协议示例

`mu5250d` 在 `/var/run/mu5250d.sock` 暴露每行一个 JSON 对象的 NDJSON 协议（供 `mu5250-ui`、`mu5250-ctl` 及自定义脚本调用，完整契约见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)）：

```jsonl
{"type":"request","id":1,"data":{"op":"subscribe","interval_ms":1000}}
{"type":"response","id":1,"data":{"result":"ok"}}
```

---

## 参考与开源致谢

- **视觉与交互设计致谢**：本项目 Web 控制台（[index.html](crates/mu5250-daemon/web/index.html)）与 320×480 机身小屏（[mu5250-ui](crates/mu5250-ui)）的 **Liquid Glass 光学材质、多瓣雕塑壁纸、Bento 卡片网格及小屏交互布局**复刻并参考自开源项目 [**mu5250-pinn-web**](https://github.com/qybgh/mu5250-pinn-web)（[pinn.luoran.cc](https://pinn.luoran.cc) / [pinn.luoran.cc/screen/](https://pinn.luoran.cc/screen/)，作者 LuoranYau，Apache License 2.0）。本项目为独立的纯 Rust + Slint 原生实现，与 OpenWrt-PINN 商标无任何隶属关系。
- **底层硬件与软接管思路致谢**：零刷写 `/etc/rc.common` 白名单接管、SDX75 IPAv5.5 兼容、WCN7851 RAM 调优与 0mA 硬件旁路控制思路参考自 [**openwrt-Mu5250**](https://github.com/Jack-bin183/openwrt-Mu5250)。
- **开源字体许可**：内置合并字体 [JetBrainsMonoSC.ttf](crates/mu5250-ui/ui/fonts/JetBrainsMonoSC.ttf) 基于 **JetBrains Mono** 与 **Noto Sans SC** 构建，均遵循 **SIL Open Font License 1.1**（详见 [LICENSE-FONTS.txt](crates/mu5250-ui/ui/fonts/LICENSE-FONTS.txt)）。

