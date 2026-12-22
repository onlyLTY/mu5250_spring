# mu5250d 与 mu5250-ctl

`mu5250d` 默认以 `monitor` 运行，配置文件为 `/data/mu5250_spring/config.toml`，Unix Socket 为 `/var/run/mu5250d.sock`，HTTP 为 `0.0.0.0:80`。原厂管理页面占用 80 端口时可换用其他端口。HTTP 接口可操作短信、eSIM 和关机，当前没有登录校验，监听地址应限定在可信管理网络。

```sh
mu5250d --mode monitor --http-addr 127.0.0.1:8080 --socket /tmp/mu5250d.sock
mu5250-ctl --socket /tmp/mu5250d.sock --json status
mu5250-ctl --socket /tmp/mu5250d.sock sim slots
mu5250-ctl --help
```

- `monitor` 读取 QMI、流量与电源，允许显式制式、频段、SIM、eSIM 和短信操作。禁止重拨、改动热点、LAN、代理、充电与屏幕硬件。
- `takeover` 由启动管理端完成原厂服务分流后启动。保留原厂 `hostapd`、`dnsmasq`、`ip`、`iw`、`insmod` 和 `nft`。`dnsmasq` 同时负责 DNS、IPv4 DHCP 和 IPv6 SLAAC 通告。Wi-Fi 凭据缺失时，需通过配置指定口令。缺少 `hostapd_cli` 时，守护进程通过网卡状态和 `iw` 读取热点信息。
- 热点就绪后，守护进程使用 `/data/mu5250_spring/lib/libmu5250_ipacm_shim.so` 启动原厂 `ipacm`。硬件加速不可用时继续使用内核转发，启动尝试至少间隔 15 秒。
- `switch-stock` 保存 `boot.mode = "stock"`，写入 `/tmp/mu5250/switch-stock`，释放接管资源并退出。启动管理端负责消费该标记并恢复被分流的服务。

## HTTP 契约

接管初始化完成且 `dnsmasq` 正常运行后，若配置启用了 Wi-Fi，健康检查还会确认 `hostapd` 正在运行且热点已启用。`ipacm` 和代理状态不影响健康检查。

`GET /api/health` 返回 `{"ok":true,"mode":"monitor"}` 或对应接管状态，未就绪时为 HTTP 503。`GET /api/status` 直接返回 `TelemetrySnapshot`，`GET /api/proxy/status` 直接返回其中的 `proxy`。`GET /api/ws` 每秒推送一个 JSON 文本帧，直接编码 [IpcEvent](../mu5250-proto/src/ipc.rs)。遥测帧的结构为 `{"event":"telemetry","snapshot":{…}}`，卡槽、短信和 Profile 事件可穿插到达。

`GET /api/config` 返回 [AppConfig](../mu5250-proto/src/config.rs)，隐藏 Wi-Fi 口令。`PUT /api/config` 提交完整配置，口令留空用 `null`，沿用现有值。`PUT /api/wifi/config` 直接提交 `WifiConfig`。启动管理字段由启动端维护。

其他请求返回 [IpcResponse](../mu5250-proto/src/ipc.rs)，按 `result` 区分结果。命令成功返回 `{"result":"ok"}`。列表和详情从 `messages`、`slots`、`profiles`、`notifications`、`info` 读取。处理失败时解析 `code`、`message`，参数错误用 400，模式冲突用 409，设备错误用 502。下表省略公共前缀 `/api/`。

| 方法与路径 | 请求 |
| --- | --- |
| POST modem/redial、modem/unlock-bands | 空 |
| POST modem/mode、modem/bands | `{"mode":"prefer_5g"}`、`{"lte":[1,3],"nr":[41,78]}` |
| POST wifi/toggle、power/charge-policy | `{"enabled":true}`、`{"policy":1}` |
| POST screen/brightness、screen/power | `{"percent":60}`、`{"on":true}` |
| POST proxy/start、proxy/stop、proxy/mode、proxy/subscription | `{"engine":"mihomo"}`、空、`{"mode":"rule"}`、`{"url":"https://…"}` |
| GET sms、esim/info、esim/profiles、esim/notifications | 查询参数 `?slot=1` 或 `?slot=2` |
| POST sms/send、DELETE sms/{slot}/{id} | `{"slot":1,"to":"10086","text":"…"}`、空 |
| GET sim/slots、POST sim/switch | 空、`{"slot":1}` |
| POST esim/enable、esim/disable、esim/delete、esim/rename | `{"slot":2,"iccid":"…"}`，改名另传 `nickname` |
| POST esim/download、esim/notifications/report | `{"slot":2,"activation_code":"LPA:1$…","confirmation_code":null}`、`{"slot":2,"sequence":1}` |
| POST system/switch-stock、system/reboot、system/shutdown | 空 |

## 透明代理

把引擎安装到 `/data/mu5250_spring/bin/`。默认配置是 `proxy/config.yaml` 或 `proxy/config.json`。手动提供配置时需启用 TPROXY 7895 和本机 Clash 控制器 `127.0.0.1:9090`。订阅更新接受完整的 Mihomo YAML 或 sing-box JSON，由对应引擎校验后替换。

规则模式首次启动时从 APNIC 下载分配记录，生成 `proxy/chnroute.txt` 和 `proxy/chnroute6.txt`。也可以预置这两个文件，每行一条 CIDR。全局模式跳过国内地址判断。直连模式及代理停用时撤销透明代理规则与策略路由。
