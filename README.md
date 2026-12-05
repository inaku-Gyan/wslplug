# wslplug

在 Windows 终端里，把 USB 设备接入 WSL 2。设备列表随插拔更新，也能查看和撤销已拔出设备的共享。

## 启动

需要 Windows 11、Rust stable、`usbipd-win` 5.x 和至少一个 WSL 2 发行版。先打开一个 WSL 2 终端，再从 Windows PowerShell 运行。 [Microsoft 安装说明](https://learn.microsoft.com/windows/wsl/connect-usb)

```powershell
cargo run --locked
```

执行 `cargo build --release --locked` 可生成 `target/release/wslplug.exe`。

| 按键 | 操作 |
| --- | --- |
| `↑` `↓` | 选择设备 |
| `A` | 接入 WSL 2。首次接入会共享设备 |
| `D` | 关闭所选设备的自动重连，并断开现有连接 |
| `U` | 撤销已断开设备的共享，包括已拔出的设备 |
| `T` | 切换已共享设备的自动重连 |
| `W` | 浏览运行接入命令的 WSL 2 发行版，按 `Enter` 选定 |
| `R` | 立即刷新设备和发行版状态 |
| `Q` | 退出 TUI。WSL 可以继续使用已接入的设备 |

按 `A` 或 `U` 即提交操作。共享和撤销共享需要管理员权限，Windows 会在需要提权时直接显示 UAC 授权提示。

## 自动重连与多个发行版

`T` 开启后，设备重新出现或 WSL 2 恢复运行时会自动接入。规则跟踪 `usbipd-win` 的共享记录，并在接入时读取设备当前的 `BUSID`。Windows 将换口后的设备识别为新实例时，重新共享和开启重连即可。

`W` 的自动模式优先使用正在运行的默认 WSL 2 发行版。手动指定后，重连会等待该发行版启动。选择决定接入命令在哪里执行，接入的设备可供所有 WSL 2 发行版访问。

重连规则、发行版选择和操作消息都在当前 TUI 进程的内存里。每次启动时重新读取 `usbipd-win` 的设备和共享状态，重连默认关闭，发行版设为自动。显式共享的授权由 `usbipd-win` 持久保存，按 `U` 撤销。

## 验证

运行 `cargo test --locked` 检查设备身份、发行版选择和重连流程。真机验收可用 USB 串口或开发板。按 `A` 接入后，在 WSL 中用 `lsusb` 检查枚举并完成一次设备读写，再按 `D` 验证 Windows 恢复访问。
