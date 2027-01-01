# MU5250 B31 固件性能排查

2027-01-02，在一台运行 Spring 的 MU5250 上核对了只读系统分区、原厂启动脚本、设备树、驱动计数和基带回包。固件为 `BD_CNMU5250V1.0.0B31`，SoC ID 556，OpenWrt 23.05.4，内核 5.15.194-perf。设备已运行约 4 天 7 小时，Mihomo 在运行，热点为 5 GHz 信道 149、80 MHz，USB 未接主机。

**优先查蜂窝下行合包和 Wi-Fi 中断落核。** 前者有原厂配置、基带回包与驱动计数三方面的差异，后者在两次采样中都能复现。代理用户还值得单测 Mihomo 的 CPU 开销。下文的原厂值来自固件文件，实测值来自接管模式，未切回原厂跑对照测速。

## 两次自然流量采样

| 指标 | 30.13 秒 | 30.26 秒 |
| --- | ---: | ---: |
| rmnet_data0 收包数 | 33,066 | 44,019 |
| rmnet_data0 接收字节 | 28,773,219 | 40,283,205 |
| rmnet 合包输入 / 合包数 | 0 / 0 | 0 / 0 |
| IPA Q6 → WLAN 硬件下行字节 | 56,339 | 2,747 |
| GSI 中断，全部由 CPU2 接收 | 16,182 | 20,657 |
| CPU2 的 NET_RX 次数 / 四核总次数 | 23,679 / 40,010 | 30,480 / 51,599 |
| Wi-Fi CE3 + CE7 中断，全部由 CPU1 接收 | 2,429 | 2,962 |
| 四核 softnet 丢包 / time_squeeze 增量 | 0 / 0 | 0 / 0 |
| rmnet_ipa0、rmnet_data0、wlan2 根队列丢包增量 | 0 | 0 |

两段流量均来自设备当时的业务。接口计数、硬件转发计数和中断次数口径不同。NET_RX 占比反映软中断执行次数分布，各核忙碌率另从 `/proc/stat` 计算，两个窗口最忙的 CPU2 分别为 32.1% 和 26.7%。

## 优先验证的三项

### 1. 蜂窝下行合包

- 原厂 `/etc/data/netmgr_config.xml` 的 `sdxpinn` 段设置双向 QMAPv5、下行 30 包 / 32000、GRO、RSC 和 RSB。两条 ingress 均设为 32000 / 500 / 30，中断调节为 16 / 20，和 [ipa.rs](../crates/mu5250-sys/src/ipa.rs) 的数组一致。设备内核导出的 `msm_rmnet.h` 确认 ingress 类型 0 为合包端点，1 为普通端点。
- 通过 `RMNET_IOCTL_GET_EPID` 确认接口号为 1，EP pair 为 2 / 30。对 embedded 端点 4 / 1 两次发送 WDA Get Data Format（0x0021），结果一致。按 [libqmi 的 WDA 字段定义](https://raw.githubusercontent.com/linux-mobile-broadband/libqmi/main/data/qmi-service-wda.json)，0x11–0x13 为 2 / 9 / 9，下行包数 0x15 为 30，下行大小 0x16 为 `3f 00 00 00` 即 63，上行 0x17、0x18 为 1 / 64512。B31 对 63 的具体解释还需同端点原厂回读，不能据此推算实际包长或限速。
- 两个 rmnet 接口均显示 `rx-gro-hw: on`，IPA 已注册 `APPS_WAN_COAL_CONS`。但 `ethtool -S rmnet_data0` 在七百多万收包时，Coalescing packets received、Coalesced packets、TCP/UDP 合包帧均为零。DL chaining 多个区间有计数，不能把这个现象扩大为所有聚合都失效。
- [wda.rs](../crates/mu5250-qmi/src/wda.rs) 只比较 link、ul、dl，三者匹配就返回。`wda-check` 也只展示这三项。原厂 `netmgrd` 含 WDS 按链路查询和设置 coalescing 的函数名及日志，也含关闭 RSC/RSB 的分支。[wds.rs](../crates/mu5250-qmi/src/wds.rs) 当前拨号流程没有对应查询。[ipa.rs](../crates/mu5250-sys/src/ipa.rs) 对 SET_OFFLOAD 忽略返回值，V2 设置也没有逐端点检查返回状态。

**先做什么**　给 `wda-check` 增加可选字段和实际 EP 查询，记录 WDS 每条链路的协商结果及内核端点返回状态。用原厂和接管模式分别跑设备本机 TCP 下载、代理下载和 UDP 流量。若原厂同样返回 63 或合包也始终为零，就降低这一项优先级。以每 GiB CPU 时间、合包增量和吞吐共同判断，保留现有避免重复 SET 的逻辑。

### 2. Wi-Fi IRQ 和蜂窝 RPS

[power.rs](../crates/mu5250-sys/src/power.rs) 先把 PCIe MSI 分给 CPU1、GSI 和 IPA 分给 CPU2。[wifi.rs](../crates/mu5250-sys/src/wifi.rs) 再把 CE3、CE7 分给 CPU3。两路 `smp_affinity_list` 均回读为 3，`effective_affinity_list` 为空。两段采样合计 5,391 次中断都落在 CPU1。应先检查 PCIe 父中断路由及驱动是否支持逐向量迁移，用实际增量验收分核。

原厂 `/etc/init.d/netmgrd` 的 reload 分支将 `rmnet_ipa0/rx-0` 设为十六进制 8、`rmnet_data*/rx-0` 设为 6。实机父接口四个队列为 0，子接口为 b，wlan2 五个队列为 e。[net.rs](../crates/mu5250-sys/src/net.rs) 明确让子接口绕开 CPU2。按 [Linux RPS 文档](https://docs.kernel.org/networking/scaling.html)，RPS 可以把协议处理转交给其他 CPU，也增加跨核中断。

**如何对照**　固定 GSI，先只把父接口 rx-0 从 0 改为 8，保留子接口 b，再测试 8 / 6，最后回到 0 / b。逐轮比较 CPU2 软中断时间、各核忙碌率、吞吐及满载延迟。开机以来 CPU2 累计 8,835 次 time_squeeze，占四核约 99.2%，但两次采样都没有新增。当前预算为 600 包、16000 微秒，暂不扩大。[内核文档](https://docs.kernel.org/admin-guide/sysctl/net.html) 说明两项都会限制单轮轮询。

### 3. 代理处理开销

第二个窗口按单核 100% 计算，Mihomo 占 31.0%，mu5250d 占 6.7%，ipacm 占 0.9%，小屏进程接近 0%。可用内存约 1.15 GiB，256 MiB ZRAM 未使用，内存 PSI 累计为零。[proxy.rs](../crates/mu5250-sys/src/proxy.rs) 设置的 `GOGC=50`、`GOMEMLIMIT=96MiB` 已在进程环境中确认。

先固定同一节点、规则和流量，对比 GOGC 50 与 100。如有 GC 数据显示软限制频繁触发，再单测内存限制 96 与 160 MiB。记录进程 CPU、RSS、GC 周期和负载下延迟。按 [Go GC 指南](https://go.dev/doc/gc-guide)，内存软限制与进程 RSS 口径不同，当前读数不足以判定 GC 是瓶颈。

## 另外四项，按使用场景测试

| 场景 | 原厂与实机证据 | 验证方法 |
| --- | --- | --- |
| USB 直连 | 原厂 `/sbin/start_usb` 创建 `gsi.ecm` 和 `gsi.rndis`，工厂 IPACM XML 含 ecm0、rndis0。当前 [USB 自动模式](../crates/mu5250-sys/src/power/usb.rs) 绑定 `ncm.0`，qmult 32，[接管 XML](../crates/mu5250-sys/src/lan.rs) 缺少这两个接口。采样时 UDC 为 not attached | 高频使用 USB 时优先做。保留 NCM，另测与主机兼容的 GSI 模式，同时核对 USB 枚举速度、IPACM 接口、`ipa_usb/state_info` 和 Q6 ↔ USB 字节增量 |
| 单客户端 Wi-Fi 峰值 | 149 / 80 MHz 与原厂保存的 hostapd 配置相同。当前监管域下 100–144 禁用，36–64 中 52–64 要求雷达检测。驱动列出 160 MHz，EHT 160 的 NSS 项却报告 0 | 先用局域网双向传输比较 149 / 80 和 36 / 80，再测试合规的 36 / 160。以 AP 运行带宽、终端协商及实测速率共同确认。基准必须涵盖雷达检测和回退 |
| 上传占满时下载、交互变慢 | 原厂 `tcp_ack_prio=1`，实机 `Uplink priority packets` 为 0。Spring 的 rmnet_data0 为根 fq_codel，rmnet_ipa0 为 mq 加 fq_codel。优先包计数的覆盖范围需验证 | 先对照纯下载与双向并发，测 RTT P95、重传、各队列发包和优先包增量。仅当上传竞争显著时再检查原厂 ACK 分类和队列映射 |
| 双栈 MTU | 原厂 `set_net_dev_mtu_to_max_v4_v6=1`，Spring [wan()](../crates/mu5250-sys/src/net.rs) 取两者较小值，缺失时回退 1400。实机接口为 1400 | 先记录 WDS 两族 MTU 及各自路径 MTU。两族相同时跳过。不同则分别验证大包、重传与 MSS，避免全局强设 1500 |

## 已经生效的设置和温控边界

- **Wi-Fi 直连卸载**　`/sys/kernel/debug/ipa/hw_stats/tethering` 中 Q6 DL NLO → WLAN2 累计 IPv4 约 20.92 GB、IPv6 约 0.83 GB，反向也有计数。工厂和接管 NAT、IPv6 CT 表均为 HYBRID、各 4096 项。WDI3 的 TX、TX1、RX ringFull 都为零。直连与代理应分开测。
- **Wi-Fi 驱动**　直接读取只读根分区的原始 INI 得到 `gIPAConfig=0x46d` 和 `TSOEnable=0`。原厂 `/lib/wifi/qcacld32.sh` 的 117–138、2043–2083 行在非 Rome、perf 内核和单 AP 模式下改为 `0x6d`，仅 EHT320 或双链路 EHT160 分支将两条主 TX 环扩大到 6144。当前持久层、RAM 配置和驱动 `/sys/kernel/debug/wlan/ini_config` 均为 0x6d，主环 4096，GRO、FISA 和流量分流均已开启。单 AP EHT80 保留现值。
- **CPU 和 DDR**　[启动白名单](../crates/mu5250-boot/src/rc_common.rs) 保留 S98postboot，`/etc/scripts/init.post_boot.sh` 已设 schedutil、最低 691.2 MHz 和 DDR bwmon。实机最高 2208 MHz、调频间隔 1000 微秒，DDR 采样 4 ms、窗口 48 ms，分区表匹配设备树类型 7。固件中另有 `zte_cpu_balance_set.sh` 设置 performance 和 RPS f，找到的调用点在 `/etc/data/ippt.sh` 的特定 IP 透传免 SNAT 分支。无需为常规路由启用这组参数。
- **温控**　设备树 `/proc/device-tree/soc/thermal-zones` 中 sys-therm-1/2 为 60、65、69、80 °C，绑定 LTE/NR 功放相关 cooling device。sys-therm-4 为 60、63、67、80 °C，绑定 modem LTE/NR。Spring 已统一提高到 66、70、74、80 °C。三个温区的四档均为 passive，80 °C 也是被动调节档。采样时相关 cooling device 状态为 0。持续负载测试应记录这三个温区和实际限频状态，优先保留设备树保护值，避免继续抬高阈值。

## 复测

主机在仓库根目录运行 [只读采样脚本](../scripts/perf-sample.py)，需要 Python 3 和可用的 SSH 密钥。脚本只读取计数器，不生成测速流量。默认目标为 `root@192.168.0.1`。

```sh
python3 scripts/perf-sample.py --seconds 30
```

固定客户端位置、供电、起始温度、蜂窝频段和测试端点。分别测局域网、蜂窝直连、蜂窝代理和 USB。每项预热后交替跑基准与候选配置各三轮，同时从客户端记录吞吐和负载下 RTT P95。只在收益超过同一配置的轮间波动且丢包、延迟和温度可接受时保留改动。脚本省略零增量的 IPA 路径，温度只取首尾两点。WDA 原始回包由单独的临时查询程序取得，设备端程序已清理。
