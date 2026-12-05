use std::io::{self, Write};
use std::time::Duration;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event};
use crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor};
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, Dialog};
use crate::device::{Device, is_guid};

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
    while !app.tick()? {
        let size = terminal::size()?;
        let width = usize::from(size.0.saturating_sub(1));
        let screen = layout(&app, width, usize::from(size.1));
        if screen != previous || size != previous_size {
            draw(&mut output, &screen, width, size != previous_size)?;
            previous = screen;
            previous_size = size;
        }
        if event::poll(Duration::from_millis(80))?
            && let Event::Key(key) = event::read()?
        {
            app.key(key)?;
        }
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
    if width < 28 || height < 10 {
        if height > 1 {
            screen.push(Line::new(" 请放大终端　Q 退出", Color::Yellow));
        }
        return screen;
    }

    if let Some(dialog) = &app.dialog {
        show_dialog(app, dialog, &mut screen, width, height);
        return screen;
    }

    screen[0].add("   Windows → WSL 2", Color::Grey);
    let requested = app.distribution.as_deref().unwrap_or("自动");
    let target = app.target();
    let target_text = match &target {
        Ok(distro) if app.distribution.is_none() => format!(" 自动 · {}", distro.name),
        Ok(distro) => format!(" {} · 运行中", distro.name),
        Err(_) => format!(" {requested} · 等待 WSL 2"),
    };
    screen.push(Line::new(
        target_text,
        if target.is_ok() {
            Color::Green
        } else {
            Color::Yellow
        },
    ));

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
    let keys = footer(app, device, width);
    let mut info = Vec::new();
    if let Some(device) = device {
        let detail = device_detail(app, device, &target);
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
        target.as_ref().err().map(String::as_str).unwrap_or("")
    } else {
        &app.notice
    };
    let tone = if app.error { Color::Red } else { Color::Grey };
    let message_rows = if height >= 15 { 2 } else { 1 };
    info.extend(
        wrap(message, width)
            .into_iter()
            .take(message_rows)
            .map(|part| Line::new(part, tone)),
    );

    let rows_per_device = if narrow { 2 } else { 1 };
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
        let visible = (room / rows_per_device).max(1);
        let start = index.unwrap_or(0).saturating_sub(visible - 1);
        for (index_in_list, item) in app.devices().iter().enumerate().skip(start).take(visible) {
            let selected = index == Some(index_in_list);
            show_device(&mut screen, app, item, selected, narrow, width);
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
    let bus = device.bus().unwrap_or("—");
    let vid = device.vid_pid().unwrap_or_else(|| "—".into());
    let reconnect = if app.reconnect_enabled(device) {
        "自动"
    } else {
        "—"
    };
    let (status, color) = if device.attached() {
        ("● 已接入", Color::Green)
    } else if device.bus_id.is_none() {
        ("已拔出", Color::Grey)
    } else if device.bus().is_none() {
        ("不支持", Color::Yellow)
    } else if device.persisted_guid.is_some() {
        ("◇ 已共享", Color::Yellow)
    } else {
        ("○ 未共享", Color::Grey)
    };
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

fn device_detail(
    app: &App,
    device: &Device,
    target: &Result<&crate::backend::Distro, String>,
) -> String {
    if let Some(client) = &device.client_ip_address {
        return format!(" 客户端 {client}");
    }
    if app.reconnect_enabled(device) {
        return if device.bus_id.is_none() {
            " 自动重连已开启 · 等待设备插入".into()
        } else if let Err(error) = target {
            format!(" 自动重连已开启 · {error}")
        } else {
            " 自动重连已开启 · 等待接入".into()
        };
    }
    if device.bus_id.is_none() {
        " 已拔出 · 仍可取消共享".into()
    } else if device.is_forced {
        " 此设备处于强制共享。取消共享后可在 Windows 使用。".into()
    } else if device.persisted_guid.is_none() && device.bus().is_some() {
        " 首次接入需要管理员授权共享。".into()
    } else {
        String::new()
    }
}

fn footer(app: &App, device: Option<&Device>, width: usize) -> Vec<Line> {
    let idle = !app.changing();
    let attached = device.is_some_and(Device::attached);
    let shared = device
        .and_then(|device| device.persisted_guid.as_deref())
        .is_some_and(is_guid);
    let keys = [
        ("↑↓ 选择", true),
        (
            "A 接入",
            idle && device.and_then(Device::bus).is_some() && !attached,
        ),
        ("D 断开", app.can_detach()),
        ("U 取消共享", idle && shared && !attached),
        ("T 重连", idle && shared),
        ("W 发行版", idle),
        ("R 刷新", true),
        ("Q 退出", true),
    ];
    let mut rows = vec![Line::default()];
    let mut used = 0;
    for (key, active) in keys {
        let width_needed = key.width() + 2;
        if used + width_needed > width {
            rows.push(Line::default());
            used = 0;
        }
        rows.last_mut().unwrap().add(
            format!(" {key} "),
            if active {
                Color::Reset
            } else {
                Color::DarkGrey
            },
        );
        used += width_needed;
    }
    rows
}

fn show_dialog(app: &App, dialog: &Dialog, screen: &mut Vec<Line>, width: usize, height: usize) {
    screen.push(Line::default());
    match dialog {
        Dialog::Confirm { title, body, .. } => {
            screen.extend(
                wrap(title, width)
                    .into_iter()
                    .take(2)
                    .map(|part| Line::new(part, Color::Yellow)),
            );
            screen.push(Line::default());
            let available = height.saturating_sub(screen.len() + 2);
            screen.extend(
                wrap(body, width)
                    .into_iter()
                    .take(available)
                    .map(|part| Line::new(part, Color::Reset)),
            );
            screen.push(Line::default());
            screen.push(Line::new(" Y 继续到 UAC    Esc 返回", Color::Cyan));
        }
        Dialog::Distribution { choices, cursor } => {
            screen.push(Line::new(" WSL 2 执行环境", Color::Cyan));
            let visible = height.saturating_sub(6).max(1);
            let start = cursor.saturating_sub(visible - 1);
            for (index, choice) in choices.iter().enumerate().skip(start).take(visible) {
                let label = if let Some(name) = choice {
                    let running = app.snapshot.wsl.as_ref().is_ok_and(|list| {
                        list.iter()
                            .any(|distro| distro.name == *name && distro.running)
                    });
                    format!("{name} · {}", if running { "运行中" } else { "已停止" })
                } else {
                    "自动 · 优先使用运行中的默认发行版".into()
                };
                let selected = index == *cursor;
                let mut row = Line::new(
                    format!(" {} {label}", if selected { "▸" } else { " " }),
                    Color::Reset,
                );
                row.selected = selected;
                screen.push(row);
            }
            screen.push(Line::default());
            screen.push(Line::new(" ↑↓ 选择    Enter 确定    Esc 返回", Color::Cyan));
        }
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
