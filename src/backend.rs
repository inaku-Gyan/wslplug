use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::ptr::null_mut;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, ERROR_SUCCESS, WAIT_OBJECT_0};
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetExitCodeProcess, INFINITE, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    IsUserAnAdmin, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::device::{Device, is_guid, parse_state};

pub const SHARE_FLAG: &str = "--bind-device-instance";
pub const UNSHARE_FLAG: &str = "--unbind-share";

#[derive(Debug)]
pub struct Distro {
    pub name: String,
    pub running: bool,
    pub default: bool,
}

pub struct Snapshot {
    pub usb: Result<Vec<Device>, String>,
    pub wsl: Result<Vec<Distro>, String>,
}

pub enum AttachMode {
    Shared,
    AllowShare,
    Reconnect(String),
}

pub enum Action {
    Attach(AttachMode),
    Detach,
    Unshare(String),
}

pub struct Change {
    pub instance_id: String,
    pub distribution: Option<String>,
    pub action: Action,
}

pub enum Job {
    Refresh,
    Change(Change),
}

pub struct Reply {
    pub snapshot: Snapshot,
    pub outcome: Option<Result<String, String>>,
}

pub fn start() -> io::Result<(Sender<Job>, Receiver<Reply>)> {
    let (send_job, jobs) = mpsc::channel();
    let (send_reply, replies) = mpsc::channel();
    thread::Builder::new()
        .name("usbipd".into())
        .spawn(move || {
            for job in jobs {
                let outcome = match job {
                    Job::Refresh => None,
                    Job::Change(change) => Some(apply(change)),
                };
                let snapshot = Snapshot {
                    usb: usbipd_path().and_then(|path| devices(&path)),
                    wsl: read_wsl(),
                };
                if send_reply.send(Reply { snapshot, outcome }).is_err() {
                    break;
                }
            }
        })?;
    Ok((send_job, replies))
}

pub fn target_distro<'a>(
    distros: &'a [Distro],
    selection: Option<&str>,
) -> Result<&'a Distro, String> {
    if let Some(name) = selection {
        let distro = distros
            .iter()
            .find(|distro| distro.name == name)
            .ok_or_else(|| format!("找不到 WSL 2 发行版 {name}。用 W 选择执行环境。"))?;
        return if distro.running {
            Ok(distro)
        } else {
            Err(format!("等待 {name} 启动。"))
        };
    }
    distros
        .iter()
        .find(|distro| distro.default && distro.running)
        .or_else(|| distros.iter().find(|distro| distro.running))
        .ok_or_else(|| "请先打开一个 WSL 2 终端。".into())
}

fn apply(change: Change) -> Result<String, String> {
    let usbipd = usbipd_path()?;
    match change.action {
        Action::Attach(mode) => attach(
            &usbipd,
            &change.instance_id,
            change.distribution.as_deref(),
            mode,
        ),
        Action::Detach => {
            let device = find_device(&usbipd, &change.instance_id)?;
            if device.attached() {
                let bus = device.bus().ok_or("设备当前没有可用的 BUSID。")?;
                usbipd_command(&usbipd, &["detach", "--busid", bus])?;
            }
            let details = if device.is_forced {
                "。设备处于强制共享，取消共享后可在 Windows 使用。"
            } else {
                "，可以在 Windows 使用。"
            };
            Ok(format!("{} 已断开{details}", device.description))
        }
        Action::Unshare(guid) => {
            let device = find_device(&usbipd, &change.instance_id)?;
            if device.attached() || device.persisted_guid.as_deref() != Some(guid.as_str()) {
                return Err("共享或接入状态已变化，请重新选择设备。".into());
            }
            request_admin(UNSHARE_FLAG, &guid)?;
            Ok(format!("{} 已取消共享。", device.description))
        }
    }
}

fn attach(
    usbipd: &Path,
    instance_id: &str,
    selection: Option<&str>,
    mode: AttachMode,
) -> Result<String, String> {
    let mut distro = target_distro(&read_wsl()?, selection)?.name.clone();
    let mut device = find_device(usbipd, instance_id)?;
    if let AttachMode::Reconnect(expected) = &mode
        && device.persisted_guid.as_ref() != Some(expected)
    {
        return Err("这台设备原有的共享记录已变化。".into());
    }
    if device.attached() {
        return Ok(format!("{} 已接入。", device.description));
    }
    let shared_now = device.persisted_guid.is_none();
    if shared_now {
        if !matches!(mode, AttachMode::AllowShare) {
            return Err("设备需要先共享。".into());
        }
        request_admin(SHARE_FLAG, instance_id)?;
        distro = target_distro(&read_wsl().map_err(shared_error)?, selection)
            .map_err(shared_error)?
            .name
            .clone();
        device = find_device(usbipd, instance_id).map_err(shared_error)?;
        if device.persisted_guid.is_none() {
            return Err("共享记录尚未建立，请刷新后重试。".into());
        }
    }
    if device.attached() {
        return Ok(format!("{} 已接入。", device.description));
    }
    let bus = device.bus().ok_or("设备当前没有可用的 BUSID。")?;
    let distribution_arg = format!("--wsl={distro}");
    usbipd_command(usbipd, &["attach", &distribution_arg, "--busid", bus]).map_err(|error| {
        if shared_now {
            shared_error(error)
        } else {
            error
        }
    })?;
    Ok(format!("{} 已接入 WSL 2。", device.description))
}

fn shared_error(error: String) -> String {
    format!("设备已共享。{error}")
}

fn devices(usbipd: &Path) -> Result<Vec<Device>, String> {
    let output = usbipd_command(usbipd, &["state"])?;
    parse_state(&output.stdout)
}

fn find_device(usbipd: &Path, instance_id: &str) -> Result<Device, String> {
    devices(usbipd)?
        .into_iter()
        .find(|device| device.instance_id == instance_id)
        .ok_or_else(|| "所选设备已拔出或 Windows 设备实例已变化。".into())
}

fn usbipd_path() -> Result<PathBuf, String> {
    let folder = install_value("APPLICATIONFOLDER")
        .map_err(|_| "请安装 usbipd-win 5.x，或修复现有安装。".to_string())?;
    if let Ok(version) = install_value("Version")
        && !version.to_string_lossy().starts_with("5.")
    {
        return Err(format!(
            "需要 usbipd-win 5.x，已安装 {}。",
            version.to_string_lossy()
        ));
    }
    let path = PathBuf::from(folder).join("usbipd.exe");
    if path.is_absolute() && path.is_file() {
        Ok(path)
    } else {
        Err("找不到已安装的 usbipd.exe，请修复 usbipd-win 安装。".into())
    }
}

fn read_wsl() -> Result<Vec<Distro>, String> {
    let mut directory = vec![0_u16; 32768];
    // The buffer is writable for the full size supplied to GetSystemDirectoryW.
    let len =
        unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) } as usize;
    if len == 0 || len >= directory.len() {
        return Err("无法读取 Windows 系统目录。".into());
    }
    let wsl = PathBuf::from(OsString::from_wide(&directory[..len])).join("wsl.exe");
    let result = run_command(
        command(&wsl)
            .env("WSL_UTF8", "1")
            .args(["--list", "--verbose"]),
        "读取 WSL 发行版",
    )?;
    Ok(parse_wsl(&decode(&result.stdout)))
}

fn parse_wsl(output: &str) -> Vec<Distro> {
    // The WSL CLI emits a default marker and English state names in its verbose table.
    output
        .lines()
        .filter_map(|row| {
            let default = row.starts_with("* ");
            let row = row
                .strip_prefix("* ")
                .or_else(|| row.strip_prefix("  "))?
                .trim_end();
            let (columns, version) = row.rsplit_once(char::is_whitespace)?;
            if version != "2" {
                return None;
            }
            let (name, state) = columns.trim_end().rsplit_once(char::is_whitespace)?;
            Some(Distro {
                name: name.trim().to_owned(),
                running: state == "Running",
                default,
            })
        })
        .collect()
}

fn command(executable: &Path) -> Command {
    let mut command = Command::new(executable);
    command
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null());
    command
}

fn usbipd_command(executable: &Path, arguments: &[&str]) -> Result<Output, String> {
    run_command(
        command(executable).args(arguments),
        &format!("usbipd {}", arguments[0]),
    )
}

fn run_command(command: &mut Command, operation: &str) -> Result<Output, String> {
    let output = command
        .output()
        .map_err(|error| format!("{operation}：{error}"))?;
    if output.status.success() {
        return Ok(output);
    }
    let stderr = decode(&output.stderr);
    let stdout = decode(&output.stdout);
    let details = stderr
        .lines()
        .chain(stdout.lines())
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if details.is_empty() {
        Err(format!("{operation} 失败（{}）。", output.status))
    } else {
        Err(format!("{operation}：{details}"))
    }
}

fn decode(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.iter().take(128).any(|byte| *byte == 0) {
        let bytes = bytes.strip_prefix(&[0xff, 0xfe]).unwrap_or(bytes);
        let words: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        String::from_utf16_lossy(&words)
    } else {
        String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).into_owned()
    }
}

fn install_value(name: &str) -> io::Result<OsString> {
    let key = wide(OsStr::new(r"SOFTWARE\usbipd-win"));
    let name = wide(OsStr::new(name));
    let mut data = vec![0_u16; 32768];
    let mut size = (data.len() * 2) as u32;
    // The strings are null-terminated and the output buffer holds size bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            null_mut(),
            data.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(OsString::from_wide(
            &data[..(size as usize / 2).saturating_sub(1)],
        ))
    } else {
        Err(io::Error::from_raw_os_error(status as i32))
    }
}

pub fn run_admin_mode(action: &str, selector: &str) -> Result<(), String> {
    // This query checks the current token and needs no arguments.
    if unsafe { IsUserAnAdmin() } == 0 {
        return Err("共享操作需要管理员授权。".into());
    }
    let usbipd = usbipd_path()?;
    match action {
        SHARE_FLAG => {
            // Re-resolve the intended device after UAC, when BUSID may have changed.
            let device = find_device(&usbipd, selector)?;
            if device.persisted_guid.is_none() {
                let bus = device.bus().ok_or("设备当前没有可用的 BUSID。")?;
                usbipd_command(&usbipd, &["bind", "--busid", bus])?;
            }
        }
        UNSHARE_FLAG if is_guid(selector) => {
            let current = devices(&usbipd)?
                .into_iter()
                .find(|device| device.persisted_guid.as_deref() == Some(selector));
            if let Some(device) = current {
                if device.attached() {
                    return Err("请先断开设备，再取消共享。".into());
                }
                usbipd_command(&usbipd, &["unbind", "--guid", selector])?;
            }
        }
        _ => return Err("无效的共享操作。".into()),
    }
    Ok(())
}

fn request_admin(action: &str, selector: &str) -> Result<(), String> {
    // An already elevated session can report the command's stderr directly.
    if unsafe { IsUserAnAdmin() } != 0 {
        return run_admin_mode(action, selector);
    }
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let executable = wide(executable.as_os_str());
    let verb = wide(OsStr::new("runas"));
    let parameters = wide(OsStr::new(&format!(
        "{action} {}",
        quote_argument(selector)
    )));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        lpVerb: verb.as_ptr(),
        lpFile: executable.as_ptr(),
        lpParameters: parameters.as_ptr(),
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        nShow: SW_HIDE,
        ..Default::default()
    };
    // All pointer targets stay alive until ShellExecuteExW returns.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
            return Err("已取消管理员授权。".into());
        }
        return Err(format!("无法请求管理员授权：{error}"));
    }
    if info.hProcess.is_null() {
        return Err("Windows 未返回共享进程句柄。".into());
    }
    let mut code = 0;
    // The returned process handle is owned by us until CloseHandle.
    let completed = unsafe {
        let completed = WaitForSingleObject(info.hProcess, INFINITE) == WAIT_OBJECT_0
            && GetExitCodeProcess(info.hProcess, &mut code) != 0;
        CloseHandle(info.hProcess);
        completed
    };
    if !completed || code != 0 {
        return Err("共享操作未完成。请检查设备状态或在管理员终端查看 usbipd 的错误。".into());
    }
    Ok(())
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

fn quote_argument(value: &str) -> String {
    let mut output = String::from("\"");
    let mut slashes = 0;
    for character in value.chars() {
        if character == '\\' {
            slashes += 1;
        } else {
            let count = if character == '"' {
                slashes * 2 + 1
            } else {
                slashes
            };
            output.extend(std::iter::repeat_n('\\', count));
            output.push(character);
            slashes = 0;
        }
    }
    output.extend(std::iter::repeat_n('\\', slashes * 2));
    output.push('"');
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_selection_handles_wsl1_and_stopped_distributions() {
        let output = concat!(
            "  NAME             STATE           VERSION\r\n",
            "* Ubuntu           Stopped         2\r\n",
            "  Debian Work      Running         2\r\n",
            "  Legacy           Running         1\r\n",
        );
        let utf16: Vec<u8> = output.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let distros = parse_wsl(&decode(&utf16));
        assert_eq!(distros.len(), 2);
        assert_eq!(target_distro(&distros, None).unwrap().name, "Debian Work");
        assert!(target_distro(&distros, Some("Ubuntu")).is_err());
        assert_eq!(
            target_distro(&distros, Some("Debian Work")).unwrap().name,
            "Debian Work"
        );
    }
}
