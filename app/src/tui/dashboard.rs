use super::{MHit, Page};
use super::{ACCENT, BG, COLORS, LINE, MUTED, PALETTE, REC, SEL_BG, TEXT, WARN};
use crate::settings::{Corner, CrosshairKind, NoticeMode, Settings, StorageMode, Theme};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use ratatui::Frame;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const SEMANTIC: [Color; 8] = [BG, LINE, MUTED, SEL_BG, ACCENT, REC, WARN, TEXT];
const CONSOLE_COLORS: [Color; 8] = [
    Color::Black,
    Color::Green,
    Color::Gray,
    Color::DarkGray,
    Color::LightGreen,
    Color::LightRed,
    Color::LightYellow,
    Color::White,
];

const fn rgb(n: u32) -> Color {
    Color::Rgb((n >> 16) as u8, (n >> 8) as u8, n as u8)
}

fn colors(theme: Theme) -> [Color; 8] {
    match theme {
        Theme::Green => SEMANTIC,
        Theme::Blue => [
            rgb(0x051019),
            rgb(0x2a6080),
            rgb(0x7d9bae),
            rgb(0x112f44),
            rgb(0x63d9ff),
            REC,
            WARN,
            rgb(0xd0edf8),
        ],
        Theme::Amber => [
            rgb(0x120b04),
            rgb(0x805522),
            rgb(0xb99b72),
            rgb(0x392512),
            rgb(0xffc267),
            REC,
            WARN,
            rgb(0xf6e0bf),
        ],
        Theme::Mono => [
            rgb(0x101010),
            rgb(0x565656),
            rgb(0x9b9b9b),
            rgb(0x292929),
            rgb(0xe4e4e4),
            rgb(0xffffff),
            rgb(0xbdbdbd),
            rgb(0xf1f1f1),
        ],
    }
}

#[cfg(test)]
pub(super) fn theme_accent(theme: Theme) -> Color {
    colors(theme)[4]
}

pub(super) fn set_console_palette(theme: Theme) -> bool {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::System::Console::{
        GetConsoleScreenBufferInfoEx, GetStdHandle, SetConsoleScreenBufferInfoEx,
        CONSOLE_SCREEN_BUFFER_INFOEX, STD_OUTPUT_HANDLE,
    };
    let mut info = CONSOLE_SCREEN_BUFFER_INFOEX {
        cbSize: std::mem::size_of::<CONSOLE_SCREEN_BUFFER_INFOEX>() as u32,
        ..Default::default()
    };
    let themed = colors(theme);
    unsafe {
        let Ok(out) = GetStdHandle(STD_OUTPUT_HANDLE) else {
            return false;
        };
        if GetConsoleScreenBufferInfoEx(out, &mut info).is_err() {
            return false;
        }
        for (index, (slot, (r, g, b))) in PALETTE.into_iter().enumerate() {
            let (r, g, b) = if index < themed.len() {
                super::rgb3(themed[index])
            } else {
                (r, g, b)
            };
            info.ColorTable[slot] =
                COLORREF(u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16));
        }
        // The setter treats the lower-right corner as exclusive.
        info.srWindow.Right = info.srWindow.Right.saturating_add(1);
        info.srWindow.Bottom = info.srWindow.Bottom.saturating_add(1);
        SetConsoleScreenBufferInfoEx(out, &info).is_ok()
    }
}

pub(super) fn paint(buffer: &mut Buffer, theme: Theme, truecolor: bool, custom_console: bool) {
    let themed = colors(theme);
    let map = |color| {
        let semantic = SEMANTIC.iter().position(|&i| i == color);
        if custom_console && !truecolor {
            if let Some(i) = semantic {
                return CONSOLE_COLORS[i];
            }
            if let Color::Rgb(r, g, b) = color {
                const SWATCH: [Color; 6] = [
                    Color::Cyan,
                    Color::Red,
                    Color::LightCyan,
                    Color::Yellow,
                    Color::LightBlue,
                    Color::Magenta,
                ];
                if let Some(i) = COLORS.iter().position(|c| c.1 == [r, g, b]) {
                    return SWATCH[i];
                }
            }
        }
        let color = semantic.map_or(color, |i| themed[i]);
        if truecolor {
            color
        } else {
            super::to_16(color)
        }
    };
    for cell in &mut buffer.content {
        cell.fg = map(cell.fg);
        cell.bg = map(cell.bg);
    }
}

pub(super) const TABS: [(Page, &str, &str); 6] = [
    (Page::Main, "Главная", "Клипы"),
    (Page::Settings, "Настройки", "Парам."),
    (Page::Voice, "Голос", "Голос"),
    (Page::Crosshair, "Прицел", "Прицел"),
    (Page::Stats, "Статистика", "Стат."),
    (Page::Recovery, "Восстановление", "Возврат"),
];

pub(super) fn tabs(
    f: &mut Frame,
    area: Rect,
    selected: Page,
    recoveries: usize,
    hits: &mut Vec<(Rect, MHit)>,
) {
    let wide = area.width >= 83;
    let mut x = if wide { 10 } else { 3 };
    let brand = if wide { " REWIND" } else { " R" };
    f.render_widget(
        Paragraph::new(Span::styled(brand, Style::new().fg(ACCENT).bold())),
        area,
    );
    for (i, &(page, long, short)) in TABS.iter().enumerate() {
        let row = u16::from(!wide && i >= 3);
        if row >= area.height {
            break;
        }
        if !wide && i == 3 {
            x = 3;
        }
        let text = if !wide && area.width < 32 {
            format!(" {} ", i + 1)
        } else if page == Page::Recovery && recoveries > 0 {
            format!(
                " {} {} {} ",
                i + 1,
                if wide { long } else { short },
                recoveries.min(99)
            )
        } else {
            format!(" {} {} ", i + 1, if wide { long } else { short })
        };
        let w = (text.chars().count() as u16).min(area.width.saturating_sub(x));
        if w == 0 {
            continue;
        }
        let r = Rect::new(area.x + x, area.y + row, w, 1);
        let style = if page == selected {
            Style::new().fg(BG).bg(ACCENT).bold()
        } else {
            Style::new().fg(MUTED)
        };
        f.render_widget(Paragraph::new(Span::styled(text, style)), r);
        hits.push((r, MHit::Tab(page)));
        x += w;
    }
}

pub(super) fn storage_name(v: StorageMode) -> &'static str {
    match v {
        StorageMode::Disk => "Диск",
        StorageMode::Ram => "RAM",
        StorageMode::Hybrid => "Гибрид",
    }
}

pub(super) fn notice_name(v: NoticeMode) -> &'static str {
    match v {
        NoticeMode::All => "Все",
        NoticeMode::Errors => "Только ошибки",
        NoticeMode::Off => "Выключены",
    }
}

pub(super) fn corner_name(v: Corner) -> &'static str {
    match v {
        Corner::TopRight => "Вверху справа",
        Corner::TopLeft => "Вверху слева",
        Corner::BottomRight => "Внизу справа",
        Corner::BottomLeft => "Внизу слева",
    }
}

pub(super) fn theme_name(v: Theme) -> &'static str {
    match v {
        Theme::Green => "Зелёная",
        Theme::Blue => "Голубая",
        Theme::Amber => "Янтарная",
        Theme::Mono => "Монохромная",
    }
}

pub(super) fn fill(f: &mut Frame, area: Rect, ms: u64, goal: u64) {
    if area.is_empty() {
        return;
    }
    let pct = (u128::from(ms) * 100)
        .checked_div(u128::from(goal))
        .unwrap_or(0)
        .min(100);
    let label = format!(
        " {} / {} · {pct}% ",
        crate::util::fmt_clock(ms),
        crate::util::fmt_clock(goal)
    );
    let len = label.chars().count() as u16;
    let bar = area.width.saturating_sub(len);
    let full = (u128::from(bar) * pct / 100) as usize;
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(label, Style::new().fg(TEXT)),
            Span::styled("━".repeat(full), Style::new().fg(ACCENT)),
            Span::styled("─".repeat(usize::from(bar) - full), Style::new().fg(LINE)),
        ])),
        area,
    );
}

pub(super) fn toast(f: &mut Frame, area: Rect, corner: Corner, text: &str, color: Color) {
    if area.height < 3 || area.width < 8 {
        return;
    }
    let w = area.width.min(50);
    let lines = text
        .chars()
        .count()
        .div_ceil(usize::from(w - 2))
        .clamp(1, 4) as u16;
    let h = (lines + 2).min(area.height);
    let x = if matches!(corner, Corner::TopRight | Corner::BottomRight) {
        area.right() - w
    } else {
        area.x
    };
    let y = if matches!(corner, Corner::BottomLeft | Corner::BottomRight) {
        area.bottom() - h
    } else {
        area.y
    };
    let box_area = Rect::new(x, y, w, h);
    f.render_widget(Clear, box_area);
    f.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: true })
            .block(
                Block::bordered()
                    .title(" Уведомление ")
                    .border_style(Style::new().fg(color)),
            )
            .style(Style::new().fg(TEXT).bg(BG)),
        box_area,
    );
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ClipAction {
    Open,
    Reveal,
    Copy,
}

pub(super) struct ClipMenu {
    path: PathBuf,
    pub(super) anchor: (u16, u16),
    pub(super) selected: usize,
}

impl ClipMenu {
    pub(super) const ACTIONS: [(ClipAction, &'static str); 3] = [
        (ClipAction::Open, "Открыть"),
        (ClipAction::Reveal, "Показать в папке"),
        (ClipAction::Copy, "Скопировать путь"),
    ];

    pub(super) fn new(path: PathBuf, anchor: (u16, u16)) -> Self {
        Self {
            path,
            anchor,
            selected: 0,
        }
    }

    pub(super) fn command(&self, action: ClipAction) -> (PathBuf, ClipAction) {
        (self.path.clone(), action)
    }

    pub(super) fn draw(&self, f: &mut Frame) -> Rect {
        let a = f.area();
        let (w, h) = (a.width.min(32), a.height.min(5));
        let (x, y) = (
            self.anchor.0.clamp(a.x, a.right() - w),
            self.anchor.1.clamp(a.y, a.bottom() - h),
        );
        let r = Rect::new(x, y, w, h);
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        let list = Self::ACTIONS
            .iter()
            .enumerate()
            .map(|(i, (_, label))| menu_line(label, i == self.selected))
            .collect::<Vec<_>>();
        f.render_widget(Clear, r);
        f.render_widget(Paragraph::new(list).block(panel(format!(" {name} "))), r);
        r
    }
}

pub(super) fn panel(title: impl Into<Line<'static>>) -> Block<'static> {
    Block::bordered()
        .title(title)
        .border_style(Style::new().fg(LINE))
        .title_style(Style::new().fg(ACCENT).bold())
        .style(Style::new().fg(TEXT).bg(BG))
}

pub(super) fn menu_line(label: &str, selected: bool) -> Line<'_> {
    let (mark, style) = if selected {
        ("▌ ", Style::new().fg(ACCENT).bg(SEL_BG).bold())
    } else {
        ("  ", Style::new().fg(TEXT))
    };
    Line::from(vec![Span::raw(mark), Span::raw(label)]).style(style)
}

pub(super) fn copy_path(path: &Path) -> windows::core::Result<()> {
    use windows::core::w;
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WS_POPUP,
    };
    const CF_UNICODETEXT: u32 = 13;

    // A message-only window provides a real owner, including under ConPTY.
    unsafe {
        let owner = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("Rewind"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            None,
            None,
        )?;
        struct Owner(HWND);
        impl Drop for Owner {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let _owner = Owner(owner);
        OpenClipboard(owner)?;
        struct Clipboard;
        impl Drop for Clipboard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseClipboard();
                }
            }
        }
        let _open = Clipboard;
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        let source: Vec<u16> = absolute.as_os_str().encode_wide().chain([0]).collect();
        let mem = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(source.as_slice()))?;
        let dst = GlobalLock(mem).cast::<u16>();
        if dst.is_null() {
            let err = windows::core::Error::from_win32();
            let _ = GlobalFree(mem);
            return Err(err);
        }
        std::ptr::copy_nonoverlapping(source.as_ptr(), dst, source.len());
        let _ = GlobalUnlock(mem); // zero also means successful final unlock
        let transferred =
            EmptyClipboard().and_then(|()| SetClipboardData(CF_UNICODETEXT, HANDLE(mem.0)));
        if transferred.is_err() {
            let _ = GlobalFree(mem);
        }
        transferred.map(|_| ())
    }
}

pub(super) fn preview(f: &mut Frame, area: Rect, s: &Settings) {
    let block = panel(" Предпросмотр · только здесь ");
    let inside = block.inner(area);
    f.render_widget(block, area);
    if inside.width < 3 || inside.height < 2 {
        return;
    }
    let plot = Rect::new(inside.x, inside.y, inside.width, inside.height - 1);
    let [r, g, b] = s.crosshair_color;
    let color = Color::Rgb(r, g, b);
    let label = format!(
        " {} · {}×{} пкс ",
        s.crosshair_kind.label(),
        s.crosshair_size,
        s.crosshair_thickness
    );
    f.render_widget(
        Paragraph::new(Span::styled(label, Style::new().fg(MUTED))),
        Rect::new(inside.x, plot.bottom(), inside.width, 1),
    );
    // Two-by-four subcells per character keep the preview circular despite
    // the height-to-width ratio of a typical console character.
    let radius = f64::from((plot.height * 2).min(plot.width)).max(1.0) - 0.5;
    let arm = 1.5 + (radius - 1.5).max(0.0) * (f64::from(s.crosshair_size) / 200.0).sqrt();
    let thickness = ((f64::from(s.crosshair_thickness) + 1.0) * radius / 43.0).max(0.75);
    let dot = (thickness * 1.6).max(1.0);
    let bits = [[0, 3], [1, 4], [2, 5], [6, 7]];
    let mid_x = f64::from(plot.width) - 0.5;
    let mid_y = f64::from(plot.height) * 2.0 - 0.5;
    let buffer = f.buffer_mut();
    for y in 0..plot.height {
        for x in 0..plot.width {
            let mut glyph = 0;
            for (dy, cols) in bits.iter().enumerate() {
                for (dx, bit) in cols.iter().enumerate() {
                    let px = f64::from(x) * 2.0 + dx as f64 - mid_x;
                    let py = f64::from(y) * 4.0 + dy as f64 - mid_y;
                    let (ax, ay) = (px.abs(), py.abs());
                    let d = px.hypot(py);
                    let horizontal = ay <= thickness && ax <= arm;
                    let vertical = ax <= thickness && ay <= arm;
                    let on = match s.crosshair_kind {
                        CrosshairKind::Cross => horizontal || vertical,
                        CrosshairKind::Dot => d <= dot,
                        CrosshairKind::Circle => (d - arm).abs() <= thickness,
                        CrosshairKind::T => {
                            ((py + arm * 0.5).abs() <= thickness && ax <= arm)
                                || (py >= -thickness && py <= arm && ax <= thickness)
                        }
                        CrosshairKind::CrossDot => horizontal || vertical || d <= dot,
                    };
                    if on {
                        glyph |= 1 << bit;
                    }
                }
            }
            if glyph != 0 {
                buffer[(plot.x + x, plot.y + y)]
                    .set_char(char::from_u32(0x2800 + glyph).unwrap())
                    .set_fg(color);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn preview_without_overlay_uses_shape_and_color() {
        let render = |s: &Settings| {
            let mut t = Terminal::new(TestBackend::new(38, 13)).unwrap();
            t.draw(|f| preview(f, f.area(), s)).unwrap();
            t.backend()
                .buffer()
                .content
                .iter()
                .filter(|cell| {
                    cell.symbol()
                        .starts_with(|c: char| ('\u{2801}'..='\u{28ff}').contains(&c))
                })
                .map(|cell| (cell.symbol().to_string(), cell.fg))
                .collect::<Vec<_>>()
        };
        let mut s = Settings {
            crosshair_enabled: false,
            crosshair_kind: CrosshairKind::Circle,
            crosshair_color: [12, 144, 212],
            ..Settings::default()
        };
        let circle = render(&s);
        assert!(!circle.is_empty());
        assert!(circle.iter().all(|(_, fg)| *fg == Color::Rgb(12, 144, 212)));
        s.crosshair_thickness = 8;
        s.crosshair_size = 100;
        assert_ne!(render(&s), circle);
        s.crosshair_kind = CrosshairKind::Dot;
        assert_ne!(render(&s), circle);
    }

    #[test]
    fn classic_theme_uses_dedicated_color_slots() {
        let mut b = Buffer::empty(Rect::new(0, 0, 2, 1));
        b[(0, 0)].set_fg(ACCENT).set_bg(BG);
        b[(1, 0)].set_fg(Color::Rgb(0xff, 0xff, 0xff));
        paint(&mut b, Theme::Blue, false, true);
        assert_eq!(
            (b[(0, 0)].fg, b[(0, 0)].bg),
            (Color::LightGreen, Color::Black)
        );
        assert_eq!(b[(1, 0)].fg, Color::LightBlue); // separate white crosshair slot
    }
}
