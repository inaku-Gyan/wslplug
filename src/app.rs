use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::backend::{self, Action, AttachMode, Change, ChangeOutcome, Job, Reply, Snapshot};
use crate::device::Device;
use crate::feedback::{Feedback, Message, Tone};

const REFRESH_PERIOD: Duration = Duration::from_secs(2);
pub const USB_LOADING: &str = "正在读取 USB 设备…";
pub const WSL_LOADING: &str = "正在查询 WSL 2…";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceSwitch {
    Share,
    Attach,
    Reconnect,
}

impl DeviceSwitch {
    pub const ALL: [Self; 3] = [Self::Share, Self::Attach, Self::Reconnect];
}

struct Retry {
    next_attempt: Instant,
    failures: u32,
}

struct Selection {
    instance_id: String,
    index: usize,
}

impl Selection {
    fn at(devices: &[Device], index: usize) -> Option<Self> {
        let index = index.min(devices.len().saturating_sub(1));
        Some(Self {
            instance_id: devices.get(index)?.instance_id.clone(),
            index,
        })
    }
}

pub struct App {
    pub snapshot: Snapshot,
    selection: Option<Selection>,
    feedback: HashMap<String, Feedback>,
    focused_switch: DeviceSwitch,
    reconnect: HashMap<String, Retry>,
    quitting: bool,
    pending: VecDeque<Job>,
    next_refresh: Instant,
    jobs: Sender<Job>,
    replies: Receiver<Reply>,
}

impl App {
    pub fn new() -> io::Result<Self> {
        let (jobs, replies) = backend::start()?;
        Ok(Self::with_worker(jobs, replies))
    }

    pub(crate) fn with_worker(jobs: Sender<Job>, replies: Receiver<Reply>) -> Self {
        Self {
            snapshot: Snapshot {
                usb: Err(USB_LOADING.into()),
                wsl_ready: Err(WSL_LOADING.into()),
            },
            selection: None,
            feedback: HashMap::new(),
            focused_switch: DeviceSwitch::Share,
            reconnect: HashMap::new(),
            quitting: false,
            pending: VecDeque::new(),
            next_refresh: Instant::now(),
            jobs,
            replies,
        }
    }

    pub fn tick(&mut self) -> io::Result<bool> {
        loop {
            match self.replies.try_recv() {
                Ok(reply) => self.update(reply),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    return Err(io::Error::other("USB 查询线程已退出。"));
                }
            }
        }
        if self.quitting {
            return Ok(!self.changing());
        }
        if self.pending.is_empty() {
            let now = Instant::now();
            if now >= self.next_refresh {
                self.send(Job::Refresh)?;
                self.next_refresh = now + REFRESH_PERIOD;
            } else {
                self.try_reconnect(now)?;
            }
        }
        Ok(false)
    }

    fn update(&mut self, reply: Reply) {
        let pending = self.pending.pop_front();
        let wsl_became_ready = self.snapshot.wsl_ready.is_err() && reply.snapshot.wsl_ready.is_ok();
        if let Ok(devices) = &reply.snapshot.usb {
            self.reconnect.retain(|guid, retry| {
                let Some(device) = devices
                    .iter()
                    .find(|device| device.persisted_guid.as_ref() == Some(guid))
                else {
                    return false;
                };
                let was_present = self.snapshot.usb.as_ref().is_ok_and(|previous| {
                    previous.iter().any(|device| {
                        device.persisted_guid.as_ref() == Some(guid) && device.bus().is_some()
                    })
                });
                if device.attached() || device.bus().is_some() && !was_present || wsl_became_ready {
                    retry.next_attempt = Instant::now();
                    retry.failures = 0;
                }
                true
            });
            for device in devices {
                if let Some(feedback) = self.feedback.get_mut(&device.instance_id)
                    && feedback.refresh(device)
                    && let Some(guid) = device.share_guid()
                {
                    self.reconnect.remove(guid);
                }
            }
            if let Some(selection) = &mut self.selection {
                if let Some(index) = devices
                    .iter()
                    .position(|d| d.instance_id == selection.instance_id)
                {
                    selection.index = index;
                } else {
                    self.selection = Selection::at(devices, selection.index);
                }
            }
        }
        self.snapshot = reply.snapshot;
        if let (Some(Job::Change(change)), Some(outcome)) = (pending, reply.outcome) {
            self.finish(change, outcome, reply.output);
        }
    }

    fn finish(&mut self, change: Change, outcome: Result<ChangeOutcome, String>, output: String) {
        let Change {
            instance_id,
            action,
        } = change;
        let error = match outcome {
            Ok(ChangeOutcome::SharedForReconnect { guid }) => {
                if self.snapshot.usb.as_ref().is_ok_and(|devices| {
                    !devices
                        .iter()
                        .any(|d| d.instance_id == instance_id && d.share_guid() == Some(&guid))
                }) {
                    Some("共享记录已变化，请重新开启自动重连。".into())
                } else {
                    self.enable_reconnect(guid);
                    None
                }
            }
            Ok(ChangeOutcome::Done) => None,
            Err(error) => Some(error),
        };
        let device = self.devices().iter().find(|d| d.instance_id == instance_id);
        let feedback = Feedback::result(
            action.clone(),
            device,
            self.snapshot.usb.is_ok(),
            error,
            output,
        );
        match action {
            Action::Attach(AttachMode::Reconnect(guid)) => {
                if let Some(retry) = self.reconnect.get_mut(&guid) {
                    retry.failures = if feedback.confirmed() {
                        0
                    } else {
                        (retry.failures + 1).min(5)
                    };
                    retry.next_attempt =
                        Instant::now() + Duration::from_secs((2 << retry.failures).min(30));
                }
            }
            Action::Detach if feedback.confirmed() => {
                if let Some(guid) = device.and_then(Device::share_guid).map(str::to_owned) {
                    self.reconnect.remove(&guid);
                }
            }
            _ => {}
        }
        self.feedback.insert(instance_id, feedback);
    }

    fn try_reconnect(&mut self, now: Instant) -> io::Result<()> {
        if self.snapshot.wsl_ready.is_err() {
            return Ok(());
        }
        let Some((instance_id, guid)) = self
            .devices()
            .iter()
            .filter(|device| device.bus().is_some() && !device.attached())
            .filter_map(|device| {
                let guid = device.persisted_guid.as_ref()?;
                let retry = self.reconnect.get(guid)?;
                (retry.next_attempt <= now).then_some((device, guid, retry.next_attempt))
            })
            .min_by_key(|(_, _, time)| *time)
            .map(|(device, guid, _)| (device.instance_id.clone(), guid.clone()))
        else {
            return Ok(());
        };
        self.send(Job::Change(Change {
            instance_id,
            action: Action::Attach(AttachMode::Reconnect(guid)),
        }))
    }

    pub fn key(&mut self, key: KeyEvent) -> io::Result<()> {
        if key.kind == KeyEventKind::Release || self.quitting {
            return Ok(());
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit();
            return Ok(());
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Ok(());
        }
        match key.code {
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Left => self.move_switch(-1),
            KeyCode::Right => self.move_switch(1),
            KeyCode::Enter if key.kind == KeyEventKind::Press => self.toggle_switch()?,
            KeyCode::Esc if key.kind == KeyEventKind::Press => self.quit(),
            KeyCode::Char(character) if key.kind == KeyEventKind::Press => {
                match character.to_ascii_lowercase() {
                    'r' => self.next_refresh = Instant::now(),
                    'q' => self.quit(),
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn quit(&mut self) {
        self.quitting = true;
    }

    fn move_selection(&mut self, offset: isize) {
        let devices = self.devices();
        if devices.is_empty() {
            return;
        }
        let index = match self.selected_index() {
            Some(index) => index.saturating_add_signed(offset),
            None if offset < 0 => devices.len() - 1,
            None => 0,
        };
        self.selection = Selection::at(devices, index);
    }

    fn move_switch(&mut self, offset: isize) {
        if self.selected_device().is_none() {
            return;
        }
        let index = self.focused_switch as usize;
        let next = index
            .saturating_add_signed(offset)
            .min(DeviceSwitch::ALL.len() - 1);
        if next != index {
            self.focused_switch = DeviceSwitch::ALL[next];
        }
    }

    fn toggle_switch(&mut self) -> io::Result<()> {
        let Some(device) = self.selected_device() else {
            return Ok(());
        };
        if self
            .switch_unavailable_reason(device, self.focused_switch)
            .is_some()
        {
            return Ok(());
        }
        let guid = device.share_guid();
        let action = match self.focused_switch {
            DeviceSwitch::Share => match guid {
                Some(guid) => Action::Unshare(guid.into()),
                None => Action::Share,
            },
            DeviceSwitch::Attach if device.attached() => Action::Detach,
            DeviceSwitch::Attach if device.persisted_guid.is_some() => {
                Action::Attach(AttachMode::Shared)
            }
            DeviceSwitch::Attach => Action::Attach(AttachMode::AllowShare),
            DeviceSwitch::Reconnect => {
                if let Some(guid) = guid {
                    self.toggle_reconnect(device.instance_id.clone(), guid.into());
                    return Ok(());
                }
                Action::ShareForReconnect
            }
        };
        let change = Change {
            instance_id: device.instance_id.clone(),
            action,
        };
        self.send(Job::Change(change))
    }

    fn toggle_reconnect(&mut self, id: String, guid: String) {
        let text = if self.reconnect.remove(&guid).is_some() {
            "自动重连已关闭。"
        } else {
            self.enable_reconnect(guid);
            "已开启自动重连，本次运行有效。"
        };
        self.feedback
            .insert(id, Feedback::success(text, String::new()));
    }

    fn enable_reconnect(&mut self, guid: String) {
        self.reconnect.insert(
            guid,
            Retry {
                next_attempt: Instant::now(),
                failures: 0,
            },
        );
    }

    fn send(&mut self, job: Job) -> io::Result<()> {
        self.jobs
            .send(job.clone())
            .map_err(|_| io::Error::other("USB 查询线程已退出。"))?;
        if let Job::Change(change) = &job {
            self.feedback.remove(&change.instance_id);
        }
        self.pending.push_back(job);
        Ok(())
    }

    pub fn changing(&self) -> bool {
        self.pending
            .iter()
            .any(|work| matches!(work, Job::Change(_)))
    }

    pub fn output(&self) -> &str {
        if let Err(error) = &self.snapshot.usb
            && error != USB_LOADING
        {
            return error;
        }
        if let Err(error) = &self.snapshot.wsl_ready
            && error != backend::WSL_STOPPED
            && error != WSL_LOADING
        {
            return error;
        }
        self.selected_device()
            .and_then(|device| self.feedback.get(&device.instance_id))
            .map_or("", |info| &info.output)
    }

    pub fn message(&self, device: &Device) -> Option<Message> {
        if self.quitting {
            return Some(("等待当前 USB 操作完成后退出。".into(), Tone::Waiting));
        }
        for job in &self.pending {
            if let Job::Change(change) = job
                && change.instance_id == device.instance_id
            {
                return Some((change.action.progress().into(), Tone::Busy));
            }
        }
        let now = Instant::now();
        let message = self
            .feedback
            .get(&device.instance_id)
            .and_then(|f| f.message(now));
        if !device.attached()
            && let Some(retry) = device
                .share_guid()
                .and_then(|guid| self.reconnect.get(guid))
        {
            if device.bus_id.is_none() {
                return Some(("自动重连已开启，等待设备插入。".into(), Tone::Waiting));
            }
            if let Err(error) = &self.snapshot.wsl_ready {
                let text = if error == backend::WSL_STOPPED {
                    "自动重连已开启，等待 WSL 2 启动。"
                } else {
                    "暂时无法查询 WSL 2，自动重连已暂停。"
                };
                return Some((text.into(), Tone::Waiting));
            }
            if retry.failures > 0
                && let Some((reason, Tone::Error)) = &message
            {
                let seconds = retry
                    .next_attempt
                    .saturating_duration_since(now)
                    .as_millis()
                    .div_ceil(1000);
                let wait = if seconds == 0 {
                    "等待自动重试。".into()
                } else {
                    format!("{seconds} 秒后自动重试。")
                };
                return Some((format!("{wait}{reason}"), Tone::Waiting));
            }
        }
        message
    }

    pub fn devices(&self) -> &[Device] {
        self.snapshot.usb.as_deref().unwrap_or_default()
    }

    pub fn selected_index(&self) -> Option<usize> {
        // A failed query hides the selection until the next valid snapshot.
        self.snapshot.usb.as_ref().ok()?;
        Some(self.selection.as_ref()?.index)
    }

    pub fn selected_device(&self) -> Option<&Device> {
        self.selected_index().map(|index| &self.devices()[index])
    }

    pub fn reconnect_enabled(&self, device: &Device) -> bool {
        device
            .persisted_guid
            .as_ref()
            .is_some_and(|guid| self.reconnect.contains_key(guid))
    }

    pub fn focused_switch(&self) -> DeviceSwitch {
        self.focused_switch
    }

    pub fn switch_enabled(&self, device: &Device, switch: DeviceSwitch) -> bool {
        match switch {
            DeviceSwitch::Share => device.persisted_guid.is_some(),
            DeviceSwitch::Attach => device.attached(),
            DeviceSwitch::Reconnect => self.reconnect_enabled(device),
        }
    }

    pub fn switch_unavailable_reason(&self, device: &Device, switch: DeviceSwitch) -> Option<&str> {
        if self
            .pending
            .iter()
            .any(|work| matches!(work, Job::Change(c) if !matches!(c.action, Action::Attach(AttachMode::Reconnect(_)))))
        {
            return Some("等待当前 USB 操作完成。");
        }
        if matches!(switch, DeviceSwitch::Share | DeviceSwitch::Reconnect)
            && device.persisted_guid.is_some()
        {
            return device
                .share_guid()
                .is_none()
                .then_some("设备的共享记录无效。");
        }
        if switch == DeviceSwitch::Attach
            && self
                .pending
                .iter()
                .any(|work| matches!(work, Job::Change(c) if device.instance_id == c.instance_id))
        {
            return Some("设备正在自动接入 WSL 2…");
        }
        if device.bus().is_none() {
            return Some(if device.bus_id.is_none() {
                "设备已拔出。"
            } else {
                "设备没有可用的 BUSID。"
            });
        }
        if switch == DeviceSwitch::Attach && !device.attached() {
            return self.snapshot.wsl_ready.as_ref().err().map(|error| {
                if error == backend::WSL_STOPPED {
                    backend::WSL_STOPPED
                } else {
                    "无法查询 WSL 2，请按 R 刷新。"
                }
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const CHOSEN: &str = r"USB\VID_1A86&PID_7523\CHOSEN";
    const OTHER: &str = r"USB\VID_1A86&PID_7523\OTHER";
    const CHOSEN_SHARE: &str = "88c579e5-4888-4ba9-946a-f688dc57f34e";
    const OTHER_SHARE: &str = "4e913502-7bf5-4034-9927-2ae86f91aefd";

    fn app_with_test_worker() -> (App, Receiver<Job>, Sender<Reply>) {
        let (jobs, requests) = mpsc::channel();
        let (updates, replies) = mpsc::channel();
        let mut app = App::with_worker(jobs, replies);
        app.next_refresh = Instant::now() + Duration::from_secs(60);
        (app, requests, updates)
    }

    fn serial(instance: &str, guid: Option<&str>, bus: Option<&str>, attached: bool) -> Device {
        Device {
            instance_id: instance.into(),
            description: "USB-SERIAL CH340".into(),
            bus_id: bus.map(str::to_owned),
            persisted_guid: guid.map(str::to_owned),
            client_ip_address: attached.then(|| "172.23.0.2".into()),
            is_forced: false,
        }
    }

    fn update(
        app: &mut App,
        updates: &Sender<Reply>,
        devices: Vec<Device>,
        wsl_ready: bool,
        outcome: Option<Result<ChangeOutcome, String>>,
    ) {
        assert!(
            updates
                .send(Reply {
                    output: String::new(),
                    snapshot: Snapshot {
                        usb: Ok(devices),
                        wsl_ready: if wsl_ready {
                            Ok(())
                        } else {
                            Err("请先打开一个 WSL 2 终端。".into())
                        },
                    },
                    outcome,
                })
                .is_ok()
        );
        assert!(!app.tick().unwrap());
    }

    fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
    }

    fn switch_values(app: &App) -> [bool; 3] {
        let device = app.selected_device().unwrap();
        DeviceSwitch::ALL.map(|switch| app.switch_enabled(device, switch))
    }

    fn status(app: &App) -> Message {
        app.message(app.selected_device().unwrap()).unwrap()
    }

    #[test]
    fn startup_and_repopulation_wait_for_an_arrow_key() {
        let (mut app, requests, updates) = app_with_test_worker();
        let devices = || {
            vec![
                serial(CHOSEN, None, Some("1-1"), false),
                serial(OTHER, None, Some("1-2"), false),
            ]
        };
        for (key, expected) in [(KeyCode::Down, CHOSEN), (KeyCode::Up, OTHER)] {
            update(&mut app, &updates, devices(), true, None);
            assert_eq!(app.selected_index(), None);
            press(&mut app, KeyCode::Right);
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.focused_switch(), DeviceSwitch::Share);
            assert!(requests.try_recv().is_err());
            press(&mut app, key);
            assert_eq!(app.selected_device().unwrap().instance_id, expected);
            update(&mut app, &updates, vec![], true, None);
            assert!(app.selected_device().is_none());
        }
    }

    #[test]
    fn unsharing_offline_devices_keeps_the_index_or_selects_the_new_last_device() {
        let (mut app, requests, updates) = app_with_test_worker();
        let online = || serial("online", None, Some("1-1"), false);
        let last = || serial(OTHER, Some(OTHER_SHARE), None, false);
        update(
            &mut app,
            &updates,
            vec![
                online(),
                serial(CHOSEN, Some(CHOSEN_SHARE), None, false),
                last(),
            ],
            true,
            None,
        );
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        for (id, remaining, index) in [
            (CHOSEN, vec![online(), last()], 1),
            (OTHER, vec![online()], 0),
        ] {
            assert_eq!(app.focused_switch(), DeviceSwitch::Share);
            press(&mut app, KeyCode::Enter);
            assert!(matches!(
                requests.try_recv().unwrap(),
                Job::Change(Change { instance_id, action: Action::Unshare(_) }) if instance_id == id
            ));
            update(
                &mut app,
                &updates,
                remaining,
                true,
                Some(Ok(ChangeOutcome::Done)),
            );
            assert_eq!(app.selected_index(), Some(index));
            assert!(app.message(app.selected_device().unwrap()).is_none());
            assert!(requests.try_recv().is_err());
        }
        assert_eq!(app.selected_device().unwrap().instance_id, "online");
    }

    #[test]
    fn selection_survives_reordering_and_query_errors() {
        let (mut app, _requests, updates) = app_with_test_worker();
        let list = |ids: &[&str]| {
            ids.iter()
                .map(|id| serial(id, None, Some("1-1"), false))
                .collect()
        };
        update(&mut app, &updates, list(&["a", "b", "c"]), true, None);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        update(&mut app, &updates, list(&["b", "a", "c", "d"]), true, None);
        assert_eq!(app.selected_index(), Some(1));
        assert_eq!(app.selected_device().unwrap().instance_id, "a");
        app.update(Reply {
            snapshot: Snapshot {
                usb: Err("query failed".into()),
                wsl_ready: Ok(()),
            },
            outcome: None,
            output: String::new(),
        });
        press(&mut app, KeyCode::Down);
        assert_eq!(app.selected_index(), None);
        update(&mut app, &updates, list(&["b", "c", "d"]), true, None);
        assert_eq!(app.selected_index(), Some(1));
        assert_eq!(app.selected_device().unwrap().instance_id, "c");
        assert_eq!(app.focused_switch(), DeviceSwitch::Attach);
    }

    #[test]
    fn actual_attachment_overrides_command_error_and_prevents_another_retry() {
        let (mut app, requests, updates) = app_with_test_worker();
        let devices = |attached| {
            vec![
                serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), attached),
                serial(OTHER, Some(OTHER_SHARE), Some("1-2"), false),
            ]
        };
        update(&mut app, &updates, devices(false), true, None);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Enter);
        app.tick().unwrap();
        assert!(matches!(requests.try_recv().unwrap(), Job::Change(_)));
        assert_eq!(status(&app).1, Tone::Busy);
        press(&mut app, KeyCode::Down);
        let raw =
            "usbipd: info: connecting\r\nusbipd: error: Device is already attached to a client.";
        updates
            .send(Reply {
                snapshot: Snapshot {
                    usb: Ok(devices(true)),
                    wsl_ready: Ok(()),
                },
                outcome: Some(Err(format!("usbipd attach：{raw}"))),
                output: raw.into(),
            })
            .unwrap();
        app.tick().unwrap();
        assert_eq!(app.output(), "");
        assert!(app.message(app.selected_device().unwrap()).is_none());
        press(&mut app, KeyCode::Up);
        assert_eq!(status(&app).1, Tone::Success);
        assert!(status(&app).0.contains("已经接入"));
        assert_eq!(switch_values(&app), [true, true, true]);
        assert_eq!(app.reconnect[CHOSEN_SHARE].failures, 0);
        assert!(
            app.feedback[CHOSEN]
                .message(Instant::now() + Duration::from_secs(3))
                .is_none()
        );
        update(&mut app, &updates, devices(true), true, None);
        assert!(requests.try_recv().is_err());
        assert_eq!(app.output(), raw);
    }

    #[test]
    fn command_success_waits_for_confirmation_and_recovers_without_new_commands() {
        let (mut app, requests, updates) = app_with_test_worker();
        let devices = |attached| vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), attached)];
        update(&mut app, &updates, devices(false), true, None);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Enter);
        requests.try_recv().unwrap();
        update(
            &mut app,
            &updates,
            devices(false),
            true,
            Some(Ok(ChangeOutcome::Done)),
        );
        assert_eq!(status(&app).1, Tone::Busy);
        update(&mut app, &updates, devices(false), true, None);
        assert_eq!(status(&app).1, Tone::Error);
        update(&mut app, &updates, devices(true), true, None);
        assert_eq!(status(&app).1, Tone::Success);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn retry_counts_down_until_the_device_recovers() {
        let (mut app, requests, updates) = app_with_test_worker();
        let devices = |attached| vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), attached)];
        update(&mut app, &updates, devices(false), true, None);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Enter);
        app.tick().unwrap();
        requests.try_recv().unwrap();
        update(
            &mut app,
            &updates,
            devices(false),
            true,
            Some(Err("device busy".into())),
        );
        assert_eq!(status(&app).1, Tone::Waiting);
        assert!(status(&app).0.contains("秒后自动重试"));
        assert!(status(&app).0.contains("占用"));
        update(&mut app, &updates, devices(true), true, None);
        assert_eq!(status(&app).1, Tone::Success);
        assert_eq!(app.output(), "device busy");
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn exit_keys_wait_for_pending_usb_changes() {
        let keys = [
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ];
        for key in keys {
            let (mut app, _requests, updates) = app_with_test_worker();
            app.pending.push_back(Job::Change(Change {
                instance_id: CHOSEN.into(),
                action: Action::Attach(AttachMode::Shared),
            }));

            app.key(key).unwrap();
            assert!(!app.tick().unwrap());

            updates
                .send(Reply {
                    output: String::new(),
                    snapshot: Snapshot {
                        usb: Ok(Vec::new()),
                        wsl_ready: Ok(()),
                    },
                    outcome: Some(Ok(ChangeOutcome::Done)),
                })
                .unwrap();
            assert!(app.tick().unwrap());
        }
    }

    #[test]
    fn opening_attach_reflects_sharing_even_if_attach_fails() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, None, Some("1-1"), false)],
            true,
            None,
        );
        press(&mut app, KeyCode::Down);

        press(&mut app, KeyCode::Right);
        assert_eq!(app.focused_switch(), DeviceSwitch::Attach);
        assert!(requests.try_recv().is_err());
        press(&mut app, KeyCode::Enter);

        assert!(matches!(
            requests.try_recv().unwrap(),
            Job::Change(Change {
                instance_id,
                action: Action::Attach(AttachMode::AllowShare),
                ..
            }) if instance_id == CHOSEN
        ));
        assert_eq!(switch_values(&app), [false, false, false]);
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), false)],
            true,
            Some(Err("设备已共享。接入失败。".into())),
        );
        assert_eq!(app.focused_switch(), DeviceSwitch::Attach);
        assert_eq!(switch_values(&app), [true, false, false]);

        press(&mut app, KeyCode::Enter);
        assert!(matches!(
            requests.try_recv().unwrap(),
            Job::Change(Change {
                action: Action::Attach(AttachMode::Shared),
                ..
            })
        ));
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), true)],
            true,
            Some(Ok(ChangeOutcome::Done)),
        );
        assert_eq!(switch_values(&app), [true, true, false]);
        assert_eq!(app.focused_switch(), DeviceSwitch::Attach);
    }

    #[test]
    fn share_switch_submits_a_bind_while_wsl_is_stopped() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, None, Some("1-1"), false)],
            false,
            None,
        );
        press(&mut app, KeyCode::Down);

        press(&mut app, KeyCode::Enter);

        assert!(matches!(
            requests.try_recv().unwrap(),
            Job::Change(Change { instance_id, action: Action::Share }) if instance_id == CHOSEN
        ));
    }

    #[test]
    fn first_reconnect_uses_the_confirmed_share_after_a_refresh_error() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![
                serial(CHOSEN, None, Some("1-1"), false),
                serial(OTHER, Some(OTHER_SHARE), Some("1-2"), false),
            ],
            false,
            None,
        );
        press(&mut app, KeyCode::Down);
        for _ in 0..2 {
            press(&mut app, KeyCode::Right);
        }
        assert_eq!(app.focused_switch(), DeviceSwitch::Reconnect);
        assert!(requests.try_recv().is_err());
        press(&mut app, KeyCode::Enter);
        assert!(matches!(
            requests.try_recv().unwrap(),
            Job::Change(Change { instance_id, action: Action::ShareForReconnect })
                if instance_id == CHOSEN
        ));
        assert!(app.reconnect.is_empty());
        press(&mut app, KeyCode::Down);

        updates
            .send(Reply {
                output: String::new(),
                snapshot: Snapshot {
                    usb: Err("暂时无法读取设备列表。".into()),
                    wsl_ready: Ok(()),
                },
                outcome: Some(Ok(ChangeOutcome::SharedForReconnect {
                    guid: CHOSEN_SHARE.into(),
                })),
            })
            .unwrap();
        assert!(!app.tick().unwrap());
        assert!(requests.try_recv().is_err());

        update(
            &mut app,
            &updates,
            vec![
                serial(CHOSEN, Some(CHOSEN_SHARE), Some("3-4"), false),
                serial(OTHER, Some(OTHER_SHARE), Some("1-2"), false),
            ],
            true,
            None,
        );
        assert_eq!(app.selected_device().unwrap().instance_id, OTHER);
        assert_eq!(switch_values(&app), [true, false, false]);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.focused_switch(), DeviceSwitch::Reconnect);
        assert_eq!(switch_values(&app), [true, false, true]);
        assert!(matches!(
            requests.try_recv().unwrap(),
            Job::Change(Change { instance_id, action: Action::Attach(AttachMode::Reconnect(guid)) })
                if instance_id == CHOSEN && guid == CHOSEN_SHARE
        ));
    }

    #[test]
    fn first_reconnect_stays_off_when_sharing_is_cancelled() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, None, Some("1-1"), false)],
            true,
            None,
        );
        press(&mut app, KeyCode::Down);
        for _ in 0..2 {
            press(&mut app, KeyCode::Right);
        }
        press(&mut app, KeyCode::Enter);
        assert!(matches!(
            requests.try_recv().unwrap(),
            Job::Change(Change {
                action: Action::ShareForReconnect,
                ..
            })
        ));

        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, None, Some("1-1"), false)],
            true,
            Some(Err("已取消管理员授权。".into())),
        );
        assert!(app.reconnect.is_empty());
        assert_eq!(
            app.message(app.selected_device().unwrap()).unwrap().1,
            Tone::Error
        );
        assert_eq!(app.focused_switch(), DeviceSwitch::Reconnect);
        assert_eq!(switch_values(&app), [false, false, false]);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn toggling_reconnect_keeps_the_same_focus_after_refresh() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), true)],
            true,
            None,
        );
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);

        for enabled in [true, false] {
            press(&mut app, KeyCode::Enter);
            update(
                &mut app,
                &updates,
                vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), true)],
                true,
                None,
            );
            assert_eq!(switch_values(&app), [true, true, enabled]);
            assert_eq!(app.focused_switch(), DeviceSwitch::Reconnect);
        }
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn changing_devices_keeps_the_switch_column_and_scopes_the_next_action() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![
                serial(CHOSEN, Some(CHOSEN_SHARE), None, false),
                serial(OTHER, Some(OTHER_SHARE), None, false),
            ],
            true,
            None,
        );
        press(&mut app, KeyCode::Down);

        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.focused_switch(), DeviceSwitch::Attach);
        assert_eq!(app.selected_device().unwrap().instance_id, OTHER);
        press(&mut app, KeyCode::Enter);
        assert!(requests.try_recv().is_err());

        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Enter);

        assert!(matches!(
            requests.try_recv().unwrap(),
            Job::Change(Change {
                instance_id,
                action: Action::Unshare(guid),
                ..
            }) if instance_id == OTHER && guid == OTHER_SHARE
        ));

        // Moving while unshare is pending must not let its reply steal focus.
        press(&mut app, KeyCode::Up);
        update(
            &mut app,
            &updates,
            vec![
                serial("online-1", None, Some("1-1"), false),
                serial("online-2", None, Some("1-2"), false),
                serial(CHOSEN, Some(CHOSEN_SHARE), None, false),
            ],
            true,
            Some(Ok(ChangeOutcome::Done)),
        );
        assert_eq!(app.selected_device().unwrap().instance_id, CHOSEN);
        assert_eq!(app.selected_index(), Some(2));
    }

    #[test]
    fn refresh_keeps_focus_and_blocks_an_unavailable_switch() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), false)],
            true,
            None,
        );
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), false)],
            false,
            None,
        );
        assert_eq!(
            app.switch_unavailable_reason(app.selected_device().unwrap(), DeviceSwitch::Attach),
            Some("请先打开一个 WSL 2 终端。")
        );
        press(&mut app, KeyCode::Enter);
        assert!(requests.try_recv().is_err());

        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), None, false)],
            true,
            None,
        );
        assert_eq!(app.focused_switch(), DeviceSwitch::Attach);
        assert_eq!(switch_values(&app), [true, false, false]);
        assert_eq!(
            app.switch_unavailable_reason(app.selected_device().unwrap(), DeviceSwitch::Attach),
            Some("设备已拔出。")
        );
        press(&mut app, KeyCode::Enter);
        assert!(requests.try_recv().is_err());
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Enter);
        assert_eq!(switch_values(&app), [true, false, true]);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn closing_share_disconnects_and_clears_reconnect_after_authorization() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), true)],
            true,
            None,
        );
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Enter);

        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Enter);

        assert!(matches!(
            requests.try_recv().unwrap(),
            Job::Change(Change {
                instance_id,
                action: Action::Unshare(guid),
            }) if instance_id == CHOSEN && guid == CHOSEN_SHARE
        ));
        assert!(requests.try_recv().is_err());
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), true)],
            true,
            Some(Err("已取消管理员授权。".into())),
        );
        assert_eq!(switch_values(&app), [true, true, true]);

        press(&mut app, KeyCode::Enter);
        assert!(matches!(requests.try_recv().unwrap(), Job::Change(_)));
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, None, Some("1-1"), false)],
            true,
            Some(Ok(ChangeOutcome::Done)),
        );
        assert_eq!(app.focused_switch(), DeviceSwitch::Share);
        assert_eq!(switch_values(&app), [false, false, false]);
        assert!(app.reconnect.is_empty());
    }

    #[test]
    fn reconnect_waits_for_wsl_and_follows_the_share_across_ports() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), true)],
            true,
            None,
        );
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Enter);

        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), None, false)],
            false,
            None,
        );
        assert!(requests.try_recv().is_err());
        update(
            &mut app,
            &updates,
            vec![
                serial(OTHER, Some(OTHER_SHARE), Some("1-1"), false),
                serial(CHOSEN, Some(CHOSEN_SHARE), Some("3-4"), false),
            ],
            false,
            None,
        );
        assert!(requests.try_recv().is_err());

        update(
            &mut app,
            &updates,
            vec![
                serial(OTHER, Some(OTHER_SHARE), Some("1-1"), false),
                serial(CHOSEN, Some(CHOSEN_SHARE), Some("3-4"), false),
            ],
            true,
            None,
        );
        let Job::Change(change) = requests.try_recv().unwrap() else {
            panic!("expected a reconnect")
        };
        assert_eq!(change.instance_id, CHOSEN);
        assert!(
            matches!(change.action, Action::Attach(AttachMode::Reconnect(guid)) if guid == CHOSEN_SHARE)
        );
    }

    #[test]
    fn closing_attach_after_auto_attach_also_turns_off_reconnect() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), false)],
            true,
            None,
        );
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Enter);
        app.tick().unwrap();
        assert!(matches!(requests.try_recv().unwrap(), Job::Change(_)));

        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.focused_switch(), DeviceSwitch::Attach);
        assert!(requests.try_recv().is_err());
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), true)],
            true,
            Some(Ok(ChangeOutcome::Done)),
        );

        press(&mut app, KeyCode::Enter);
        assert!(matches!(
            requests.try_recv().unwrap(),
            Job::Change(Change {
                action: Action::Detach,
                ..
            })
        ));
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), true)],
            true,
            Some(Err("断开失败。".into())),
        );
        assert_eq!(switch_values(&app), [true, true, true]);

        press(&mut app, KeyCode::Enter);
        assert!(matches!(requests.try_recv().unwrap(), Job::Change(_)));
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), false)],
            true,
            Some(Ok(ChangeOutcome::Done)),
        );
        assert_eq!(switch_values(&app), [true, false, false]);
        assert_eq!(app.focused_switch(), DeviceSwitch::Attach);
        assert!(requests.try_recv().is_err());
    }
}
