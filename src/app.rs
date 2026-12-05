use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::backend::{self, Action, AttachMode, Change, ChangeOutcome, Job, Reply, Snapshot};
use crate::device::Device;

const REFRESH_PERIOD: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceSwitch {
    Share,
    Attach,
    Reconnect,
}

impl DeviceSwitch {
    pub const ALL: [Self; 3] = [Self::Share, Self::Attach, Self::Reconnect];
}

enum Pending {
    Refresh,
    Manual { stop_reconnect: Option<String> },
    Reconnect(String),
}

struct Retry {
    next_attempt: Instant,
    failures: u32,
}

pub struct App {
    pub snapshot: Snapshot,
    pub selected: Option<String>,
    pub notice: String,
    pub error: bool,
    focused_switch: DeviceSwitch,
    reconnect: HashMap<String, Retry>,
    initial_selection: bool,
    quitting: bool,
    pending: VecDeque<Pending>,
    next_refresh: Instant,
    jobs: Sender<Job>,
    replies: Receiver<Reply>,
}

impl App {
    pub fn new() -> io::Result<Self> {
        let (jobs, replies) = backend::start()?;
        Ok(Self::with_worker(jobs, replies))
    }

    fn with_worker(jobs: Sender<Job>, replies: Receiver<Reply>) -> Self {
        Self {
            snapshot: Snapshot {
                usb: Err("正在读取 USB 设备…".into()),
                wsl_ready: Err("正在查询 WSL 2…".into()),
            },
            selected: None,
            notice: String::new(),
            error: false,
            focused_switch: DeviceSwitch::Share,
            reconnect: HashMap::new(),
            initial_selection: false,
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
                self.send(Job::Refresh, Pending::Refresh)?;
                self.next_refresh = now + REFRESH_PERIOD;
            } else {
                self.try_reconnect(now)?;
            }
        }
        Ok(false)
    }

    fn update(&mut self, reply: Reply) {
        let pending = self.pending.pop_front();
        if let Some(Pending::Reconnect(guid)) = &pending
            && let Some(retry) = self.reconnect.get_mut(guid)
        {
            retry.failures = if reply.outcome.as_ref().is_some_and(Result::is_err) {
                (retry.failures + 1).min(5)
            } else {
                0
            };
            retry.next_attempt =
                Instant::now() + Duration::from_secs((2 << retry.failures).min(30));
        }
        if let Some(Pending::Manual {
            stop_reconnect: Some(guid),
        }) = pending
            && reply.outcome.as_ref().is_some_and(Result::is_ok)
        {
            self.reconnect.remove(&guid);
        }
        if let Some(outcome) = reply.outcome {
            match outcome {
                Ok(ChangeOutcome::Notice(notice)) => self.report(notice, false),
                Ok(ChangeOutcome::SharedForReconnect { guid, description }) => {
                    if reply.snapshot.usb.as_ref().is_ok_and(|devices| {
                        !devices
                            .iter()
                            .any(|device| device.share_guid() == Some(guid.as_str()))
                    }) {
                        self.report("共享记录已变化，请重新开启自动重连。".into(), true);
                    } else {
                        self.enable_reconnect(guid);
                        self.report(format!("{description} 已共享并开启自动重连。"), false);
                    }
                }
                Err(error) => self.report(error, true),
            }
        }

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
                if device.bus().is_some() && !was_present || wsl_became_ready {
                    retry.next_attempt = Instant::now();
                    retry.failures = 0;
                }
                true
            });
            if !self.initial_selection {
                self.selected = devices.first().map(|device| device.instance_id.clone());
                self.initial_selection = self.selected.is_some();
            } else if self
                .selected
                .as_ref()
                .is_some_and(|id| !devices.iter().any(|device| &device.instance_id == id))
            {
                self.selected = None;
            }
        }
        self.snapshot = reply.snapshot;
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
        self.send(
            Job::Change(Change {
                instance_id,
                action: Action::Attach(AttachMode::Reconnect(guid.clone())),
            }),
            Pending::Reconnect(guid),
        )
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
        if self.changing() {
            self.report("等待当前 USB 操作完成后退出。".into(), false);
        }
    }

    fn move_selection(&mut self, offset: isize) {
        let devices = self.devices();
        if !devices.is_empty() {
            let index = if let Some(index) = self.selected_index() {
                index.saturating_add_signed(offset).min(devices.len() - 1)
            } else if offset < 0 {
                devices.len() - 1
            } else {
                0
            };
            let id = devices[index].instance_id.clone();
            if self.selected.as_ref() != Some(&id) {
                self.selected = Some(id);
                self.report(String::new(), false);
            }
        }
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
            self.report(String::new(), false);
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
        let (action, notice) = match self.focused_switch {
            DeviceSwitch::Share => match guid {
                Some(guid) => (Action::Unshare(guid.into()), "正在取消共享…"),
                None => (Action::Share, "正在共享…"),
            },
            DeviceSwitch::Attach if device.attached() => (Action::Detach, "正在断开…"),
            DeviceSwitch::Attach if device.persisted_guid.is_some() => {
                (Action::Attach(AttachMode::Shared), "正在接入 WSL 2…")
            }
            DeviceSwitch::Attach => (
                Action::Attach(AttachMode::AllowShare),
                "正在共享并接入 WSL 2…",
            ),
            DeviceSwitch::Reconnect => {
                if let Some(guid) = guid {
                    self.toggle_reconnect(guid.into());
                    return Ok(());
                }
                (Action::ShareForReconnect, "正在共享设备以开启自动重连…")
            }
        };
        let stop_reconnect = if matches!(&action, Action::Detach | Action::Unshare(_)) {
            guid.map(str::to_owned)
        } else {
            None
        };
        let change = Change {
            instance_id: device.instance_id.clone(),
            action,
        };
        self.send(Job::Change(change), Pending::Manual { stop_reconnect })?;
        self.report(notice.into(), false);
        Ok(())
    }

    fn toggle_reconnect(&mut self, guid: String) {
        if self.reconnect.remove(&guid).is_some() {
            self.report("自动重连已关闭。".into(), false);
        } else {
            self.enable_reconnect(guid);
            self.report("已开启自动重连，本次运行有效。".into(), false);
        }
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

    fn send(&mut self, job: Job, pending: Pending) -> io::Result<()> {
        self.jobs
            .send(job)
            .map_err(|_| io::Error::other("USB 查询线程已退出。"))?;
        self.pending.push_back(pending);
        Ok(())
    }

    fn report(&mut self, notice: String, error: bool) {
        self.notice = notice;
        self.error = error;
    }

    pub fn changing(&self) -> bool {
        self.pending
            .iter()
            .any(|work| !matches!(work, Pending::Refresh))
    }

    pub fn reconnecting(&self) -> bool {
        self.pending
            .iter()
            .any(|work| matches!(work, Pending::Reconnect(_)))
    }

    pub fn devices(&self) -> &[Device] {
        self.snapshot.usb.as_deref().unwrap_or_default()
    }

    pub fn selected_index(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.devices()
            .iter()
            .position(|device| &device.instance_id == id)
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
            .any(|work| matches!(work, Pending::Manual { .. }))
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
            && self.pending.iter().any(|work| {
                matches!(work, Pending::Reconnect(guid) if device.persisted_guid.as_ref() == Some(guid))
            })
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
            return self.snapshot.wsl_ready.as_ref().err().map(String::as_str);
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

    #[test]
    fn exit_keys_wait_for_pending_usb_changes() {
        let keys = [
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ];
        for key in keys {
            let (mut app, _requests, updates) = app_with_test_worker();
            app.pending.push_back(Pending::Manual {
                stop_reconnect: None,
            });

            app.key(key).unwrap();
            assert!(!app.tick().unwrap());

            updates
                .send(Reply {
                    snapshot: Snapshot {
                        usb: Ok(Vec::new()),
                        wsl_ready: Ok(()),
                    },
                    outcome: Some(Ok(ChangeOutcome::Notice("已接入。".into()))),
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
            Some(Ok(ChangeOutcome::Notice("已接入。".into()))),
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
                snapshot: Snapshot {
                    usb: Err("暂时无法读取设备列表。".into()),
                    wsl_ready: Ok(()),
                },
                outcome: Some(Ok(ChangeOutcome::SharedForReconnect {
                    guid: CHOSEN_SHARE.into(),
                    description: "USB-SERIAL CH340".into(),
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
        assert_eq!(app.selected.as_deref(), Some(OTHER));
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
        assert!(app.error);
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

        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.focused_switch(), DeviceSwitch::Attach);
        assert_eq!(app.selected.as_deref(), Some(OTHER));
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
            Some(Ok(ChangeOutcome::Notice("已取消共享。".into()))),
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
            Some(Ok(ChangeOutcome::Notice("attached".into()))),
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
            Some(Ok(ChangeOutcome::Notice("detached".into()))),
        );
        assert_eq!(switch_values(&app), [true, false, false]);
        assert_eq!(app.focused_switch(), DeviceSwitch::Attach);
        assert!(requests.try_recv().is_err());
    }
}
