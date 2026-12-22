# MU5250 小屏

Linux 版使用 Slint 软件渲染、DRM KMS 和 evdev。显示尺寸为 320 × 480，RGB565。构建时将英文、数字、符号字形和导航图标嵌入程序。目标板无需桌面环境、libdrm 或系统字体。

## 运行

| 命令 | 行为 |
| --- | --- |
| `mu5250-ui` | 连接 `/var/run/mu5250d.sock`。使用 `--socket <path>` 可以指定其他 Unix Socket |
| `mu5250-ui --bootsplash` | 读取 `/tmp/.mu5250-boot-stage`，每次写一行，例如 `65\|Starting network` |
| `mu5250-ui --charger` | 从电池 sysfs 获取电量和功率。短按电源键切换屏幕，长按 1200 ms 写入 `/tmp/.mu5250-charger-poweron` 并退出 |
| `mu5250-ui --bench` | 使用示例数据离屏绘制 60 帧，四个标签页、启动页和充电页各 10 帧，输出软件渲染耗时 |

切换启动画面时，启动器向启动画面进程发送 `SIGUSR1`，随即启动主界面。启动画面会显示 100%，放弃 DRM Master，保持旧帧缓冲映射，直到观察到新的 CRTC 帧缓冲 ID 或等待满 3 秒。主界面在第一帧写好后绑定 CRTC。

主界面默认亮度 60%，30 秒无操作自动息屏。亮度同时更新本机背光并通过 IPC 上报。息屏超时选项在当前进程内生效。息屏后先渐暗、提交黑帧、释放唤醒锁，再暂停遥测订阅。前 10 分钟支持双击触屏或电源键唤醒，之后关闭触控手势，仅使用电源键唤醒。两个阶段都保留 CRTC 绑定，由内核在 s2idle 期间处理面板时钟。

SIM 页支持上下滚动。动态文本保留可显示的 ASCII 内容，常见中文运营商名称映射为英文。纯中文短信显示字符数，中英混排短信保留英文、数字和标点。切卡、启用 eSIM、网络和系统操作由守护进程处理。代理按钮对应 `SetProxyMode`。

## 离屏检查

从工作区根目录运行以下命令。macOS 默认绘制一帧后退出。压测结果反映运行命令的主机，板上 SPI 刷新需在实机测量。

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo test -p mu5250-ui
cargo run -p mu5250-ui --release -- --bench
```

设置 `MU5250_TEST_FRAMES` 为现有目录后执行离屏测试，可以查看六个页面的 RGB565 小端帧。测试已将画面旋转回阅读方向。

```sh
mkdir -p target/ui-preview
MU5250_TEST_FRAMES="$PWD/target/ui-preview" cargo test -p mu5250-ui all_screens_render
cat target/ui-preview/[0-5].rgb565 | ffmpeg -v error -y -f rawvideo \
  -pixel_format rgb565le -video_size 320x480 -i - \
  -vf "tile=3x2:padding=5:color=gray" -frames:v 1 target/ui-preview/screens.png
```
