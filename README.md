# wslplug

在 Windows 终端里，把 USB 设备接入 WSL 2。设备列表随插拔更新，也能查看和撤销已拔出设备的共享。

## 启动

需要 Windows 11、Rust stable、`usbipd-win` 5.x 和至少一个 WSL 2 发行版。先打开一个 WSL 2 终端，再从 Windows PowerShell 运行。 [Microsoft 安装说明](https://learn.microsoft.com/windows/wsl/connect-usb)

```powershell
cargo run --locked
```

| 按键                   | 操作                                   |
| ---------------------- | -------------------------------------- |
| `↑` / `↓`              | 选择设备并展开其状态行                 |
| `←` / `→`              | 选择目标状态或重连开关                 |
| `Enter`                | 应用高亮项                             |
| `R`                    | 立即刷新设备和 WSL 2 状态              |
| `Q` / `Esc` / `Ctrl+C` | 退出 TUI。WSL 可以继续使用已接入的设备 |

状态行显示在选中的设备下方。灰字表示设备当前之外的状态，彩色方括号标记预选位置。换设备时会丢弃尚未应用的选择。

- 「未共享」撤销共享授权，当前连接随之断开。
- 「已共享」保留或创建共享授权。主动断开时同时关闭该设备的自动重连。
- 「已接入」把设备接入 WSL 2，首次接入会先共享设备。

需要提权时，Windows 直接显示 UAC 授权提示。

## 自动重连

选中状态行右侧的「重连」后按 `Enter` 切换开关。关闭时用灰字显示，切换后焦点留在开关上。首次开启时，如果设备尚未共享，Windows 会请求共享授权。授权并完成共享后开启重连。

开启后，设备在线且有任一 WSL 2 发行版运行时，TUI 会尝试自动接入。规则跟踪 `usbipd-win` 的共享记录，并在接入时读取设备当前的 `BUSID`。Windows 将换口后的设备识别为新实例时，重新共享和开启重连即可。

`usbipd-win` 自动选择一个运行中的 WSL 2 发行版执行接入。接入的设备可供所有 WSL 2 发行版访问。

重连规则和操作消息都在当前 TUI 进程的内存里。每次启动时重新读取 `usbipd-win` 的设备和共享状态，重连默认关闭。显式共享的授权由 `usbipd-win` 持久保存。

## 常用开发指令

```sh
cargo fmt
cargo clippy
cargo check
cargo test

# 启动
cargo run

# 构建 release 并安装到本机
cargo install --path .
```

## 验证

真机验收可用 USB 串口或开发板。应用「已接入」后，在 WSL 中用 `lsusb` 检查枚举并完成一次设备读写，再应用「已共享」验证 Windows 恢复访问。
