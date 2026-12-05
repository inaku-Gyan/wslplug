use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::backend::{self, Action, AttachMode, Change, Distro, Job, Reply, Snapshot};
use crate::device::{Device, is_guid};

const REFRESH_PERIOD: Duration = Duration::from_secs(2);

pub struct DistributionPicker {
    pub choices: Vec<Option<String>>,
    pub cursor: usize,
}

enum Pending {
    Refresh,
    Manual,
    Reconnect(String),
}

struct Retry {
    next_attempt: Instant,
    failures: u32,
}

pub struct App {
    pub snapshot: Snapshot,
    pub selected: Option<String>,
    pub distribution: Option<String>,
    pub distribution_picker: Option<DistributionPicker>,
    pub notice: String,
    pub error: bool,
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
                wsl: Err("正在查询 WSL 2…".into()),
            },
            selected: None,
            distribution: None,
            distribution_picker: None,
            notice: String::new(),
            error: false,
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
            } else if self.distribution_picker.is_none() {
                self.try_reconnect(now)?;
            }
        }
        Ok(false)
    }

    fn update(&mut self, reply: Reply) {
        let pending = self.pending.pop_front();
        if let Some(Pending::Reconnect(guid)) = pending
            && let Some(retry) = self.reconnect.get_mut(&guid)
        {
            retry.failures = if reply.outcome.as_ref().is_some_and(Result::is_err) {
                (retry.failures + 1).min(5)
            } else {
                0
            };
            retry.next_attempt =
                Instant::now() + Duration::from_secs((2 << retry.failures).min(30));
        }
        if let Some(outcome) = reply.outcome {
            match outcome {
                Ok(notice) => self.report(notice, false),
                Err(error) => self.report(error, true),
            }
        }

        let previous_target = self.target().ok().map(|distro| distro.name.clone());
        let next_target =
            reply.snapshot.wsl.as_ref().ok().and_then(|distros| {
                backend::target_distro(distros, self.distribution.as_deref()).ok()
            });
        let target_changed =
            next_target.is_some_and(|distro| Some(&distro.name) != previous_target.as_ref());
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
                if device.bus().is_some() && !was_present || target_changed {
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
        if self.target().is_err() {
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
                distribution: self.distribution.clone(),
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
        if let Some(picker) = &mut self.distribution_picker {
            match key.code {
                KeyCode::Esc => self.distribution_picker = None,
                KeyCode::Up => picker.cursor = picker.cursor.saturating_sub(1),
                KeyCode::Down => picker.cursor = (picker.cursor + 1).min(picker.choices.len() - 1),
                KeyCode::Enter if key.kind == KeyEventKind::Press => {
                    self.distribution = picker.choices[picker.cursor].clone();
                    self.distribution_picker = None;
                    for retry in self.reconnect.values_mut() {
                        retry.next_attempt = Instant::now();
                        retry.failures = 0;
                    }
                    self.report("已选择接入的执行环境。".into(), false);
                }
                _ => {}
            }
            return Ok(());
        }

        match key.code {
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Char(character) if key.kind == KeyEventKind::Press => {
                match character.to_ascii_lowercase() {
                    'a' if !self.changing() => self.attach()?,
                    'd' if self.can_detach() => self.detach()?,
                    'u' if !self.changing() => self.unshare()?,
                    't' if !self.changing() => self.toggle_reconnect(),
                    'w' if !self.changing() => self.pick_distribution(),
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

    fn attach(&mut self) -> io::Result<()> {
        let Some(device) = self
            .selected_device()
            .filter(|device| device.bus().is_some() && !device.attached())
        else {
            return Ok(());
        };
        if let Err(error) = self.target() {
            self.report(error, true);
            self.next_refresh = Instant::now();
            return Ok(());
        }
        let is_shared = device.persisted_guid.is_some();
        let change = Change {
            instance_id: device.instance_id.clone(),
            distribution: self.distribution.clone(),
            action: Action::Attach(if is_shared {
                AttachMode::Shared
            } else {
                AttachMode::AllowShare
            }),
        };
        let notice = if is_shared {
            "正在接入 WSL 2…"
        } else {
            "正在共享并接入 WSL 2…"
        };
        self.submit(change, notice)
    }

    fn detach(&mut self) -> io::Result<()> {
        let Some(device) = self.selected_device() else {
            return Ok(());
        };
        let id = device.instance_id.clone();
        let guid = device.persisted_guid.clone();
        let attached = device.attached();
        let reconnecting = guid.as_ref().is_some_and(|guid| {
            self.pending
                .iter()
                .any(|pending| matches!(pending, Pending::Reconnect(current) if current == guid))
        });
        if let Some(guid) = guid {
            self.reconnect.remove(&guid);
        }
        if attached || reconnecting {
            let change = Change {
                instance_id: id,
                distribution: None,
                action: Action::Detach,
            };
            self.submit(change, "正在断开…")?;
        } else {
            self.report("自动重连已关闭。".into(), false);
        }
        Ok(())
    }

    fn unshare(&mut self) -> io::Result<()> {
        let Some(device) = self.selected_device().filter(|device| !device.attached()) else {
            return Ok(());
        };
        let Some(guid) = device
            .persisted_guid
            .as_ref()
            .filter(|value| is_guid(value))
        else {
            return Ok(());
        };
        let change = Change {
            instance_id: device.instance_id.clone(),
            distribution: None,
            action: Action::Unshare(guid.clone()),
        };
        self.submit(change, "正在取消共享…")
    }

    fn toggle_reconnect(&mut self) {
        let Some(device) = self.selected_device() else {
            return;
        };
        let Some(guid) = device
            .persisted_guid
            .as_ref()
            .filter(|value| is_guid(value))
            .cloned()
        else {
            return;
        };
        if self.reconnect.remove(&guid).is_some() {
            self.report("自动重连已关闭。".into(), false);
        } else {
            self.reconnect.insert(
                guid,
                Retry {
                    next_attempt: Instant::now(),
                    failures: 0,
                },
            );
            self.report("已开启自动重连，本次运行有效。".into(), false);
        }
    }

    fn pick_distribution(&mut self) {
        let mut choices = vec![None];
        if let Ok(distros) = &self.snapshot.wsl {
            choices.extend(distros.iter().map(|distro| Some(distro.name.clone())));
        }
        let cursor = choices
            .iter()
            .position(|choice| choice == &self.distribution)
            .unwrap_or(0);
        self.distribution_picker = Some(DistributionPicker { choices, cursor });
    }

    fn submit(&mut self, change: Change, notice: &str) -> io::Result<()> {
        self.report(notice.into(), false);
        self.send(Job::Change(change), Pending::Manual)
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

    pub fn can_detach(&self) -> bool {
        !self
            .pending
            .iter()
            .any(|work| matches!(work, Pending::Manual))
            && self
                .selected_device()
                .is_some_and(|device| device.attached() || self.reconnect_enabled(device))
    }

    pub fn target(&self) -> Result<&Distro, String> {
        backend::target_distro(
            self.snapshot.wsl.as_deref().map_err(Clone::clone)?,
            self.distribution.as_deref(),
        )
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
        ubuntu_ready: bool,
        outcome: Option<Result<String, String>>,
    ) {
        assert!(
            updates
                .send(Reply {
                    snapshot: Snapshot {
                        usb: Ok(devices),
                        wsl: Ok(vec![
                            Distro {
                                name: "Ubuntu".into(),
                                running: ubuntu_ready,
                                default: true
                            },
                            Distro {
                                name: "Debian".into(),
                                running: true,
                                default: false
                            },
                        ]),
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

    #[test]
    fn first_attach_submits_on_a_single_press() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, None, Some("1-1"), false)],
            true,
            None,
        );

        press(&mut app, KeyCode::Char('a'));

        assert!(matches!(
            requests.try_recv().unwrap(),
            Job::Change(Change {
                instance_id,
                action: Action::Attach(AttachMode::AllowShare),
                ..
            }) if instance_id == CHOSEN
        ));
    }

    #[test]
    fn offline_unshare_submits_on_a_single_press() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), None, false)],
            true,
            None,
        );

        press(&mut app, KeyCode::Char('u'));

        assert!(matches!(
            requests.try_recv().unwrap(),
            Job::Change(Change {
                instance_id,
                action: Action::Unshare(guid),
                ..
            }) if instance_id == CHOSEN && guid == CHOSEN_SHARE
        ));
    }

    #[test]
    fn reconnect_waits_for_preferred_distro_and_follows_the_share_across_ports() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), true)],
            true,
            None,
        );
        press(&mut app, KeyCode::Char('w'));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('t'));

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
        assert_eq!(change.distribution.as_deref(), Some("Ubuntu"));
        assert!(
            matches!(change.action, Action::Attach(AttachMode::Reconnect(guid)) if guid == CHOSEN_SHARE)
        );
    }

    #[test]
    fn detach_turns_off_reconnect_even_if_attach_is_in_progress() {
        let (mut app, requests, updates) = app_with_test_worker();
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), false)],
            true,
            None,
        );
        press(&mut app, KeyCode::Char('t'));
        app.tick().unwrap();
        assert!(matches!(requests.try_recv().unwrap(), Job::Change(_)));

        press(&mut app, KeyCode::Char('d'));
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
            Some(Ok("attached".into())),
        );
        update(
            &mut app,
            &updates,
            vec![serial(CHOSEN, Some(CHOSEN_SHARE), Some("1-1"), false)],
            true,
            Some(Ok("detached".into())),
        );
        assert!(!app.reconnect_enabled(app.selected_device().unwrap()));
        assert!(requests.try_recv().is_err());
    }
}
