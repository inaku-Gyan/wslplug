use std::io::{self, Write};
use std::time::Duration;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind};
use crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor};
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, DeviceChoice};
use crate::device::{Device, DeviceState};

const QUIT_HINT: &str = "Q / Esc / Ctrl+C 退出";
const MIN_WIDTH: usize = 28;
const MIN_HEIGHT: usize = 10;

#[derive(Default, PartialEq, Eq)]
struct Line {
    parts: Vec<(String, Color)>,
    selected: bool,
}

impl Line {
    fn new(text: impl Into<String>, color: Color) -> Self {
        Self {
            parts: vec![(text.into(), color)],
            selected: false,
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
    let mut enter_down = false;
    while !app.tick()? {
        let size = terminal::size()?;
        let width = usize::from(size.0.saturating_sub(1));
        let height = usize::from(size.1);
        let screen = layout(&app, width, height);
        if screen != previous || size != previous_size {
            draw(&mut output, &screen, width, size != previous_size)?;
            previous = screen;
            previous_size = size;
        }
        if event::poll(Duration::from_millis(80))? {
            handle_input(
                &mut app,
                &mut enter_down,
                event::read()?,
                width >= MIN_WIDTH && height >= MIN_HEIGHT,
            )?;
        }
    }
    Ok(())
}

fn handle_input(
    app: &mut App,
    enter_down: &mut bool,
    input: Event,
    device_controls_visible: bool,
) -> io::Result<()> {
    match input {
        Event::FocusGained
        | Event::FocusLost
        | Event::Key(KeyEvent {
            code: KeyCode::Enter,
            kind: KeyEventKind::Release,
            ..
        }) => *enter_down = false,
        // Windows reports repeated key-down events as Press.
        Event::Key(KeyEvent {
            code: KeyCode::Enter,
            ..
        }) if *enter_down => {}
        Event::Key(key) => {
            if key.code == KeyCode::Enter && key.kind == KeyEventKind::Press {
                *enter_down = true;
            }
            if device_controls_visible
                || !matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Enter)
            {
                app.key(key)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn draw(output: &mut impl Write, screen: &[Line], width: usize, resized: bool) -> io::Result<()> {
    if resized {
        queue!(output, Clear(ClearType::All))?;
    }
    for (row, line) in screen.iter().enumerate() {
        queue!(output, MoveTo(0, row as u16))?;
        if line.selected {
            queue!(output, SetAttribute(Attribute::Reverse))?;
        }
        let mut remaining = width;
        for (text, color) in &line.parts {
            let text = fit(text, remaining);
            remaining = remaining.saturating_sub(text.width());
            queue!(output, SetForegroundColor(*color), Print(text))?;
        }
        if line.selected {
            queue!(output, Print(" ".repeat(remaining)))?;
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

fn layout(app: &App, width: usize, height: usize) -> Vec<Line> {
    let mut screen = vec![Line::new(" wslplug", Color::Cyan)];
    if width < MIN_WIDTH || height < MIN_HEIGHT {
        screen[0].add("　请放大终端", Color::Yellow);
        screen.extend(
            wrap(&format!(" {QUIT_HINT}"), width)
                .into_iter()
                .take(height.saturating_sub(1))
                .map(|part| Line::new(part, Color::Yellow)),
        );
        return screen;
    }

    screen[0].add("   Windows → WSL 2", Color::Grey);
    let wsl = &app.snapshot.wsl_ready;
    screen.push(if wsl.is_ok() {
        Line::new(" WSL 2 已就绪", Color::Green)
    } else {
        Line::new(" 等待 WSL 2", Color::Yellow)
    });

    let narrow = width < 62;
    screen.push(if narrow {
        Line::new("   设备", Color::Grey)
    } else {
        columns(
            width,
            "BUSID",
            "VID:PID",
            "设备",
            "状态",
            "重连",
            Color::Grey,
        )
    });

    let device = app.selected_device();
    let keys = footer(width);
    let rows_per_device = if narrow { 2 } else { 1 };
    let expanded_rows = usize::from(device.is_some());
    let info_room =
        height.saturating_sub(screen.len() + keys.len() + rows_per_device + expanded_rows + 1);
    let mut info = Vec::new();
    if let Some(device) = device {
        let detail = device_detail(app, device);
        info.extend(
            wrap(&detail, width)
                .into_iter()
                .take(1)
                .map(|part| Line::new(part, Color::Grey)),
        );
    }
    let message = if app.reconnecting() {
        " 正在自动接入 WSL 2…"
    } else if app.notice.is_empty() {
        wsl.as_ref().err().map(String::as_str).unwrap_or("")
    } else {
        &app.notice
    };
    let tone = if app.error { Color::Red } else { Color::Grey };
    let message_lines = wrap(message, width);
    let message_rows = if height >= 15 { 2 } else { 1 };
    let message_rows = message_rows.min(info_room).min(message_lines.len());
    info.truncate(info_room - message_rows);
    info.extend(
        message_lines
            .into_iter()
            .take(message_rows)
            .map(|part| Line::new(part, tone)),
    );

    let room = height.saturating_sub(screen.len() + keys.len() + info.len() + 1);
    if let Err(error) = &app.snapshot.usb {
        screen.extend(
            wrap(error, width)
                .into_iter()
                .take(room)
                .map(|part| Line::new(part, Color::Yellow)),
        );
    } else if app.devices().is_empty() {
        screen.push(Line::new(" 插入要接入 WSL 的 USB 设备。", Color::Grey));
    } else {
        let index = app.selected_index();
        let visible = (room.saturating_sub(expanded_rows) / rows_per_device).max(1);
        let start = index.unwrap_or(0).saturating_sub(visible - 1);
        for (index_in_list, item) in app.devices().iter().enumerate().skip(start).take(visible) {
            let selected = index == Some(index_in_list);
            show_device(&mut screen, app, item, selected, narrow, width);
            if selected {
                screen.push(state_row(app, item, width));
            }
        }
    }
    let before_footer = height.saturating_sub(keys.len() + info.len() + 1);
    screen.truncate(before_footer);
    screen.resize_with(before_footer, Line::default);
    screen.push(Line::new("─".repeat(width), Color::DarkGrey));
    screen.extend(info);
    screen.extend(keys);
    screen
}

fn columns(
    width: usize,
    bus: &str,
    vid: &str,
    name: &str,
    status: &str,
    reconnect: &str,
    tone: Color,
) -> Line {
    let name_width = width.saturating_sub(42);
    let mut row = Line::new(
        format!(
            "   {}{}{} ",
            cell(bus, 8),
            cell(vid, 12),
            cell(name, name_width)
        ),
        Color::Reset,
    );
    row.add(cell(status, 14), tone);
    row.add(reconnect, tone);
    row
}

fn show_device(
    screen: &mut Vec<Line>,
    app: &App,
    device: &Device,
    selected: bool,
    narrow: bool,
    width: usize,
) {
    let bus = device.bus();
    let vid = device.vid_pid().unwrap_or_else(|| "—".into());
    let reconnect = if app.reconnect_enabled(device) {
        "自动"
    } else {
        "—"
    };
    let (status, color) = match device.state() {
        DeviceState::Attached => ("● 已接入", Color::Green),
        _ if device.bus_id.is_none() => ("已拔出", Color::Grey),
        _ if bus.is_none() => ("不支持", Color::Yellow),
        DeviceState::Shared => ("◇ 已共享", Color::Yellow),
        DeviceState::Unshared => ("○ 未共享", Color::Grey),
    };
    let bus = bus.unwrap_or("—");
    let marker = if selected { " ▸ " } else { "   " };
    if narrow {
        let mut name = Line::new(format!("{marker}{}", device.description), Color::Reset);
        name.selected = selected;
        screen.push(name);
        let mut detail = Line::new(format!("   {bus} {vid}  {status}"), color);
        if reconnect == "自动" {
            detail.add(" · 自动", Color::Cyan);
        }
        screen.push(detail);
    } else {
        let mut row = columns(
            width,
            bus,
            &vid,
            &device.description,
            status,
            reconnect,
            color,
        );
        row.parts[0].0.replace_range(..3, marker);
        row.selected = selected;
        screen.push(row);
    }
}

fn state_row(app: &App, device: &Device, width: usize) -> Line {
    let compact = width < 40;
    let (indent, gap, divider) = if compact {
        (" ", " ", " │ ")
    } else {
        ("    ", "  ", "  │  ")
    };
    let enabled = app.reconnect_enabled(device);
    let actual = device.state();
    let highlighted = app.highlighted_choice(device);
    let mut row = Line::new(indent, Color::Reset);
    for (index, choice) in DeviceChoice::ALL.into_iter().enumerate() {
        if index > 0 {
            let separator = if choice == DeviceChoice::Reconnect {
                divider
            } else {
                gap
            };
            row.add(separator, Color::Grey);
        }
        let label = match choice {
            DeviceChoice::State(DeviceState::Unshared) => "未共享",
            DeviceChoice::State(DeviceState::Shared) if compact => "共享",
            DeviceChoice::State(DeviceState::Attached) if compact => "接入",
            DeviceChoice::State(DeviceState::Shared) => "已共享",
            DeviceChoice::State(DeviceState::Attached) => "已接入",
            DeviceChoice::Reconnect => match (compact, enabled) {
                (true, true) => "重连开",
                (true, false) => "重连关",
                (false, true) => "重连 开",
                (false, false) => "重连 关",
            },
        };
        let inactive = match choice {
            DeviceChoice::State(state) => state != actual,
            DeviceChoice::Reconnect => !enabled,
        };
        let color = if inactive || !choice.available(device) {
            Color::DarkGrey
        } else {
            Color::Reset
        };
        if choice == highlighted {
            row.add("[", Color::Cyan);
        }
        row.add(label, color);
        if choice == highlighted {
            row.add("]", Color::Cyan);
        }
    }
    row
}

fn device_detail(app: &App, device: &Device) -> String {
    if let Some(client) = &device.client_ip_address {
        return format!(" 客户端 {client}");
    }
    if app.reconnect_enabled(device) {
        return if device.bus_id.is_none() {
            " 自动重连已开启 · 等待设备插入".into()
        } else if app.snapshot.wsl_ready.is_err() {
            " 自动重连已开启 · 等待 WSL 2".into()
        } else {
            " 自动重连已开启 · 等待接入".into()
        };
    }
    if device.bus_id.is_none() {
        " 已拔出 · 仍可取消共享".into()
    } else if device.is_forced {
        " 此设备处于强制共享。取消共享后可在 Windows 使用。".into()
    } else if device.persisted_guid.is_none() && device.bus().is_some() {
        " 首次共享需要管理员授权。".into()
    } else {
        String::new()
    }
}

fn footer(width: usize) -> Vec<Line> {
    let navigation = "↑↓ 设备  ←→ 状态  Enter 应用";
    let shortcuts = format!("R 刷新 {QUIT_HINT}");
    if navigation.width() + 2 + shortcuts.width() <= width {
        vec![Line::new(format!("{navigation}  {shortcuts}"), Color::Grey)]
    } else {
        vec![
            Line::new(navigation, Color::Grey),
            Line::new(shortcuts, Color::Grey),
        ]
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
