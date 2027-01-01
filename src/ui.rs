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
const DEVICE_HEIGHT: usize = 4;
// Borders and padding, compact IDs, a gap, and three switches with focus slots.
const INLINE_WIDTH: usize = 4 + 15 + 1 + 33;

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

    fn width(&self) -> usize {
        self.parts.iter().map(|(text, _)| text.width()).sum()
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
    first: usize,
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
        let room = height - screen.len() - keys.len();
        let selected = app.selected_device();
        let controls_below = width < INLINE_WIDTH && selected.is_some();
        let reserved = usize::from(controls_below) + usize::from(selected.is_some());
        let minimum = if app.devices().is_empty() {
            2
        } else {
            DEVICE_HEIGHT + reserved
        };
        let output = output_lines(app.output(), width);
        let preview = output.len().min(4).min(room.saturating_sub(minimum + 1));
        self.can_expand = preview < output.len();
        let room = room - preview - usize::from(preview > 0);

        if app.devices().is_empty() {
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
            let visible = (room - reserved) / DEVICE_HEIGHT;
            let index = app.selected_index();
            if let Some(i) = index {
                self.first = self.first.clamp((i + 1).saturating_sub(visible), i);
            } else {
                self.first = 0;
            }
            let devices = app.devices();
            self.first = self.first.min(devices.len().saturating_sub(visible));
            let end = (self.first + visible).min(devices.len());
            for (offset, device) in devices[self.first..end].iter().enumerate() {
                let i = self.first + offset;
                let above = if i == self.first { self.first } else { 0 };
                let below = if i + 1 == end { devices.len() - end } else { 0 };
                screen.extend(device_rows(
                    app,
                    device,
                    Some(i) == index,
                    width,
                    above,
                    below,
                ));
            }
            // Only use spare rows for wrapping. Keep narrow-screen switches
            // anchored even when the next device has no hint or a longer one.
            if let Some(device) = selected {
                let before_notes = room + 1 - usize::from(controls_below);
                let note_rows =
                    (before_notes - screen.len()).min(if controls_below { 3 } else { 2 });
                let notes = device_notes(app, device, width, note_rows);
                let reserved = if controls_below {
                    note_rows
                } else {
                    notes.len()
                };
                screen.resize_with(before_notes - reserved, Line::default);
                if controls_below {
                    screen.push(switch_line(app, device, width));
                }
                screen.extend(notes);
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

fn frame_rule(width: usize, color: Color, top: bool, hidden: usize) -> Line {
    let (left, right, arrow) = if top {
        ('┌', '┐', '↑')
    } else {
        ('└', '┘', '↓')
    };
    if hidden == 0 {
        return Line::new(format!("{left}{}{right}", "─".repeat(width - 2)), color);
    }
    let hint = format!(" {arrow} {hidden} 台 ");
    let span = width - 2 - hint.width();
    let mut line = Line::new(format!("{left}{}", "─".repeat(span / 2)), color);
    line.add(hint, Color::Grey);
    line.add(format!("{}{right}", "─".repeat(span - span / 2)), color);
    line
}

fn device_rows(
    app: &App,
    device: &Device,
    selected: bool,
    width: usize,
    above: usize,
    below: usize,
) -> [Line; DEVICE_HEIGHT] {
    let (status, color) = match device.state() {
        DeviceState::Attached => ("● 已接入", Color::Green),
        _ if device.bus_id.is_none() => ("× 已拔出", Color::DarkGrey),
        _ if device.bus().is_none() => ("! 不支持", Color::Red),
        DeviceState::Shared => ("◇ 已共享", Color::Yellow),
        DeviceState::Unshared => ("○ 未共享", Color::Grey),
    };
    let border = if selected {
        Color::Cyan
    } else {
        Color::DarkGrey
    };
    let inner = width - 4;
    let mut name = Line::new("│ ", border);
    name.add(
        cell(&device.description, inner - status.width() - 1),
        if selected { Color::White } else { Color::Reset },
    );
    if selected {
        name.bold = Some(1);
    }
    name.add(format!(" {status}"), color);
    name.add(" │", border);

    let vid = device.vid_pid().unwrap_or_else(|| "—".into());
    let bus = cell(device.bus().unwrap_or("—"), 5);
    let meta = match width {
        86.. => format!("BUSID  {bus}    VID:PID  {vid}"),
        72.. | 44..INLINE_WIDTH => format!("BUSID {bus}   VID:PID {vid}"),
        _ => format!("{bus} {vid}"),
    };
    let mut right = if selected && width >= INLINE_WIDTH {
        switch_line(app, device, inner - meta.width() - 1)
    } else if !selected && app.reconnect_enabled(device) {
        Line::new("自动重连", Color::Cyan)
    } else {
        Line::default()
    };
    let mut ids = Line::new("│ ", border);
    ids.add(cell(&meta, inner - right.width()), Color::DarkGrey);
    ids.parts.append(&mut right.parts);
    ids.add(" │", border);
    [
        frame_rule(width, border, true, above),
        name,
        ids,
        frame_rule(width, border, false, below),
    ]
}

fn switch_line(app: &App, device: &Device, width: usize) -> Line {
    let (gap, spacing) = match width {
        45.. => ("    ", "  "),
        36.. => (" ", " "),
        _ => (" ", ""),
    };
    let compact = width < 33;
    let mut row = Line::default();
    for (index, switch) in DeviceSwitch::ALL.into_iter().enumerate() {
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
        if index > 0 && !(compact && unavailable) {
            row.add(gap, Color::Reset);
        }
        let focused = switch == app.focused_switch();
        let pad = if compact { "" } else { " " };
        row.add(if focused { "[" } else { pad }, Color::Cyan);
        row.add(format!("{marker}{label}{spacing}{value}"), color);
        row.add(if focused { "]" } else { pad }, Color::Cyan);
    }
    row
}

fn device_notes(app: &App, device: &Device, width: usize, rows: usize) -> Vec<Line> {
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
    let label = if width < 40 { " " } else { "  提示  " };
    let indent = " ".repeat(label.width());
    let space = width - label.width();
    let parts = wrap(&text, space);
    let more = parts.len() > rows;
    parts
        .into_iter()
        .take(rows)
        .enumerate()
        .map(|(i, mut s)| {
            let mut line = Line::new(if i == 0 { label } else { &indent }, Color::DarkGrey);
            if more && i + 1 == rows {
                s = fit(&format!("{s}…"), space);
            }
            line.add(s, color);
            line
        })
        .collect()
}

fn footer(width: usize, height: usize) -> Vec<Line> {
    if height == MIN_HEIGHT && width < INLINE_WIDTH {
        return vec![Line::new("↑↓ ←→ Enter切换 R刷新 Q退出", Color::Grey)];
    }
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
    if height <= 32 && navigation.width() + 4 + shortcuts.width() <= width {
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
        app.snapshot = Snapshot {
            usb: Ok(list),
            wsl_ready: Ok(()),
        };
        for code in [KeyCode::Down, KeyCode::Right, KeyCode::Enter] {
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
        assert!(!text.contains('▸'));
        assert!(!text.contains(" 台 "));
        let lines = ui.layout(&app, 79, 26);
        for i in 0..app.devices().len() {
            let start = 1 + i * DEVICE_HEIGHT;
            let frame = &lines[start..start + DEVICE_HEIGHT];
            let color = if i == 0 { Color::Cyan } else { Color::DarkGrey };
            for (row, (left, right)) in
                frame
                    .iter()
                    .zip([('┌', '┐'), ('│', '│'), ('│', '│'), ('└', '┘')])
            {
                assert_eq!(row.width(), 79);
                let first = row.parts.first().unwrap();
                let last = row.parts.last().unwrap();
                assert!(first.0.starts_with(left) && last.0.ends_with(right));
                assert_eq!((first.1, last.1), (color, color));
            }
            assert_eq!(frame[1].bold, (i == 0).then_some(1));
        }
    }

    #[test]
    fn only_crossing_the_edge_scrolls_and_counts_hidden_devices() {
        let mut ui = Ui::default();
        let mut app = app_with_output("");
        let mut press = |code| {
            ui.handle_input(
                &mut app,
                Event::Key(KeyEvent::new(code, KeyModifiers::NONE)),
                79,
                16,
            )
            .unwrap();
            let text = render(&mut ui, &app, 79, 16);
            assert_eq!(text.matches('┌').count(), 3);
            assert_eq!(text.matches('┘').count(), 3);
            (ui.first, text)
        };
        let (start, text) = press(KeyCode::Down);
        assert_eq!(start, 0);
        assert!(text.lines().nth(12).unwrap().contains("↓ 2 台"));
        assert!(!text.contains("↑ 1 台"));
        assert_eq!(press(KeyCode::Down).0, 0);
        let (start, text) = press(KeyCode::Down);
        assert_eq!(start, 1);
        assert!(text.lines().nth(1).unwrap().contains("↑ 1 台"));
        assert!(text.lines().nth(12).unwrap().contains("↓ 1 台"));
        let (start, text) = press(KeyCode::Down);
        assert_eq!(start, 2);
        assert!(text.lines().nth(1).unwrap().contains("↑ 2 台"));
        assert!(!text.contains("↓ 1 台"));
        assert_eq!(press(KeyCode::Up).0, 2);
        assert_eq!(press(KeyCode::Up).0, 2);
        assert_eq!(press(KeyCode::Up).0, 1);
        assert_eq!(press(KeyCode::Up).0, 0);
    }

    #[test]
    fn removing_the_selected_device_only_scrolls_to_fill_the_last_page() {
        let (jobs, _requests) = mpsc::channel();
        let (updates, replies) = mpsc::channel();
        let mut app = App::with_worker(jobs, replies);
        let mut ui = Ui::default();
        let mut refresh = |app: &mut App, list| {
            updates
                .send(Reply {
                    snapshot: Snapshot {
                        usb: Ok(list),
                        wsl_ready: Ok(()),
                    },
                    outcome: None,
                    output: String::new(),
                })
                .unwrap();
            app.tick().unwrap();
            let text = render(&mut ui, app, 79, 16);
            (ui.first, text)
        };
        let (_, initial) = refresh(&mut app, devices());
        assert!(!initial.contains("[共享"));
        for _ in 0..4 {
            app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
                .unwrap();
        }
        let (start, before) = refresh(&mut app, devices());
        assert_eq!(start, 1);
        assert!(before.contains("4 / 5") && before.contains("↓ 1 台"));
        let mut remaining = devices();
        remaining.remove(3);
        let (start, after) = refresh(&mut app, remaining);
        assert_eq!(start, 1);
        assert!(after.contains("4 / 4") && !after.contains("↓ 1 台"));
        assert!(
            after
                .lines()
                .nth(10)
                .unwrap()
                .contains("Unsupported device")
        );
        let (start, last) = refresh(&mut app, devices().into_iter().take(3).collect());
        assert_eq!(start, 0);
        assert!(last.contains("3 / 3") && !last.contains("↑ 1 台"));
        assert!(last.lines().nth(10).unwrap().contains("STM32 STLink"));
    }

    #[test]
    fn resizing_keeps_the_selected_frame_and_moves_controls_only_on_narrow_screens() {
        let mut ui = Ui::default();
        let mut app = app_with_output("");
        for _ in 0..2 {
            app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
                .unwrap();
        }
        let narrow = render(&mut ui, &app, 28, 10);
        assert_eq!(ui.first, 2);
        assert!(narrow.lines().nth(1).unwrap().contains("↑ 2 台"));
        assert!(narrow.lines().nth(2).unwrap().contains("STM32 STLink"));
        assert!(narrow.lines().nth(4).unwrap().contains("↓ 2 台"));
        assert!(narrow.lines().skip(5).any(|line| line.contains("[接入")));
        let wide = render(&mut ui, &app, 100, 30);
        assert_eq!(ui.first, 0);
        assert!(wide.lines().nth(11).unwrap().contains("[接入"));
        assert!(!wide.contains(" 台 "));
    }

    #[test]
    fn narrow_switches_stay_put_as_feedback_wraps_or_disappears() {
        let mut ui = Ui::default();
        let mut app = app_with_output("");
        let controls_at =
            |screen: &str| screen.lines().position(|s| s.contains("自动重连")).unwrap();
        let before = render(&mut ui, &app, 28, 20);
        for _ in 0..2 {
            app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
                .unwrap();
        }
        let empty = render(&mut ui, &app, 28, 20);
        for code in [KeyCode::Down, KeyCode::Right, KeyCode::Enter] {
            app.key(KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
        }
        let wrapped = render(&mut ui, &app, 28, 20);
        assert!(
            wrapped
                .lines()
                .nth(controls_at(&wrapped) + 2)
                .unwrap()
                .contains("插入")
        );
        assert_eq!(controls_at(&before), controls_at(&wrapped));
        assert_eq!(controls_at(&empty), controls_at(&wrapped));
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
        for width in MIN_WIDTH..=100 {
            for height in MIN_HEIGHT..=33 {
                let text = render(&mut ui, &app, width, height);
                assert!(text.contains("┌") && text.contains("● 已接入"));
                assert_eq!(text.matches('┌').count(), text.matches('┘').count());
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
