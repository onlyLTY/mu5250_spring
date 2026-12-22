# MU5250 用户态接管架构

## 方案 1 与进程边界

保留原厂引导链、固件分区、OpenWrt、内核模块和基带，通过 `rc.common` 在用户态分流启动项。Rust 实现启动决策、守护进程、QRTR/QMI、LPA、小屏和控制端。保留原厂 `hostapd` 与 `ipacm`，后者通过小型 C 共享库适配。可选代理引擎以独立进程运行。

M1 已实现共享契约、离屏首帧和交叉构建。以下硬件表记录 B31 实机只读探测结果，启动策略、网络和 eSIM 时序用于后续硬件实现与验收。

```text
rc.common ── mu5250-boot ──┬── stock → 原厂服务
              ↑             └── custom → mu5250d ←─ 本地 NDJSON ─┬─ mu5250-ui
       mu5250-bootctl                        │                    └─ mu5250-ctl
                                             ├─ mu5250-qmi → QRTR node 3
                                             │    └─ UIM APDU ↔ eUICC
                                             ├─ LPA → ES9+ HTTPS ↔ SM-DP+
                                             ├─ mu5250-sys → 电源、温度、网络、服务
                                             └─ 代理子进程 → mihomo / sing-box
```

- `mu5250-boot` 独立决策和监控接管，守护进程崩溃后仍可恢复原厂服务。`mu5250-bootctl` 管理下一次启动意图。
- `mu5250d` 统一写入设备配置并管理调制解调器会话。QMI 请求与主动上报分开处理，按服务和事务号关联响应。诊断工具 `mu5250-qmi-cli` 与守护进程复用同一 Rust 编解码库。
- `mu5250-ui` 管理 DRM 帧缓冲和触摸输入。网络、充电、短信、eSIM 及系统操作经本地 IPC 提交。渲染节奏与 QMI 采样解耦，避免每帧访问基带。

## B31 实机映射

| 对象 | 探测结果与用途 |
| --- | --- |
| 设备 | ZTE MU5250 / U60 Pro，`BD_CNMU5250V1.0.0B31` |
| 系统 | OpenWrt 23.05.4，Linux `5.15.194-perf`，aarch64 musl |
| 持久存储 | `/data` 约 1.7 GB。`/etc` 的 overlay 上层为 `/zteoverlay/etc-upper_b`，在 `S03` 挂载。接管入口必须考虑挂载时序 |
| 显示 | `/dev/dri/card0`，`drm_qpic`，320×480，DRM FourCC `RG16` 即 RGB565，面板倒置 180° |
| 背光 | `/sys/class/leds/led:lcd/brightness` |
| 电源键 | `/dev/input/event0`，`KEY_POWER=116` |
| 音量键 | `/dev/input/event1`，`KEY_VOLUMEDOWN=114` |
| 复位孔 | `/dev/input/event2`，`KEY_RESTART=408`，对应 `gpio-93` |
| 触摸 | `/dev/input/event3`，`sitronix_ts_i2c`，320×480，evdev MT-B |
| 基带 | `AF_QIPCRTR=42`，QRTR Node 3。端口通过服务发现获取 |
| 电池 | `/sys/class/power_supply/battery`，`/sys/class/qcom-battery/{restrict_chg,restrict_cur,soh}`，`battery_zte/{customer_mode,ui_chg_policy_mode}` |
| 温区 | `/sys/class/thermal/thermal_zone*/`，`cpuss` 16–19，`mdmq6` 22，`mdmss` 24–26。PMIC 和电池按温区名称匹配 |
| Wi-Fi | WCN7851 Wi-Fi 7，5 GHz 使用 `wlan2` 和原厂 `hostapd`，`WCNSS_qcom_cfg.ini` 采用内存副本 |
| 转发 | IPAv5.5，原厂 `ipacm` 配合 `libmu5250_ipacm_shim.so` |

### QRTR 服务

| Node 3 服务 | 服务 ID | 职责 |
| --- | ---: | --- |
| WDS | 1 | 建立和停止数据呼叫，获取地址、流量和连接状态 |
| DMS | 2 | 设备身份和工作状态 |
| NAS | 3 | 注册、制式、频段、载波聚合和信号指标 |
| WMS | 5 | 短信收发、查询和删除 |
| UIM | 11 | 卡槽状态、切卡、逻辑通道与 APDU |
| WDA | 26 | 查询数据格式 |
| DSD | 42 | 数据系统及接入状态 |
| DPM | 47 | 管理调制解调器数据端口 |

## 启动与恢复

默认 `stock`。模式 `once` 只允许本次尝试，`custom` 表示持续接管。四重保护分别覆盖启动分流、人工恢复、单次尝试和运行时故障。

1. **白名单分流**。保留 `S03` 与早期基础服务。`rc.common` 仅对确认要替换的服务名和启动动作分流，未知项按原厂路径执行。配置不可读、解析失败或接管产物不完整时继续原厂启动。
2. **硬件与文件恢复**。接管前检查复位孔 `gpio-93` 和持久化 `DISABLE` 哨兵。任一命中即优先走 `stock`。复位孔路径独立于 UI、网络及守护进程。运行中可通过 `event2` 触发同一恢复流程。
3. **一次性启动**。先在内存保留本次接管决定，再把持久配置的 `boot.mode` 改为 `stock`。同目录临时文件写入、文件同步、原子重命名和父目录同步全部完成后才启动自定义进程。写回失败直接回原厂，断电后避免重复试启动。
4. **独立监控与熔断**。`mu5250-boot` 以 90 秒为默认就绪期限，核验守护进程、本地控制面和必要服务。超时或关键进程退出，记录失败次数并在本次启动内热回退。连续两次失败触发 2-Strike 熔断，持久切回 `stock` 并设置 `DISABLE`。稳定就绪后清除连续失败计数。

接管期间关闭 Sahara RAMDUMP，避免异常后停留在转储流程。主动回退、看门狗回退、重启和关机共用幂等清理流程。先停止新写操作和代理分流，解除临时制式与频段锁，恢复充电限制与旁路前的策略，关闭 UIM 通道、释放显示和网络资源，撤销内存挂载。热回退按原厂顺序拉起被分流的服务，关机或重启则继续对应系统动作。

## 硬件与数据面约束

### 基带和 IPA

1. 通过 QRTR 服务发现确定端口。调用 `DPM_OPEN_PORT` 时省略 `DATA5_CNTL`。读取 `WDA_GET_DATA_FORMAT`，B31 已是 `raw-ip + QMAPv5`，保持原值。
2. `rmnet_ipa0` 作为底层承载接口，禁用该接口的 IPv6 和 XPS。IPv6 地址和路由交给逻辑数据接口管理，避免把底层约束扩展到整个 LAN。
3. 使用 WDS 建立数据会话，NAS/DSD 上报触发快照刷新。遇到服务重启时重新发现端口并核对现有会话，避免重复拨号。
4. 保留原厂 IPAv5.5 转发和 `ipacm`。将 shim 的作用域限制在 `ipacm` 进程，M1 共享库只导出版本占位函数。
5. 保留 `btpower.ko` 参与的 RPMh 同步，核对无线模块上电依赖及休眠唤醒时序。不要因未用蓝牙业务而提前裁掉该模块。

### Wi-Fi、LAN 与代理

- 启动 WLAN 前将原厂 `WCNSS_qcom_cfg.ini` 复制到 RAM，改为 `gIPAConfig=0x6d`，用 bind mount 覆盖原路径。回退时解除挂载，保留原厂持久文件。
- 默认在 `wlan2` 使用 5 GHz 信道 149、EHT80，复用原厂 `hostapd` 和设备凭据。LAN 默认 `192.168.0.1/24`，开启 DHCP。应用配置前由设备层按实际监管域核对信道和带宽。
- 代理默认关闭。启用时由 `mu5250d` 管理 `mihomo` 或 `sing-box` 的启动、退出和模式切换，向上提供 `direct`、`rule`、`global` 与当前节点。
- 透明代理采用 TPROXY、标记和策略路由。明确区分代理流量、代理自身出站与直连流量，避免回环。IPv6 的 `raw notrack` 限于选定转发流，保留需要连接跟踪的控制流和 NAT 流。代理流量进入本机接收路径，直连流量继续使用 IPA。停止代理时先撤 TPROXY、策略路由和关联规则，再退出进程。

### 显示、输入和电源

Slint 使用无桌面后端的 `MinimalSoftwareWindow`，以 RGB565 输出 320×480 帧，单帧 307,200 字节。适配 DRM 时以实际 pitch 为准，使用双缓冲和脏区更新。交互动画以 60 fps 为目标，每帧预算约 16.7 ms。无变化时暂停绘制。显示旋转 180°，触摸按 MT-B slot 和 tracking ID 跟踪接触点，坐标按同一方向映射为 `(319 - x, 479 - y)`，避免重复旋转。

亮度百分比映射到设备背光范围，息屏先关闭背光并暂停刷新。**深睡不调用 `SETCRTC(0)`**，保留显示绑定以便唤醒后重绘。电源键和触摸通过 evdev 事件驱动。

充电策略的协议值为 0 常规、1 受限、2 旁路。旁路目标是 0 mA，设备层按实际 sysfs 单位和顺序操作 `restrict_chg`、`restrict_cur`、`customer_mode`、`ui_chg_policy_mode`，切换前保存原值，切换后回读核对。温区读取先过滤 `< -40000` 的无效毫摄氏度值，再取各组最高温。整组不可用时报告 `null`。

## eSIM 与双卡槽

LPA 位于守护进程内。对外插 eUICC 卡和内置 eUICC 使用统一接口，按探测结果区分空槽、普通 UICC、外插 eUICC、内置 eUICC 与未知状态。槽位为 1 或 2，每次操作显式指定槽位。切槽时暂停数据会话、关闭旧逻辑通道，通过 UIM 切换并重新查询卡状态，再恢复注册和数据连接。

| 接口 | 通信路径与职责 |
| --- | --- |
| ES10a | Rust QMI UIM 逻辑通道 APDU，读取和管理 eUICC 服务器地址 |
| ES10b | 同一 APDU 路径，用于认证、准备下载、加载绑定 Profile 包及读取和清除通知 |
| ES10c | 本地 Profile 管理，读取 EID、枚举、启用、禁用、修改昵称和删除 |
| ES9+ | Rust `reqwest` 搭配 `rustls-tls`，通过 HTTPS 与 SM-DP+ 交互，完成认证、下载及通知上报 |

1. 根据 UIM 卡槽信息打开目标 eUICC 的 ISD-R 逻辑通道。读取 EID、SGP.22 版本和剩余 NVM 字节数。Profile 以 ICCID 定位，展示 ISD-P AID、状态、提供商、名称、昵称及类别。
2. 解析 `LPA:1$<smdp>$<matching_id>[$<oid>[$<confirm>]]`。校验格式号、SM-DP+ 域名、OID、确认码标志与正文 255 字符上限。MatchingID 字段必须存在，允许空值。确认码标志有值时为 `1`，没有 OID 时用 `$$1`。确认码本身在 IPC 的 `confirmation_code` 中独立传递。格式依据 [GSMA SGP.22 v2.6.1 第 4.1 节](https://www.gsma.com/solutions-and-impact/technologies/esim/wp-content/uploads/2025/04/SGP.22-v2.6.1.pdf#page=122)。
3. 为兼容运营商扩展，本项目在 MatchingID 中接受除 `$` 外的可打印 ASCII，保留大小写和标点。示例为 `LPA:1$smdp.example$Travel_1.hk:abc$$1`。激活码和确认码不写入长期配置，调试输出隐藏 MatchingID、确认码和 Wi-Fi 口令。
4. 在 ES9+ 和 ES10b 之间转交认证材料。确认 Profile 元数据后，请求绑定 Profile 包并分段加载到卡上。安装完成后刷新列表，启用、禁用、重命名和删除均独立执行。切卡与下载按卡槽串行化，异常路径释放通道。
5. 待上报通知按槽位和序号定位。由 LPA 从卡上读取签名数据，经 ES9+ 提交，收到成功响应后再清除对应卡内通知。失败保留待重试项。IPC 只返回序号、操作类型、目标地址和可用的 ICCID。

## 配置与遥测

[配置类型](../crates/mu5250-proto/src/config.rs) 与 [默认 TOML](../config.example.toml) 定义八个配置节。读取时补全缺失项，未知字段和非法取值返回错误。保存时先校验再写入。启动模式、哨兵及失败次数由启动管理端统一协调，避免多个进程竞写。

| 节 | 配置内容 |
| --- | --- |
| `modem` | `network_mode` 为 `auto`、`4g`、`5g` 或 `prefer_5g`。可选 APN、漫游和 `bands.lte`、`bands.nr` 频段列表。空列表表示该制式不限频段 |
| `wifi` | 开关、SSID、可选口令、频段、信道及 EHT 带宽 |
| `lan` | 网关 IPv4、前缀长度、DHCP 开关 |
| `power` | `policy` 为整数 0、1、2 |
| `screen` | 亮度 0–100 和自动息屏秒数 |
| `proxy` | 开关、引擎、模式和可选引擎配置路径 |
| `esim` | 首选槽位和自动上报通知开关 |
| `boot` | 下一次启动意图、看门狗秒数与连续失败上限 |

[TelemetrySnapshot](../crates/mu5250-proto/src/telemetry.rs) 的时间戳为 Unix 毫秒。未知测量值编码为 `null`，保留有效零值。

- `modem.primary` 和 `modem.ca[]` 共用小区类型，记录 RAT、Band、带宽 kHz、PCI、ARFCN、RSRP、RSRQ、SINR。信号指标按十分之一 dBm 或 dB 存储。另含运营商、IPv4/IPv6、槽位和活跃 eSIM Profile 名。
- `traffic` 报告上下行实时 bit/s 和累计字节数。`wifi` 报告开关、SSID、频段、信道、带宽及客户端列表。
- `battery` 报告电量、mV、mA、mW、毫摄氏度、SOH 和充电策略，充入为正，放电为负。`thermal` 按 CPU、基带、PMIC、电池分组。
- `proxy` 报告实际运行状态、引擎、模式和当前节点。`system` 报告 1/5/15 分钟平均负载乘 1000、内存总量与可用字节、运行秒数及 `custom` 或 `stock`。成功的一次性启动也报告 `custom`。

## IPC 契约

[ipc.rs](../crates/mu5250-proto/src/ipc.rs) 定义 `/var/run/mu5250d.sock` 上的 Unix 流套接字协议。服务端应限制本地套接字访问权限，按连接管理订阅。每个 `IpcMessage` 都是一行 UTF-8 JSON，编码以 LF 结束，解码也接受 CRLF。帧上限 1 MiB，含行尾。使用 `encode_line`、`decode_line` 或同一缓冲读取器上的 `read_from`。超长帧关闭连接，半帧 EOF 返回错误。

请求与响应带同一 `u64` 编号，连接内尚未结束的请求编号应唯一。事件可插入任意两个响应之间。命令成功默认返回 `ok`，失败返回 `error`、错误码和可读说明。短信正文中的换行由 JSON 转义。示例中的两行分别是请求和响应。

```jsonl
{"type":"request","id":42,"data":{"op":"set_charge_policy","policy":2}}
{"type":"response","id":42,"data":{"result":"ok"}}
```

| 模块 | 请求 `data.op` | 主要参数或结果 |
| --- | --- | --- |
| 状态 | `get_status`、`subscribe`、`unsubscribe` | 查询返回 `status`，订阅使用正整数 `interval_ms`，后续推送 `telemetry` |
| 蜂窝 | `redial`、`set_network_mode`、`lock_bands`、`unlock_bands` | 按当前制式重拨，切换 `mode`，或传入 `bands` 中的 LTE/NR 频段数组 |
| Wi-Fi | `set_wifi_enabled`、`set_wifi_config` | `enabled` 或完整 `config` |
| 电源与屏幕 | `set_charge_policy`、`set_brightness`、`set_screen_power` | 对应 `policy`、`percent`、`on` |
| 代理 | `start_proxy`、`stop_proxy`、`set_proxy_mode` | 启动指定 `engine` 或切换 `mode` |
| 短信 | `list_sms`、`send_sms`、`delete_sms` | 列表按 `slot` 查询，发送提交 `message`，删除按 `slot` 和短信 `id` 定位 |
| 卡槽 | `list_sim_slots`、`switch_sim_slot`、`get_euicc_info` | 返回 `sim_slots`，按 `slot` 切换或读取 `euicc_info` |
| Profile | `list_esim_profiles`、`enable_esim_profile`、`disable_esim_profile`、`rename_esim_profile`、`delete_esim_profile` | 列表按槽位查询，操作按 `slot` 和 `iccid` 定位，重命名传 `nickname` |
| 安装 | `download_and_install_esim_profile` | 传 `slot`、`activation_code` 和可选 `confirmation_code`，返回 `esim_installed` |
| 通知 | `list_esim_notifications`、`report_esim_notification` | 查询槽位内通知，按 `slot` 和 `sequence` 上报 |
| 系统 | `switch_to_stock`、`reboot`、`shutdown` | 热回退、重启、关机 |

事件的 `data.event` 取值为 `telemetry`、`sms_received`、`sim_slots_changed`、`esim_profiles_changed`、`esim_notification_pending`、`esim_download_progress` 或 `stock_fallback`。下载进度以 `request_id` 关联发起请求，最终成功或失败以对应响应为准。

```jsonl
{"type":"request","id":9,"data":{"op":"download_and_install_esim_profile","slot":2,"activation_code":"LPA:1$smdp.example$Travel_1.hk:abc"}}
{"type":"event","data":{"event":"esim_download_progress","request_id":9,"slot":2,"stage":"installing"}}
{"type":"response","id":9,"data":{"result":"esim_installed","slot":2,"iccid":"8986001234567890123"}}
```
