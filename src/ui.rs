use std::io::{self, Write};
use std::time::Duration;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor};
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, DeviceSwitch, USB_LOADING, WSL_LOADING};
use crate::backend::WSL_STOPPED;
use crate::device::{Device, DeviceState};
use crate::feedback::Tone;

const QUIT_HINT: &str = "Q / Esc / Ctrl+C 退出";
const MIN_WIDTH: usize = 28;
const MIN_HEIGHT: usize = 10;

#[derive(Clone, Default, PartialEq, Eq)]
struct Line {
    parts: Vec<(String, Color)>,
    bold: Option<usize>,
}

impl Line {
    fn new(text: impl Into<String>, color: Color) -> Self {
        Self {
            parts: vec![(text.into(), color)],
            bold: None,
        }
    }

    fn add(&mut self, text: impl Into<String>, color: Color) {
        self.parts.push((text.into(), color));
    }
}

struct RestoreTerminal;

impl Drop for RestoreTerminal {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            SetAttribute(Attribute::Reset),
            ResetColor,
            Show,
            LeaveAlternateScreen
        );
    }
}

pub fn run() -> io::Result<()> {
    let mut app = App::new()?;
    terminal::enable_raw_mode()?;
    let _restore = RestoreTerminal;
    let mut output = io::stdout().lock();
    execute!(output, EnterAlternateScreen, Hide, Clear(ClearType::All))?;

    let mut previous = Vec::new();
    let mut previous_size = (0, 0);
    let mut ui = Ui::default();
    while !app.tick()? {
        let size = terminal::size()?;
        let width = usize::from(size.0.saturating_sub(1));
        let height = usize::from(size.1);
        let screen = ui.layout(&app, width, height);
        if screen != previous || size != previous_size {
            draw(&mut output, &screen, width, size != previous_size)?;
            previous = screen;
            previous_size = size;
        }
        if event::poll(Duration::from_millis(80))? {
            ui.handle_input(&mut app, event::read()?, width, height)?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Ui {
    enter_down: bool,
    can_expand: bool,
    expanded: Option<OutputView>,
}

impl Ui {
    fn handle_input(
        &mut self,
        app: &mut App,
        input: Event,
        width: usize,
        height: usize,
    ) -> io::Result<()> {
        match input {
            Event::FocusGained
            | Event::FocusLost
            | Event::Key(KeyEvent {
                code: KeyCode::Enter,
                kind: KeyEventKind::Release,
                ..
            }) => self.enter_down = false,
            // Windows reports repeated key-down events as Press.
            Event::Key(KeyEvent {
                code: KeyCode::Enter,
                ..
            }) if self.enter_down => {}
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if key.code == KeyCode::Enter && key.kind == KeyEventKind::Press {
                    self.enter_down = true;
                }
                let toggle = matches!(key.code, KeyCode::Char('d' | 'D'))
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
                if let Some(view) = &mut self.expanded {
                    if (toggle || key.code == KeyCode::Esc) && key.kind == KeyEventKind::Press {
                        self.expanded = None;
                    } else if matches!(key.code, KeyCode::Char('q' | 'Q' | 'c')) {
                        app.key(key)?;
                    } else {
                        view.scroll(key.code, height.saturating_sub(2));
                    }
                } else if toggle && self.can_expand && key.kind == KeyEventKind::Press {
                    self.expanded = Some(OutputView {
                        text: app.output().into(),
                        offset: 0,
                    });
                } else if width >= MIN_WIDTH && height >= MIN_HEIGHT
                    || !matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Enter)
                {
                    app.key(key)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn draw(output: &mut impl Write, screen: &[Line], width: usize, resized: bool) -> io::Result<()> {
    if resized {
        queue!(output, Clear(ClearType::All))?;
    }
    for (row, line) in screen.iter().enumerate() {
        queue!(output, MoveTo(0, row as u16))?;
        let mut remaining = width;
        for (i, (text, color)) in line.parts.iter().enumerate() {
            let text = fit(text, remaining);
            remaining = remaining.saturating_sub(text.width());
            if line.bold == Some(i) {
                queue!(output, SetAttribute(Attribute::Bold))?;
            }
            queue!(output, SetForegroundColor(*color), Print(text))?;
            if line.bold == Some(i) {
                queue!(output, SetAttribute(Attribute::Reset))?;
            }
        }
        queue!(
            output,
            SetAttribute(Attribute::Reset),
            ResetColor,
            Clear(ClearType::UntilNewLine)
        )?;
    }
    if !screen.is_empty() {
        queue!(output, Clear(ClearType::FromCursorDown))?;
    }
    output.flush()
}

impl Ui {
    fn layout(&mut self, app: &App, width: usize, height: usize) -> Vec<Line> {
        self.can_expand = false;
        if width < MIN_WIDTH || height < MIN_HEIGHT {
            let mut lines = vec![Line::new(" wslplug  请放大终端", Color::Yellow)];
            lines.extend(
                wrap(QUIT_HINT, width)
                    .into_iter()
                    .map(|s| Line::new(s, Color::Grey)),
            );
            lines.truncate(height);
            return lines;
        }
        if let Some(view) = &mut self.expanded {
            return view.layout(width, height);
        }

        let mut screen = vec![header(app, width)];
        let keys = footer(width, height);
        let mut room = height - screen.len() - keys.len();
        let selected = app.selected_device();
        let mut switches = selected.map_or_else(Vec::new, |d| switch_rows(app, d, width));
        let mut notes = selected.map_or_else(Vec::new, |d| device_notes(app, d, width));

        // Reserve the name, identifiers and all controls before allocating
        // lines to messages and output. Even the smallest layout is operable.
        let text_room = room - 2 - switches.len();
        let output = output_lines(app.output(), width);
        let min_output = if output.is_empty() { 0 } else { 2 };
        notes.truncate(text_room.saturating_sub(min_output).min(3));
        let preview = output
            .len()
            .min(4)
            .min(text_room.saturating_sub(notes.len() + 1));
        self.can_expand = preview < output.len();
        if preview > 0 {
            room -= preview + 1;
        }

        if app.snapshot.usb.is_err() || app.devices().is_empty() {
            let (text, color) = match &app.snapshot.usb {
                Err(error) if error == USB_LOADING => (USB_LOADING, Color::Cyan),
                Err(_) => (
                    "无法确认设备状态。请检查下方输出，按 R 刷新。",
                    Color::Yellow,
                ),
                Ok(_) => ("插入要接入 WSL 的 USB 设备。", Color::Grey),
            };
            if room > 2 {
                screen.push(Line::default());
            }
            screen.extend(
                wrap(text, width - 2)
                    .into_iter()
                    .map(|s| Line::new(format!("  {s}"), color)),
            );
        } else {
            let available = room - switches.len() - notes.len();
            let gap = usize::from(available >= 8);
            let pad = usize::from(available >= 11 && selected.is_some());
            let note_pad = usize::from(available >= 16 && !notes.is_empty());
            let visible = (available - pad - note_pad) / (2 + gap);
            let index = app.selected_index();
            let start = index
                .unwrap_or(0)
                .saturating_sub(visible / 2)
                .min(app.devices().len().saturating_sub(visible));
            for (i, device) in app.devices().iter().enumerate().skip(start).take(visible) {
                if gap > 0 {
                    screen.push(Line::default());
                }
                let chosen = Some(i) == index;
                screen.extend(device_rows(app, device, chosen, width));
                if chosen {
                    if pad > 0 {
                        screen.push(Line::default());
                    }
                    screen.append(&mut switches);
                    if note_pad > 0 {
                        screen.push(Line::default());
                    }
                    screen.append(&mut notes);
                }
            }
        }
        screen.resize_with(room + 1, Line::default);
        if preview > 0 {
            let hint = if self.can_expand {
                format!("D 展开（共 {} 行）", output.len())
            } else {
                String::new()
            };
            screen.push(output_heading(width, &hint));
            screen.extend(output.into_iter().take(preview));
        }
        screen.extend(keys);
        screen
    }
}

fn header(app: &App, width: usize) -> Line {
    let (badge, color) = match &app.snapshot.wsl_ready {
        Ok(()) => ("● WSL 2 已就绪", Color::Green),
        Err(e) if e == WSL_LOADING => ("查询 WSL 2…", Color::Cyan),
        Err(e) if e == WSL_STOPPED => ("○ 等待 WSL 2", Color::Yellow),
        Err(_) => ("! WSL 2 查询失败", Color::Yellow),
    };
    let mut line = Line::new("  wslplug", Color::Cyan);
    line.bold = Some(0);
    let room = width - 11 - badge.width();
    let position = app.selected_index().map_or_else(String::new, |i| {
        format!("    {} / {}", i + 1, app.devices().len())
    });
    line.add(
        if position.width() < room {
            cell(&position, room)
        } else {
            " ".repeat(room)
        },
        Color::DarkGrey,
    );
    line.add(badge, color);
    line
}

fn device_rows(app: &App, device: &Device, selected: bool, width: usize) -> [Line; 2] {
    let (status, color) = match device.state() {
        DeviceState::Attached => ("● 已接入", Color::Green),
        _ if device.bus_id.is_none() => ("× 已拔出", Color::DarkGrey),
        _ if device.bus().is_none() => ("! 不支持", Color::Red),
        DeviceState::Shared => ("◇ 已共享", Color::Yellow),
        DeviceState::Unshared => ("○ 未共享", Color::Grey),
    };
    let compact = width < 40;
    let indent = if compact { "  " } else { "    " };
    let arrow = if compact { "▸ " } else { "  ▸ " };
    let mut name = Line::new(if selected { arrow } else { indent }, Color::Cyan);
    let space = width - indent.len() - status.width() - if compact { 1 } else { 2 };
    name.add(cell(&device.description, space - 1), Color::Reset);
    if selected {
        name.bold = Some(1);
    }
    name.add(format!(" {status}"), color);

    let vid = device.vid_pid().unwrap_or_else(|| "—".into());
    let bus = device.bus().unwrap_or("—");
    let meta = if compact {
        format!("{indent}{bus}   {vid}")
    } else {
        format!("{indent}BUSID  {}    VID:PID  {vid}", cell(bus, 5))
    };
    let mut ids = Line::new(&meta, Color::DarkGrey);
    if !selected && app.reconnect_enabled(device) && meta.width() + 12 <= width {
        ids.add("   自动重连", Color::Cyan);
    }
    [name, ids]
}

fn switch_rows(app: &App, device: &Device, width: usize) -> Vec<Line> {
    let (indent, gap, spacing) = match width {
        50.. => ("    ", "    ", "  "),
        40.. => ("   ", " ", " "),
        32.. => (" ", " ", ""),
        _ => ("  ", "  ", " "),
    };
    let mut rows = Vec::new();
    let mut row = Line::new(indent, Color::Reset);
    for (index, switch) in DeviceSwitch::ALL.into_iter().enumerate() {
        if index == 2 && width < 32 {
            rows.push(row);
            row = Line::new(indent, Color::Reset);
        } else if index > 0 {
            row.add(gap, Color::Reset);
        }
        let label = match switch {
            DeviceSwitch::Share => "共享",
            DeviceSwitch::Attach => "接入",
            DeviceSwitch::Reconnect => "自动重连",
        };
        let enabled = app.switch_enabled(device, switch);
        let unavailable = app.switch_unavailable_reason(device, switch).is_some();
        let value = if enabled { "开" } else { "关" };
        let marker = if unavailable { "×" } else { "" };
        let color = if unavailable {
            Color::DarkGrey
        } else if enabled {
            Color::Green
        } else {
            Color::Grey
        };
        let focus = switch == app.focused_switch();
        let pad = if (32..40).contains(&width) { "" } else { " " };
        row.add(if focus { "[" } else { pad }, Color::Cyan);
        row.add(format!("{marker}{label}{spacing}{value}"), color);
        row.add(if focus { "]" } else { pad }, Color::Cyan);
    }
    rows.push(row);
    rows
}

fn device_notes(app: &App, device: &Device, width: usize) -> Vec<Line> {
    let (text, color) = if let Some((text, tone)) = app.message(device) {
        let (mark, color) = match tone {
            Tone::Success => ("✓", Color::Green),
            Tone::Error => ("!", Color::Red),
            Tone::Busy => ("…", Color::Cyan),
            Tone::Waiting => ("·", Color::Yellow),
        };
        (format!("{mark} {text}"), color)
    } else if let Some(reason) = app.switch_unavailable_reason(device, app.focused_switch()) {
        (reason.to_owned(), Color::Yellow)
    } else if let Some(client) = &device.client_ip_address {
        (format!("客户端  {client}"), Color::Grey)
    } else if device.bus_id.is_none() {
        ("设备已拔出，仍可取消共享。".into(), Color::Grey)
    } else if device.is_forced {
        ("取消强制共享后可在 Windows 使用。".into(), Color::Grey)
    } else if device.persisted_guid.is_none() && device.bus().is_some() {
        ("首次共享需要管理员授权。".into(), Color::Grey)
    } else {
        return Vec::new();
    };
    let indent = if width < 40 { "  " } else { "    " };
    wrap(&text, width - indent.len())
        .into_iter()
        .map(|s| Line::new(format!("{indent}{s}"), color))
        .collect()
}

fn footer(width: usize, height: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    if height >= 12 {
        lines.push(Line::new("─".repeat(width), Color::DarkGrey));
    }
    let navigation = if width >= 50 {
        "  ↑↓ 选择设备    ←→ 选择开关    Enter 切换"
    } else {
        " ↑↓ 设备  ←→ 开关 Enter 切换"
    };
    let shortcuts = if width < 32 {
        "R 刷新  Q/Esc/Ctrl+C 退出".into()
    } else {
        format!("R 刷新  {QUIT_HINT}")
    };
    if height < 20 && navigation.width() + 4 + shortcuts.width() <= width {
        lines.push(Line::new(
            format!("{navigation}    {shortcuts}"),
            Color::Grey,
        ));
    } else {
        lines.push(Line::new(navigation, Color::Grey));
        lines.push(Line::new(format!("  {shortcuts}"), Color::Grey));
    }
    lines
}

fn output_lines(text: &str, width: usize) -> Vec<Line> {
    let mut result = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            result.push(Line::default());
        } else {
            result.extend(
                wrap(line, width - 2)
                    .into_iter()
                    .map(|s| Line::new(format!("  {s}"), Color::Grey)),
            );
        }
    }
    result
}

fn output_heading(width: usize, hint: &str) -> Line {
    let mut heading = Line::new("── ", Color::DarkGrey);
    heading.add("输出", Color::Grey);
    heading.add(
        format!(" {} ", "─".repeat(width.saturating_sub(9 + hint.width()))),
        Color::DarkGrey,
    );
    heading.add(hint, Color::Cyan);
    heading
}

// Keep the opened output stable while the worker refreshes or retries.
struct OutputView {
    text: String,
    offset: usize,
}

impl OutputView {
    fn scroll(&mut self, key: KeyCode, page: usize) {
        match key {
            KeyCode::Up => self.offset = self.offset.saturating_sub(1),
            KeyCode::Down => self.offset = self.offset.saturating_add(1),
            KeyCode::PageUp => self.offset = self.offset.saturating_sub(page),
            KeyCode::PageDown => self.offset = self.offset.saturating_add(page),
            _ => {}
        }
    }

    fn layout(&mut self, width: usize, height: usize) -> Vec<Line> {
        let output = output_lines(&self.text, width);
        let page = height - 2;
        self.offset = self.offset.min(output.len().saturating_sub(page));
        let hint = format!(
            "{}–{} / {}",
            self.offset + 1,
            (self.offset + page).min(output.len()),
            output.len()
        );
        let mut lines = vec![output_heading(width, &hint)];
        lines.extend(output.into_iter().skip(self.offset).take(page));
        lines.resize_with(height - 1, Line::default);
        let help = if width >= 50 {
            "  ↑↓ 滚动    PgUp/PgDn 翻页    D / Esc 返回"
        } else {
            " ↑↓ PgUp/PgDn  D/Esc 返回"
        };
        lines.push(Line::new(help, Color::Grey));
        lines
    }
}

fn fit(text: &str, width: usize) -> String {
    let clean = text
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    if clean.width() <= width {
        return clean;
    }
    if width == 0 {
        return String::new();
    }
    let mut result = String::new();
    let mut remaining = width - 1;
    for character in clean.chars() {
        let size = character.width().unwrap_or(0);
        if size > remaining {
            break;
        }
        remaining -= size;
        result.push(character);
    }
    result.push('…');
    result
}

fn cell(text: &str, width: usize) -> String {
    let mut text = fit(text, width);
    text.push_str(&" ".repeat(width.saturating_sub(text.width())));
    text
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for character in text.chars().map(|character| {
        if character.is_control() {
            ' '
        } else {
            character
        }
    }) {
        let size = character.width().unwrap_or(0);
        if used + size > width {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        line.push(character);
        used += size;
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{ChangeOutcome, Reply, Snapshot};
    use std::sync::mpsc;

    fn devices() -> Vec<Device> {
        [
            ("串口开发板 USB Serial CH340", Some("1-4"), true, true),
            ("Logitech USB Receiver", Some("1-6"), false, false),
            ("STM32 STLink", Some("2-1"), true, false),
            ("USB Serial CP2102", None, true, false),
            ("Unsupported device", Some("IncompatibleHub"), false, false),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (name, bus, shared, attached))| Device {
            instance_id: format!(r"USB\VID_1A86&PID_7523\{i}"),
            description: name.into(),
            bus_id: bus.map(str::to_owned),
            persisted_guid: shared.then(|| format!("88c579e5-4888-4ba9-946a-f688dc57f34{i}")),
            client_ip_address: attached.then(|| "172.18.0.1".into()),
            is_forced: false,
        })
        .collect()
    }

    fn app_with_output(text: &str) -> App {
        let (jobs, _requests) = mpsc::channel();
        let (updates, replies) = mpsc::channel();
        let mut app = App::with_worker(jobs, replies);
        let mut list = devices();
        list[0].client_ip_address = None;
        app.selected = Some(list[0].instance_id.clone());
        app.snapshot = Snapshot {
            usb: Ok(list),
            wsl_ready: Ok(()),
        };
        for code in [KeyCode::Right, KeyCode::Enter] {
            app.key(KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
        }
        updates
            .send(Reply {
                snapshot: Snapshot {
                    usb: Ok(devices()),
                    wsl_ready: Ok(()),
                },
                outcome: Some(Ok(ChangeOutcome::Done)),
                output: text.into(),
            })
            .unwrap();
        app.tick().unwrap();
        app
    }

    fn render(ui: &mut Ui, app: &App, width: usize, height: usize) -> String {
        let lines = ui.layout(app, width, height);
        assert_eq!(lines.len(), height);
        lines
            .into_iter()
            .map(|line| {
                let text = line.parts.into_iter().map(|p| p.0).collect::<String>();
                assert!(text.width() <= width, "{width}x{height} {text:?} overflow");
                text.trim_end().to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn all_device_states_are_visible_but_only_one_switch_row() {
        let mut ui = Ui::default();
        let app = app_with_output("");
        let text = render(&mut ui, &app, 79, 26);
        for badge in ["● 已接入", "○ 未共享", "◇ 已共享", "× 已拔出", "! 不支持"]
        {
            assert_eq!(text.matches(badge).count(), 1);
        }
        assert_eq!(text.matches("[接入").count(), 1);
        assert_eq!(text.matches("自动重连").count(), 1);
        assert!(!text.contains("输出"));
    }

    #[test]
    fn refresh_failures_are_distinct_from_loading_or_waiting() {
        let mut ui = Ui::default();
        let mut app = app_with_output("operation log");
        app.snapshot.wsl_ready = Err(WSL_STOPPED.into());
        let text = render(&mut ui, &app, 64, 16);
        assert!(text.contains("等待 WSL 2") && text.contains("operation log"));
        app.snapshot.wsl_ready = Err("Wsl/E_ACCESSDENIED".into());
        let text = render(&mut ui, &app, 28, 10);
        assert!(text.contains("查询失败") && text.contains("Wsl/E_ACCESSDENIED"));
        app.snapshot.wsl_ready = Ok(());
        assert!(render(&mut ui, &app, 64, 16).contains("operation log"));
        app.snapshot.usb = Err("usbipd state failed".into());
        let text = render(&mut ui, &app, 28, 10);
        assert!(text.contains("无法确认设备状态") && text.contains("usbipd state failed"));
        let loading = App::with_worker(mpsc::channel().0, mpsc::channel().1);
        let text = render(&mut ui, &loading, 64, 16);
        assert!(text.contains(USB_LOADING) && !text.contains("输出"));
    }

    #[test]
    fn controls_and_status_fit_even_with_long_output() {
        let mut ui = Ui::default();
        let app = app_with_output(&"very long diagnostic message\n".repeat(12));
        for width in [
            28, 29, 31, 32, 35, 39, 40, 42, 49, 50, 56, 64, 72, 78, 80, 120,
        ] {
            for height in 10..=32 {
                let text = render(&mut ui, &app, width, height);
                assert!(text.contains("▸") && text.contains("● 已接入"));
                assert!(text.contains("[接入") && text.contains("自动重连"));
                assert!(text.contains("D 展开"));
                assert!(text.contains("✓"));
            }
        }
    }

    #[test]
    fn output_expands_only_on_overflow_and_scrolls_independently() {
        let mut ui = Ui::default();
        let mut app = app_with_output("first\r\n\r\nthird\nlast");
        let key = |ui: &mut Ui, app: &mut App, code| {
            ui.handle_input(
                app,
                Event::Key(KeyEvent::new(code, KeyModifiers::NONE)),
                60,
                16,
            )
            .unwrap()
        };
        let text = render(&mut ui, &app, 60, 16);
        assert!(text.contains("输出") && text.contains("first\n\n  third\n  last"));
        assert!(!text.contains("展开"));
        key(&mut ui, &mut app, KeyCode::Char('d'));
        assert!(ui.expanded.is_none());

        let mut app = app_with_output(&format!("{}last", "diagnostic line\n".repeat(30)));
        let text = render(&mut ui, &app, 60, 16);
        assert!(text.contains("D 展开（共 31 行）"));
        assert_eq!(text.matches("diagnostic line").count(), 4);
        key(&mut ui, &mut app, KeyCode::Char('D'));
        key(&mut ui, &mut app, KeyCode::Down);
        key(&mut ui, &mut app, KeyCode::PageDown);
        assert_eq!(ui.expanded.as_ref().unwrap().offset, 15);
        key(&mut ui, &mut app, KeyCode::PageDown);
        assert!(render(&mut ui, &app, 60, 16).contains("last"));
        key(&mut ui, &mut app, KeyCode::PageUp);
        key(&mut ui, &mut app, KeyCode::Up);
        assert_eq!(ui.expanded.as_ref().unwrap().offset, 2);
        key(&mut ui, &mut app, KeyCode::Esc);
        assert!(ui.expanded.is_none());
        assert_eq!(app.selected_index(), Some(0));
        assert!(render(&mut ui, &app, 60, 16).contains("D 展开"));
    }
}
