# mu5250_spring

面向中兴 ZTE MU5250 / U60 Pro 的轻量用户态接管方案。保留原厂 OpenWrt、内核和硬件驱动，用原生 Rust 进程管理蜂窝网络、Wi-Fi、充电、小屏与 eSIM。小屏采用 Slint 软件渲染，目标为 60 fps。数据面复用 IPAv5.5，代理可选 `mihomo` 或 `sing-box`。

**Milestone 1** 已实现配置、遥测、短信、eSIM 领域模型与 Unix Socket NDJSON 编解码。UI 可在内存中绘制一帧 320×480 RGB565 占位页。启动器、守护进程、QMI、系统适配和 IPACM shim 处于骨架阶段。当前产物用于开发验证，实机接管和回退流程见 [架构设计](docs/ARCHITECTURE.md)。

## 构建与验证

开发机需要 Rust 工具链、Zig、cargo-zigbuild、Make 和 `file`。本次在 Apple Silicon 上使用 Rust 1.99.0、Zig 0.17.1 和 cargo-zigbuild 0.24.1。

```sh
export PATH="$HOME/.cargo/bin:$PATH"
rustup target add aarch64-unknown-linux-musl
cargo install cargo-zigbuild --locked  # 已安装可跳过
cargo test --workspace
cargo zigbuild --target aarch64-unknown-linux-musl --workspace
./scripts/build-release.sh
```

脚本将六个静态链接的 AArch64 musl 程序和 `libmu5250_ipacm_shim.so` 写入 `dist/`，最后用 `file` 输出架构和文件类型。单独验证共享库可运行 `make -C native/ipacm-shim` 和 `file dist/libmu5250_ipacm_shim.so`。

| 包 | 产物和职责 |
| --- | --- |
| [mu5250-proto](crates/mu5250-proto/src/lib.rs) | 配置、遥测、NDJSON、短信和 eSIM 共享类型 |
| [mu5250-boot](crates/mu5250-boot) | `mu5250-boot` 负责启动与回退，`mu5250-bootctl` 设置启动模式 |
| [mu5250-daemon](crates/mu5250-daemon) | `mu5250d` 负责服务协调，`mu5250-ctl` 作为本地客户端 |
| [mu5250-qmi](crates/mu5250-qmi) | Rust QRTR/QMI 库和 `mu5250-qmi-cli` |
| [mu5250-sys](crates/mu5250-sys) | Linux 设备、网络及服务适配 |
| [mu5250-ui](crates/mu5250-ui) | `mu5250-ui` 小屏显示与输入 |
| [ipacm-shim](native/ipacm-shim) | Zig 交叉编译的 C 共享库，供原厂 `ipacm` 适配使用 |

## 配置与 IPC

[config.example.toml](config.example.toml) 与 `AppConfig::default()` 保持一致，测试会检查两者。默认启动模式为 `stock`，LAN 为 `192.168.0.1/24`，Wi-Fi 为 5 GHz、信道 149、EHT80，代理关闭。通过 `AppConfig::load` 与 `AppConfig::save` 读写 TOML，未指定的字段使用默认值。

IPC 约定套接字为 `/run/mu5250d.sock`。每行一个 JSON 对象，响应沿用请求编号，服务端可穿插推送事件。下面是订阅请求和确认响应。

```jsonl
{"type":"request","id":1,"data":{"op":"subscribe","interval_ms":1000}}
{"type":"response","id":1,"data":{"result":"ok"}}
```

[IPC 契约与示例](docs/ARCHITECTURE.md#ipc-契约) 列出操作名与消息规则。可单独运行 `cargo test -p mu5250-proto` 或 `cargo run -p mu5250-ui` 检查协议和离屏渲染。

## Slint 交叉编译

`slint` 和 `slint-build` 固定为 **1.13.1**。运行库关闭默认特性，仅启用 `compat-1-2`、`renderer-software`、`std`。`build.rs` 通过 `EmbedForSoftwareRenderer` 静态编译页面及字形。构建主机需有可用字体。

在本仓库的 musl 交叉构建中，1.19.1 的 `fontique` 引入 `yeslogic-fontconfig-sys`，会尝试通过 pkg-config 查找目标端的原生 Fontconfig，导致裸 Zig 工具链构建失败。升级时需重新核对依赖树、离屏渲染测试和 musl 链接结果。
