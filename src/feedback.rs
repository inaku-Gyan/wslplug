use std::time::{Duration, Instant};

use crate::backend::{Action, AttachMode};
use crate::device::Device;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Success,
    Busy,
    Waiting,
    Error,
}

pub type Message = (String, Tone);

const SUCCESS_TIME: Duration = Duration::from_secs(3);

pub struct Feedback {
    pub output: String,
    message: Message,
    expires: Option<Instant>,
    // Only unresolved operations can be reconciled by a later snapshot.
    pending: Option<Action>,
}

impl Action {
    pub fn progress(&self) -> &'static str {
        match self {
            Self::Attach(AttachMode::Reconnect(_)) => "正在自动接入 WSL 2…",
            Self::Attach(AttachMode::AllowShare) => "正在共享并接入 WSL 2…",
            Self::Attach(_) => "正在接入 WSL 2…",
            Self::Share => "正在共享…",
            Self::ShareForReconnect => "正在共享设备以开启自动重连…",
            Self::Detach => "正在断开…",
            Self::Unshare(_) => "正在取消共享…",
        }
    }

    fn achieved(&self, device: Option<&Device>) -> bool {
        match self {
            Self::Attach(AttachMode::Reconnect(guid)) => {
                device.is_some_and(|d| d.attached() && d.share_guid() == Some(guid))
            }
            Self::Attach(_) => device.is_some_and(Device::attached),
            Self::Detach => device.is_some_and(|d| !d.attached()),
            Self::Share => device.is_some_and(|d| d.persisted_guid.is_some()),
            Self::Unshare(_) => device.is_none_or(|d| d.persisted_guid.is_none()),
            // Enabling the rule additionally requires an explicit confirmed GUID.
            Self::ShareForReconnect => false,
        }
    }

    fn success(&self, device: Option<&Device>) -> &'static str {
        match self {
            Self::Attach(_) => "设备已接入。",
            Self::Detach if device.is_some_and(|d| d.is_forced) => {
                "已断开。取消强制共享后可在 Windows 使用。"
            }
            Self::Detach => "设备已断开。",
            Self::Share => "设备已共享。",
            Self::ShareForReconnect => "已共享并开启自动重连。",
            Self::Unshare(_) => "已取消共享。",
        }
    }
}

impl Feedback {
    pub fn success(text: &str, output: String) -> Self {
        Self {
            output,
            message: (text.into(), Tone::Success),
            expires: Some(Instant::now() + SUCCESS_TIME),
            pending: None,
        }
    }

    pub fn result(
        action: Action,
        device: Option<&Device>,
        refreshed: bool,
        error: Option<String>,
        mut output: String,
    ) -> Self {
        if output.is_empty()
            && let Some(error) = &error
        {
            output.clone_from(error);
        }
        let setup = matches!(action, Action::ShareForReconnect);
        if (setup && error.is_none()) || (refreshed && action.achieved(device)) {
            let text = if error.is_some() && matches!(action, Action::Attach(_)) {
                "设备已经接入，无需重复操作。"
            } else {
                action.success(device)
            };
            return Self::success(text, output);
        }
        let message = if !refreshed && !setup {
            ("暂时无法确认状态，请按 R 刷新。".into(), Tone::Waiting)
        } else if let Some(error) = error {
            failure(&action, device, &error)
        } else {
            let text = if matches!(action, Action::Attach(_)) {
                "正在确认接入状态…"
            } else {
                "正在确认操作结果…"
            };
            (text.into(), Tone::Busy)
        };
        Self {
            output,
            message,
            expires: None,
            pending: (!setup).then_some(action),
        }
    }

    // The next successful poll resolves a delayed state update. A later
    // recovery also clears a failure without discarding the command output.
    pub fn refresh(&mut self, device: &Device) -> bool {
        let Some(action) = &self.pending else {
            return false;
        };
        if action.achieved(Some(device)) {
            let detached = matches!(action, Action::Detach | Action::Unshare(_));
            *self = Self::success(
                action.success(Some(device)),
                std::mem::take(&mut self.output),
            );
            return detached;
        }
        if matches!(self.message.1, Tone::Busy | Tone::Waiting) {
            self.message = failure(action, Some(device), "");
        }
        false
    }

    pub fn confirmed(&self) -> bool {
        self.message.1 == Tone::Success
    }

    pub fn message(&self, now: Instant) -> Option<Message> {
        self.expires
            .is_none_or(|until| now < until)
            .then(|| self.message.clone())
    }
}

fn failure(action: &Action, device: Option<&Device>, error: &str) -> Message {
    let lower = error.to_ascii_lowercase();
    let reason = if error.contains("取消管理员授权") {
        "已取消管理员授权。如需共享操作，请重试并允许授权。"
    } else if error.contains("共享记录已变化") || error.contains("原有的共享记录") {
        "共享记录已变化，请重新选择设备。"
    } else if device.is_none_or(|d| d.bus_id.is_none()) && matches!(action, Action::Attach(_)) {
        "设备已拔出，请重新插入后再接入。"
    } else if error.contains("请先打开") || lower.contains("no running wsl") {
        "接入未完成，请先打开一个 WSL 2 终端。"
    } else if lower.contains("already attached") {
        "usbipd 提示设备已连接，但尚未确认。请按 R 刷新。"
    } else if lower.contains("access is denied") || lower.contains("access denied") {
        "权限不足，请检查管理员授权后重试。"
    } else if lower.contains("busy") || lower.contains("in use") {
        "设备被占用，请关闭使用该设备的程序后重试。"
    } else if lower.contains("firewall") || lower.contains("timed out") {
        "连接受阻，请检查 WSL 网络和防火墙设置。"
    } else if lower.contains("service is not running") {
        "usbipd 服务未运行，请启动服务后重试。"
    } else {
        match action {
            Action::Attach(_) if error.is_empty() => "尚未检测到连接，请按 R 刷新后重试。",
            Action::Attach(_) if device.is_some_and(|d| d.persisted_guid.is_some()) => {
                "设备已共享，但接入失败。请检查下方输出，按 R 刷新后重试。"
            }
            Action::Attach(_) => "设备尚未共享，请检查管理员授权和设备连接后重试。",
            Action::Share => "共享失败，请检查设备连接和管理员授权。",
            Action::ShareForReconnect => "未能开启自动重连，请检查共享记录后重试。",
            Action::Detach => "设备仍处于接入状态，请按 R 刷新后重试。",
            Action::Unshare(_) => "设备仍处于共享状态，请检查管理员授权后重试。",
        }
    };
    (reason.into(), Tone::Error)
}
