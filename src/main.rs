#[cfg(windows)]
mod app;
#[cfg(windows)]
mod backend;
#[cfg(windows)]
mod device;
#[cfg(windows)]
mod feedback;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use std::io::IsTerminal;
    use std::process::ExitCode;

    let mut args = std::env::args();
    match args.nth(1).as_deref() {
        Some("--help" | "-h") => {
            println!(
                "wslplug {}\n在 Windows 终端中管理接入 WSL 2 的 USB 设备。\n用法：wslplug",
                env!("CARGO_PKG_VERSION")
            );
            return ExitCode::SUCCESS;
        }
        Some(action @ (backend::SHARE_FLAG | backend::UNSHARE_FLAG)) => {
            let result = match (args.next(), args.next(), args.next()) {
                (Some(selector), None, None) => backend::run_admin_mode(action, &selector, None),
                (Some(selector), Some(id), None) if let Ok(pid) = id.parse::<u32>() => {
                    backend::run_admin_mode(action, &selector, Some(pid))
                }
                _ => Err("缺少共享设备的标识。".into()),
            };
            return match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("wslplug: {error}");
                    ExitCode::FAILURE
                }
            };
        }
        Some(option) => {
            eprintln!("无法识别参数 {option}。使用 wslplug --help 查看用法。");
            return ExitCode::FAILURE;
        }
        None => {}
    }
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        eprintln!("请在交互式 Windows 终端中运行 wslplug。");
        return ExitCode::FAILURE;
    }
    match ui::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("wslplug: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("请从 Windows 终端运行 wslplug。");
    std::process::ExitCode::FAILURE
}
