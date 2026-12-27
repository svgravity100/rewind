//! Keyboard- and mouse-driven terminal UI for recording, clips and settings.

mod dashboard;
mod stats;

use crate::capture::MonitorInfo;
use crate::controller::{Action, Controller, QUIT};
use crate::recorder::AppEvent;
use crate::settings::{
    Codec, Corner, CrosshairKind, Hotkey, Mods, NoticeMode, Quality, Resolution, Settings,
    StorageMode, Theme, FPS_MAX, FPS_MIN, MINUTES_MAX, MINUTES_MIN,
};
use crate::shell::Failed;
use crate::{audio, avi, mf, tray, util};
use crossbeam_channel::Receiver;
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

// Green theme: near-black green background, light green text, green frames.
const ACCENT: Color = Color::Rgb(0x76, 0xb9, 0x00);
const BG: Color = Color::Rgb(0x07, 0x0c, 0x04);
const TEXT: Color = Color::Rgb(0xc8, 0xe6, 0xa8);
const LINE: Color = Color::Rgb(0x3f, 0x66, 0x00);
const MUTED: Color = Color::Rgb(0x7e, 0x9c, 0x66);
const OK: Color = Color::Rgb(0x76, 0xb9, 0x00);
const REC: Color = Color::Rgb(0xff, 0x4d, 0x5e);
const WARN: Color = Color::Rgb(0xff, 0xb4, 0x3d);
const SEL_BG: Color = Color::Rgb(0x2b, 0x42, 0x00);

/// Whether the console takes 24-bit colours (set at start-up).
pub static TRUECOLOR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

const fn rgb3(c: Color) -> (u8, u8, u8) {
    match c {
        Color::Rgb(r, g, b) => (r, g, b),
        _ => (0, 0, 0),
    }
}

/// Area inside a one-cell border.
fn inner(r: Rect) -> Rect {
    Rect::new(
        r.x.saturating_add(1),
        r.y.saturating_add(1),
        r.width.saturating_sub(2),
        r.height.saturating_sub(2),
    )
}

/// Console colour-table slots repainted to the theme in our own console
/// (slot = Windows console index; the comment is the ratatui colour using it).
pub const PALETTE: [(usize, (u8, u8, u8)); 14] = [
    (0, rgb3(BG)),      // Black
    (2, rgb3(LINE)),    // Green
    (7, rgb3(MUTED)),   // Gray
    (8, rgb3(SEL_BG)),  // DarkGray
    (10, rgb3(ACCENT)), // LightGreen
    (12, rgb3(REC)),    // LightRed
    (14, rgb3(WARN)),   // LightYellow
    (15, rgb3(TEXT)),   // White
    // The crosshair colours, so the colour swatch shows the real colour.
    (3, rgb(COLORS[0].1)),  // Cyan: green
    (4, rgb(COLORS[1].1)),  // Red: red
    (11, rgb(COLORS[2].1)), // LightCyan: light blue
    (6, rgb(COLORS[3].1)),  // Yellow: yellow
    (9, rgb(COLORS[4].1)),  // LightBlue: white
    (5, rgb(COLORS[5].1)),  // Magenta: pink
];

const fn rgb(c: [u8; 3]) -> (u8, u8, u8) {
    (c[0], c[1], c[2])
}

/// Nearest standard console colour (Windows "Campbell" palette).
fn to_16(c: Color) -> Color {
    let Color::Rgb(r, g, b) = c else { return c };
    const PAL: [(Color, (i32, i32, i32)); 16] = [
        (Color::Black, (12, 12, 12)),
        (Color::Red, (197, 15, 31)),
        (Color::Green, (19, 161, 14)),
        (Color::Yellow, (193, 156, 0)),
        (Color::Blue, (0, 55, 218)),
        (Color::Magenta, (136, 23, 152)),
        (Color::Cyan, (58, 150, 221)),
        (Color::Gray, (204, 204, 204)),
        (Color::DarkGray, (118, 118, 118)),
        (Color::LightRed, (231, 72, 86)),
        (Color::LightGreen, (22, 198, 12)),
        (Color::LightYellow, (249, 241, 165)),
        (Color::LightBlue, (59, 120, 255)),
        (Color::LightMagenta, (180, 0, 158)),
        (Color::LightCyan, (97, 214, 214)),
        (Color::White, (242, 242, 242)),
    ];
    let (r, g, b) = (r as i32, g as i32, b as i32);
    PAL.iter().min_by_key(|(_, (pr, pg, pb))| (r - pr).pow(2) + (g - pg).pow(2) + (b - pb).pow(2)).map_or(c, |p| p.0)
}

const COLORS: [(&str, [u8; 3]); 6] = [
    ("Зелёный", [0x54, 0xE8, 0x7A]),
    ("Красный", [0xFF, 0x3B, 0x3B]),
    ("Голубой", [0x3B, 0xD5, 0xFF]),
    ("Жёлтый", [0xFF, 0xE0, 0x3B]),
    ("Белый", [0xFF, 0xFF, 0xFF]),
    ("Розовый", [0xFF, 0x4D, 0xD2]),
];

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Main,
    Settings,
    Voice,
    Crosshair,
    Stats,
    Recovery,
}

/// One editable row on the settings / crosshair pages.
#[derive(Clone, Copy, PartialEq)]
enum F {
    Replay,
    Length,
    Monitor,
    Fps,
    Resolution,
    Quality,
    Game,
    Chat,
    ChatApp(usize),
    Mic,
    Folder,
    HkSave,
    HkToggle,
    XEnabled,
    XKind,
    XSize,
    XThick,
    XColor,
    HkCross,
    Autostart,
    CheckUpdates,
    Update,
    VideoCodec,
    BufferDir,
    Storage,
    Ram,
    Theme,
    Notices,
    NoticeCorner,
    NoticeMs,
    /// A group heading inside a list (not selectable).
    Group(&'static str),
}

struct Clip {
    path: PathBuf,
    name: String,
    bytes: u64,
    secs: Option<f64>,
}

struct Toast {
    text: String,
    color: Color,
    at: Instant,
    recording_event: bool,
}

type RecoveryTask = (
    bool,
    Receiver<Result<(), String>>,
    std::thread::JoinHandle<()>,
);

#[derive(Default)]
struct RecoveryPage {
    items: Vec<(String, String)>,
    list: ListState,
    confirm: Option<(String, String)>,
    submit: Option<RecoveryTask>,
    modal: Rect,
}

pub struct Tui {
    ctrl: Arc<Controller>,
    events: Receiver<AppEvent>,
    failed: Failed,
    console: isize,
    page: Page,
    sel: [usize; 6],
    clips: Vec<Clip>,
    clips_dir: PathBuf,
    clip_state: ListState,
    /// Clip lengths already read: path → (size, modified, seconds).
    durations: std::collections::HashMap<PathBuf, (u64, std::time::SystemTime, Option<f64>)>,
    /// When the clip folder was last read (it is re-read every few seconds).
    last_scan: Instant,
    toast: Option<Toast>,
    last_error: Option<String>,
    console_theme: Option<Theme>,
    stats: stats::Stats,
    recovery: RecoveryPage,
    menu: Option<dashboard::ClipMenu>,
    menu_area: Rect,
    /// Digits typed on the FPS or buffer-length row, applied with Enter.
    num_input: Option<(F, String)>,
    /// Clickable places from the last frame (tabs, status lines).
    hits: Vec<(Rect, MHit)>,
    /// The list on screen: inner area, first visible row, and for setting
    /// rows the plain text of each row's value (to find ‹ › under the mouse).
    list_area: Rect,
    list_offset: usize,
    row_values: Vec<String>,
    label_w: u16,
    /// For double-click on a clip.
    last_click: Option<(Instant, PathBuf)>,
}

/// Mouse targets outside the lists.
#[derive(Clone, Copy)]
enum MHit {
    Tab(Page),
    ToggleBuffer,
    ToggleCross,
    Save,
    StatsPause,
    StatsReset,
    Recover,
    Discard,
    RecoveryRefresh,
}

/// Width of the selection marker and of the label column in setting rows.
const MARK_W: u16 = 2;
const LABEL_W: u16 = 26;

#[cfg(test)]
pub(crate) fn probe_escape(hwnd: isize) {
    let (tx, rx) = crossbeam_channel::unbounded();
    let settings = Settings {
        output_dir: std::env::temp_dir().join(format!("rewind-esc-{}", std::process::id())),
        replay_enabled: false,
        ..Settings::default()
    };
    let ctrl = Arc::new(Controller::new(settings, tx));
    let mut tui = Tui::new(ctrl, rx, Arc::default(), hwnd);
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    tui.menu = Some(dashboard::ClipMenu::new(PathBuf::new(), (0, 0)));
    tui.key(esc);
    assert!(tui.menu.is_none() && tray::is_visible(hwnd));
    tui.key(esc);
}

impl Tui {
    pub fn new(
        ctrl: Arc<Controller>,
        events: Receiver<AppEvent>,
        failed: Failed,
        console: isize,
    ) -> Self {
        let mut t = Self {
            ctrl,
            events,
            failed,
            console,
            page: Page::Main,
            sel: [0; 6],
            clips: Vec::new(),
            clips_dir: PathBuf::new(),
            clip_state: ListState::default(),
            durations: std::collections::HashMap::new(),
            last_scan: Instant::now(),
            toast: None,
            last_error: None,
            console_theme: None,
            stats: stats::Stats::default(),
            recovery: RecoveryPage::default(),
            menu: None,
            menu_area: Rect::default(),
            num_input: None,
            hits: Vec::new(),
            list_area: Rect::default(),
            list_offset: 0,
            row_values: Vec::new(),
            label_w: LABEL_W,
            last_click: None,
        };
        t.scan_clips();
        t
    }

    pub fn run(mut self) -> std::io::Result<()> {
        // The theme is the interface (selection, tabs, states), so colours stay
        // on even when NO_COLOR is set in the environment.
        crossterm::style::force_color_output(true);
        let mut term = ratatui::init();
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture);
        let res = (|| -> std::io::Result<()> {
            let mut was_hidden = false;
            self.refresh_recovery();
            while !QUIT.load(Ordering::Relaxed) {
                self.handle_app_events();
                self.poll_recovery();
                // Hidden in the tray: nothing to draw. Back on screen: repaint it all.
                let hidden = self.console != 0 && !tray::is_visible(self.console);
                if hidden || self.page != Page::Stats {
                    self.stats.idle();
                } else {
                    let ctrl = &self.ctrl;
                    self.stats.tick(Instant::now(), || {
                        let shared = ctrl
                            .pipeline
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map(|p| p.shared.clone());
                        (shared, ctrl.pending_saves())
                    });
                }
                if !hidden {
                    if was_hidden {
                        term.clear()?;
                    }
                    // Files deleted, renamed or added outside the program show
                    // up within a couple of seconds (and right after the window
                    // comes back from the tray).
                    if was_hidden || self.last_scan.elapsed() >= Duration::from_secs(2) {
                        self.scan_clips();
                    }
                    if self.console != 0 && !TRUECOLOR.load(Ordering::Relaxed) {
                        let theme = self.ctrl.settings.lock().unwrap().theme;
                        if self.console_theme != Some(theme)
                            && dashboard::set_console_palette(theme)
                        {
                            self.console_theme = Some(theme);
                        }
                    }
                    term.draw(|f| self.draw(f))?;
                }
                was_hidden = hidden;
                if event::poll(Duration::from_millis(if hidden { 500 } else { 250 }))? {
                    match event::read()? {
                        Event::Key(k) if k.kind == KeyEventKind::Press => self.key(k),
                        Event::Mouse(m) => self.mouse(m),
                        // Repaint everything; diffs alone can leave stale cells.
                        Event::Resize(..) => term.clear()?,
                        _ => {}
                    }
                }
            }
            Ok(())
        })();
        if let Some((_, _, worker)) = self.recovery.submit.take() {
            let _ = worker.join();
        }
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
        ratatui::restore();
        res
    }

    /// Draw every page into a text buffer (for checking the layout without a console).
    pub fn snapshot(mut self, w: u16, h: u16) -> String {
        use ratatui::backend::TestBackend;
        let mut out = String::new();
        for &(page, _, _) in &dashboard::TABS {
            self.page = page;
            let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| self.draw(f)).unwrap();
            let buf = term.backend().buffer().clone();
            for y in 0..h {
                let mut line = String::new();
                for x in 0..w {
                    line.push_str(buf[(x, y)].symbol());
                }
                out.push_str(line.trim_end());
                out.push('\n');
            }
            out.push_str(&"=".repeat(w as usize));
            out.push('\n');
        }
        out
    }

    fn settings(&self) -> Settings {
        self.ctrl.settings.lock().unwrap().clone()
    }

    /// Disk space the running buffer takes now.
    fn buffer_used(&self) -> u64 {
        self.ctrl.pipeline.lock().unwrap().as_ref().map_or(0, |p| p.shared.disk_bytes.load(Ordering::Relaxed))
    }

    fn running(&self) -> bool {
        self.ctrl.pipeline.lock().unwrap().is_some()
    }

    fn say(&mut self, text: impl Into<String>, color: Color) {
        let text = text.into();
        if color == REC {
            self.last_error = Some(text.clone());
        }
        self.toast = Some(Toast {
            text,
            color,
            at: Instant::now(),
            recording_event: false,
        });
    }

    fn handle_app_events(&mut self) {
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                AppEvent::Saved {
                    path,
                    secs,
                    bytes,
                    what,
                    truncated,
                } => {
                    let mut text = if what == "Запись" {
                        "Запись сохранена".to_string()
                    } else {
                        format!("{what} сохранён")
                    };
                    if what != "Снимок" {
                        text.push_str(&format!(" · {}", util::fmt_clock((secs * 1000.0) as u64)));
                    }
                    text.push_str(&format!(" · {}", util::fmt_bytes(bytes)));
                    if truncated {
                        text.push_str(" (обрезан: файл больше 4 ГБ)");
                    }
                    // Notice in the corner of the screen, seen over the game.
                    let title = if what == "Запись" { "Запись сохранена".to_string() } else { format!("{what} сохранён") };
                    let mut detail = Vec::new();
                    if what != "Снимок" {
                        detail.push(util::fmt_clock((secs * 1000.0) as u64));
                    }
                    detail.push(util::fmt_bytes(bytes));
                    if let Some(dir) = path.parent().and_then(|d| d.file_name()) {
                        detail.push(dir.to_string_lossy().into_owned());
                    }
                    crate::notify::post(title, detail.join(" · "), true);
                    self.say(text, OK);
                    if let Some(t) = &mut self.toast {
                        t.recording_event = true;
                    }
                    self.scan_clips();
                    if self.page == Page::Recovery {
                        self.refresh_recovery();
                    }
                }
                AppEvent::Error(e) => {
                    if e.starts_with("Не удалось сохранить") {
                        crate::notify::post(
                            "Не удалось сохранить",
                            e.trim_start_matches("Не удалось сохранить")
                                .trim_start_matches(':')
                                .trim(),
                            false,
                        );
                    } else {
                        crate::error_log::record("запись", &e);
                    }
                    self.say(e, REC)
                }
            }
        }
        let note = self.ctrl.restart_note.lock().unwrap().take();
        if let Some(n) = note {
            self.say(n, ACCENT);
        }
        let dir = self.settings().output_dir;
        if dir != self.clips_dir {
            self.scan_clips();
        }
    }

    fn scan_clips(&mut self) {
        self.last_scan = Instant::now();
        let dir = self.settings().output_dir;
        // Names, sizes and dates first (cheap); lengths only for the newest.
        let mut v: Vec<(std::time::SystemTime, PathBuf, u64)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                if unpublished(&p) {
                    continue;
                }
                let ext = p
                    .extension()
                    .and_then(|x| x.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if ext != "avi" && ext != "mp4" && ext != "png" {
                    continue;
                }
                let Ok(md) = e.metadata() else { continue };
                v.push((md.modified().unwrap_or(std::time::UNIX_EPOCH), p, md.len()));
            }
        }
        v.sort_by(|a, b| b.0.cmp(&a.0));
        v.truncate(60);
        let mut clips = Vec::with_capacity(v.len());
        let mut known = std::collections::HashMap::new();
        for (modified, p, bytes) in v {
            // A file's length is read once (opening each clip is the slow part).
            let secs = match self.durations.get(&p) {
                Some(&(b, m, s)) if b == bytes && m == modified => s,
                _ => match p
                    .extension()
                    .and_then(|x| x.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "avi" => avi::avi_duration(&p),
                    "mp4" => mf::mp4_duration(&p),
                    _ => None,
                },
            };
            known.insert(p.clone(), (bytes, modified, secs));
            clips.push(Clip {
                name: p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                bytes,
                secs,
                path: p,
            });
        }
        // Forget files that are gone.
        let previous = self
            .clip_state
            .selected()
            .and_then(|i| self.clips.get(i))
            .map(|c| c.path.clone());
        self.durations = known;
        self.clips = clips;
        self.clips_dir = dir;
        let n = self.clips.len();
        if let Some(i) = previous
            .as_ref()
            .and_then(|path| self.clips.iter().position(|c| c.path == *path))
        {
            self.clip_state.select(Some(i));
        } else {
            match self.clip_state.selected() {
                _ if n == 0 => self.clip_state.select(None),
                Some(i) if i >= n => self.clip_state.select(Some(n - 1)),
                None => self.clip_state.select(Some(0)),
                _ => {}
            }
        }
    }

    fn select_page(&mut self, page: Page) {
        if self.page != page {
            self.page = page;
            self.num_input = None;
            self.last_click = None;
            self.stats.idle();
            if page == Page::Recovery {
                self.refresh_recovery();
            }
        }
    }

    fn refresh_recovery(&mut self) {
        let current = self
            .recovery
            .list
            .selected()
            .and_then(|i| self.recovery.items.get(i))
            .map(|(id, _)| id.clone());
        self.recovery.items = self.ctrl.recovery_items();
        let n = self.recovery.items.len();
        let next = if n == 0 {
            None
        } else {
            Some(
                current
                    .as_ref()
                    .and_then(|id| self.recovery.items.iter().position(|r| r.0 == *id))
                    .unwrap_or_else(|| self.recovery.list.selected().unwrap_or(0).min(n - 1)),
            )
        };
        self.recovery.list.select(next);
    }

    fn recovery_action(&mut self, discard: bool) {
        if self.recovery.submit.is_some() {
            return;
        }
        if let Some(item) = self
            .recovery
            .list
            .selected()
            .and_then(|i| self.recovery.items.get(i))
            .cloned()
        {
            if discard {
                self.recovery.confirm = Some(item);
            } else {
                self.submit_recovery(item.0, false);
            }
        }
    }

    fn submit_recovery(&mut self, id: String, discard: bool) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let ctrl = self.ctrl.clone();
        let worker = std::thread::Builder::new()
            .name("rewind-recovery-ui".into())
            .spawn(move || {
                let result = if discard {
                    ctrl.discard_recovery(&id)
                } else {
                    ctrl.recover(&id)
                };
                let _ = tx.send(result);
            });
        match worker {
            Ok(worker) => self.recovery.submit = Some((discard, rx, worker)),
            Err(e) => self.say(format!("Не удалось начать восстановление: {e}"), REC),
        }
    }

    fn poll_recovery(&mut self) {
        let Some((_, rx, _)) = &self.recovery.submit else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(r) => r,
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => Err("Действие прервано".into()),
        };
        let (discard, _, _) = self.recovery.submit.take().unwrap();
        self.refresh_recovery();
        match result {
            Ok(()) => {
                self.say(
                    if discard {
                        "Фрагмент удалён"
                    } else {
                        "Запрос на восстановление принят"
                    },
                    OK,
                );
                self.scan_clips();
            }
            Err(e) => {
                crate::error_log::record("восстановление", &e);
                self.say(e, REC);
            }
        }
    }

    // ------------------------------------------------------------------ keys

    fn key(&mut self, k: KeyEvent) {
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            QUIT.store(true, Ordering::SeqCst);
            return;
        }
        if self.recovery.confirm.is_some() {
            match k.code {
                KeyCode::Esc => self.recovery.confirm = None,
                KeyCode::Delete => {
                    if let Some((id, _)) = self.recovery.confirm.take() {
                        self.submit_recovery(id, true);
                    }
                }
                _ => {}
            }
            return;
        }
        if let Some(menu) = &mut self.menu {
            match k.code {
                KeyCode::Esc => self.menu = None,
                KeyCode::Up => menu.selected = menu.selected.saturating_sub(1),
                KeyCode::Down => {
                    menu.selected = (menu.selected + 1).min(dashboard::ClipMenu::ACTIONS.len() - 1)
                }
                KeyCode::Enter => {
                    let action = dashboard::ClipMenu::ACTIONS[menu.selected].0;
                    self.run_clip_action(action);
                }
                _ => {}
            }
            return;
        }
        // Typing a number on the FPS or buffer-length row.
        if let Some((field, buf)) = self.num_input.as_mut() {
            match k.code {
                KeyCode::Char(c) if c.is_ascii_digit() && buf.len() < 3 => buf.push(c),
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Enter => {
                    let (field, typed) = (*field, buf.parse::<u32>());
                    if let Ok(v) = typed {
                        let mut s = self.settings();
                        if field == F::Length {
                            s.buffer_minutes = v.clamp(MINUTES_MIN, MINUTES_MAX);
                        } else {
                            s.fps = v.clamp(FPS_MIN, FPS_MAX);
                        }
                        self.ctrl.apply(s);
                    }
                    self.num_input = None;
                }
                KeyCode::Esc => self.num_input = None,
                _ => {}
            }
            return;
        }
        match k.code {
            KeyCode::Char(c @ '1'..='6') => {
                self.select_page(dashboard::TABS[c as usize - '1' as usize].0)
            }
            KeyCode::Tab | KeyCode::BackTab => self.select_page(
                dashboard::TABS[cycle(
                    self.page_idx(),
                    dashboard::TABS.len(),
                    if k.code == KeyCode::BackTab { -1 } else { 1 },
                )]
                .0,
            ),
            KeyCode::Char('q') | KeyCode::Char('й') => QUIT.store(true, Ordering::SeqCst),
            KeyCode::Char('u') | KeyCode::Char('г') => {
                if matches!(crate::update::state(), crate::update::State::Available(_)) {
                    crate::update::install();
                }
            }
            KeyCode::Esc => {
                if self.console != 0 {
                    tray::hide(self.console);
                }
            }
            _ => match self.page {
                Page::Main => self.key_main(k),
                Page::Stats => match k.code {
                    KeyCode::Up | KeyCode::Left => self.stats.step(-1),
                    KeyCode::Down | KeyCode::Right => self.stats.step(1),
                    KeyCode::Home => self.stats.select(0),
                    KeyCode::End => self.stats.select(usize::MAX),
                    KeyCode::Char(' ') => self.stats.toggle_pause(),
                    KeyCode::Char('r' | 'к') => self.stats.reset(),
                    _ => {}
                },
                Page::Recovery => match k.code {
                    KeyCode::Up => self.scroll(-1),
                    KeyCode::Down => self.scroll(1),
                    KeyCode::Home if !self.recovery.items.is_empty() => {
                        self.recovery.list.select(Some(0))
                    }
                    KeyCode::End if !self.recovery.items.is_empty() => self
                        .recovery
                        .list
                        .select(Some(self.recovery.items.len() - 1)),
                    KeyCode::Enter => self.recovery_action(false),
                    KeyCode::Delete => self.recovery_action(true),
                    KeyCode::Char('r' | 'к') => self.refresh_recovery(),
                    _ => {}
                },
                _ => self.key_fields(k, shift),
            },
        }
    }

    fn key_main(&mut self, k: KeyEvent) {
        if matches!(k.code, KeyCode::Char('o' | 'щ')) {
            let dir = self.settings().output_dir;
            match std::fs::create_dir_all(&dir) {
                Ok(()) => util::open_path(&dir),
                Err(e) => self.say(format!("Не удалось открыть папку: {e}"), REC),
            }
            return;
        }
        let n = self.clips.len();
        if n == 0 {
            return;
        }
        let i = self.clip_state.selected().unwrap_or(0);
        match k.code {
            KeyCode::Up => self.clip_state.select(Some(i.saturating_sub(1))),
            KeyCode::Down => self.clip_state.select(Some((i + 1).min(n - 1))),
            KeyCode::Home => self.clip_state.select(Some(0)),
            KeyCode::End => self.clip_state.select(Some(n - 1)),
            KeyCode::Enter => util::open_path(&self.clips[i].path),
            KeyCode::Char('f') | KeyCode::Char('а') => util::reveal(&self.clips[i].path),
            KeyCode::Menu | KeyCode::F(12) | KeyCode::F(10)
                if k.code != KeyCode::F(10) || k.modifiers.contains(KeyModifiers::SHIFT) =>
            {
                let offset = i
                    .saturating_sub(self.list_offset)
                    .min(self.list_area.height.saturating_sub(1) as usize)
                    as u16;
                self.open_clip_menu(i, (self.list_area.x + 2, self.list_area.y + offset));
            }
            _ => {}
        }
    }

    fn open_clip_menu(&mut self, i: usize, anchor: (u16, u16)) {
        if let Some(clip) = self.clips.get(i) {
            self.clip_state.select(Some(i));
            self.last_click = None;
            self.menu = Some(dashboard::ClipMenu::new(clip.path.clone(), anchor));
        }
    }

    fn run_clip_action(&mut self, action: dashboard::ClipAction) {
        let Some(menu) = self.menu.take() else { return };
        let (path, action) = menu.command(action);
        use dashboard::ClipAction::*;
        if action != Copy && !path.is_file() {
            self.say("Файл больше не доступен", REC);
            return;
        }
        match action {
            Open => util::open_path(&path),
            Reveal => util::reveal(&path),
            Copy => match dashboard::copy_path(&path) {
                Ok(()) => self.say("Путь скопирован", OK),
                Err(e) => self.say(format!("Не удалось скопировать путь: {e}"), REC),
            },
        }
    }

    fn page_idx(&self) -> usize {
        self.page as usize
    }

    fn key_fields(&mut self, k: KeyEvent, shift: bool) {
        let fields = fields(self.page);
        let pi = self.page_idx();
        let i = self.sel[pi].min(fields.len().saturating_sub(1));
        let f = fields[i];
        match k.code {
            KeyCode::Up => self.sel[pi] = step(&fields, i, -1),
            KeyCode::Down => self.sel[pi] = step(&fields, i, 1),
            KeyCode::Left | KeyCode::Right => {
                let dir = if k.code == KeyCode::Left { -1 } else { 1 };
                self.change(f, dir, shift);
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.activate(f),
            KeyCode::Home => {
                self.sel[pi] = fields
                    .iter()
                    .position(|f| !matches!(f, F::Group(_)))
                    .unwrap_or(0)
            }
            KeyCode::End => self.sel[pi] = fields.len() - 1,
            KeyCode::Char(c) if c.is_ascii_digit() && matches!(f, F::Fps | F::Length) => {
                self.num_input = Some((f, c.to_string()))
            }
            _ => {}
        }
    }

    /// ←/→ on a row.
    fn change(&mut self, f: F, dir: i32, big: bool) {
        let mut s = self.settings();
        let step = if big { 10 } else { 1 };
        match f {
            F::Length => {
                let step = if big { 5 } else { 1 };
                s.buffer_minutes = (s.buffer_minutes as i32 + dir * step)
                    .clamp(MINUTES_MIN as i32, MINUTES_MAX as i32)
                    as u32;
            }
            F::Monitor => {
                let n = self.ctrl.monitors.len().max(1);
                s.monitor = cycle(s.monitor.min(n - 1), n, dir);
            }
            F::Fps => {
                s.fps = (s.fps as i32 + dir * step).clamp(FPS_MIN as i32, FPS_MAX as i32) as u32
            }
            F::Resolution => {
                let i = Resolution::ALL
                    .iter()
                    .position(|&r| r == s.resolution)
                    .unwrap_or(0);
                s.resolution = Resolution::ALL[cycle(i, Resolution::ALL.len(), dir)];
            }
            F::VideoCodec => {
                let i = Codec::ALL.iter().position(|&c| c == s.codec).unwrap_or(0);
                s.codec = Codec::ALL[cycle(i, Codec::ALL.len(), dir)];
            }
            F::Storage => {
                s.storage = choose(
                    s.storage,
                    [StorageMode::Disk, StorageMode::Ram, StorageMode::Hybrid],
                    dir,
                )
            }
            F::Ram => s.ram_mib = choose(s.ram_mib, [512, 1024, 2048, 4096, 8192], dir),
            F::Theme => {
                s.theme = choose(
                    s.theme,
                    [Theme::Green, Theme::Blue, Theme::Amber, Theme::Mono],
                    dir,
                )
            }
            F::Notices => {
                s.notices = choose(
                    s.notices,
                    [NoticeMode::All, NoticeMode::Errors, NoticeMode::Off],
                    dir,
                )
            }
            F::NoticeCorner => {
                s.notice_corner = choose(
                    s.notice_corner,
                    [
                        Corner::TopRight,
                        Corner::TopLeft,
                        Corner::BottomLeft,
                        Corner::BottomRight,
                    ],
                    dir,
                )
            }
            F::NoticeMs => {
                s.notice_ms = (s.notice_ms as i32 + dir * if big { 1000 } else { 500 })
                    .clamp(1000, 10000) as u32
            }
            F::BufferDir => {
                // The Windows temp folder, then every other internal disk.
                let system = util::drive_of(&std::env::temp_dir());
                let mut opts: Vec<Option<PathBuf>> = vec![None];
                opts.extend(
                    util::fixed_drives()
                        .into_iter()
                        .filter(|d| util::drive_of(d) != system)
                        .map(Some),
                );
                let i = opts.iter().position(|o| *o == s.buffer_dir);
                s.buffer_dir = match i {
                    Some(i) => opts[cycle(i, opts.len(), dir)].clone(),
                    None => opts[0].clone(),
                };
            }
            F::Quality => {
                let i = Quality::ALL.iter().position(|&q| q == s.quality).unwrap_or(0);
                s.quality = Quality::ALL[cycle(i, Quality::ALL.len(), dir)];
            }
            F::XKind => {
                let i = CrosshairKind::ALL.iter().position(|&q| q == s.crosshair_kind).unwrap_or(0);
                s.crosshair_kind = CrosshairKind::ALL[cycle(i, CrosshairKind::ALL.len(), dir)];
            }
            F::XSize => s.crosshair_size = (s.crosshair_size as i32 + dir * step).clamp(4, 200) as u32,
            F::XThick => s.crosshair_thickness = (s.crosshair_thickness as i32 + dir).clamp(1, 10) as u32,
            F::XColor => {
                let i = COLORS.iter().position(|c| c.1 == s.crosshair_color);
                let next = match i {
                    Some(i) => cycle(i, COLORS.len(), dir),
                    None => 0,
                };
                s.crosshair_color = COLORS[next].1;
            }
            F::HkSave => s.hk_save.key = fkey(s.hk_save.key, dir),
            F::HkToggle => s.hk_toggle.key = fkey(s.hk_toggle.key, dir),
            F::HkCross => s.hk_crosshair.key = fkey(s.hk_crosshair.key, dir),
            // Switches flip with arrows too.
            _ => return self.activate(f),
        }
        self.ctrl.apply(s);
    }

    /// Enter / Space on a row.
    fn activate(&mut self, f: F) {
        let mut s = self.settings();
        match f {
            F::Replay => {
                self.ctrl.run(Action::ToggleReplay);
                return;
            }
            F::Game => s.system_audio = !s.system_audio,
            F::Chat => s.chat_track = !s.chat_track,
            F::ChatApp(i) => {
                let name = audio::CHAT_APPS[i].0;
                if s.chat_apps.iter().any(|a| a == name) {
                    s.chat_apps.retain(|a| a != name);
                } else {
                    s.chat_apps.push(name.to_string());
                }
            }
            F::Mic => s.microphone = !s.microphone,
            F::CheckUpdates => s.check_updates = !s.check_updates,
            F::Update => {
                match crate::update::state() {
                    crate::update::State::Available(_) => crate::update::install(),
                    crate::update::State::Downloading(_) | crate::update::State::Installing | crate::update::State::Checking => {}
                    _ => crate::update::check_now(false),
                }
                return;
            }
            F::Autostart => {
                let on = !crate::autostart::enabled();
                match crate::autostart::set(on) {
                    Ok(()) => self.say(if on { "Автозапуск включён: Rewind будет стартовать с Windows в трее" } else { "Автозапуск выключен" }, OK),
                    Err(e) => self.say(e, REC),
                }
                return;
            }
            F::XEnabled => s.crosshair_enabled = !s.crosshair_enabled,
            F::BufferDir => {
                let start = util::buffer_root(&s.buffer_dir).parent().map(|p| p.to_path_buf()).unwrap_or_default();
                let picked = std::thread::spawn(move || rfd::FileDialog::new().set_directory(&start).pick_folder())
                    .join()
                    .ok()
                    .flatten();
                match picked {
                    Some(d) => s.buffer_dir = Some(d),
                    None => return,
                }
            }
            F::Folder => {
                // The folder dialog wants its own (STA) thread.
                let start = s.output_dir.clone();
                let picked = std::thread::spawn(move || rfd::FileDialog::new().set_directory(&start).pick_folder())
                    .join()
                    .ok()
                    .flatten();
                match picked {
                    Some(d) => s.output_dir = d,
                    None => return,
                }
            }
            F::HkSave => s.hk_save.mods = next_mods(s.hk_save.mods),
            F::HkToggle => s.hk_toggle.mods = next_mods(s.hk_toggle.mods),
            F::HkCross => s.hk_crosshair.mods = next_mods(s.hk_crosshair.mods),
            F::Fps | F::Length => {
                self.num_input = Some((f, String::new()));
                return;
            }
            _ => return self.change(f, 1, false),
        }
        self.ctrl.apply(s);
    }

    // ------------------------------------------------------------------ draw

    fn draw(&mut self, f: &mut Frame) {
        let s = self.settings();
        let [head, meta, body, error, foot] = Layout::vertical([
            Constraint::Length(if f.area().width >= 83 { 1 } else { 2 }),
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(u16::from(self.last_error.is_some())),
            Constraint::Length(1),
        ])
        .areas(f.area());
        // Paint the whole screen in the theme first; widgets draw over it.
        f.render_widget(Block::new().style(Style::new().bg(BG).fg(TEXT)), f.area());
        self.hits.clear();
        self.list_area = Rect::default();
        let running = self.running();
        dashboard::tabs(
            f,
            head,
            self.page,
            self.recovery.items.len(),
            &mut self.hits,
        );
        let count = self.ctrl.pending_saves();
        let status = if count > 0 {
            format!("  Сохранение · заявок: {count}")
        } else {
            "  ПОВТОР ЭКРАНА".into()
        };
        f.render_widget(
            Paragraph::new(Span::styled(
                status,
                Style::new().fg(if count > 0 { ACCENT } else { LINE }),
            )),
            meta,
        );
        let badge = match crate::update::state() {
            crate::update::State::Available(r) => {
                Some(format!("↑ есть Rewind {} — нажмите U ", r.version))
            }
            crate::update::State::Downloading(p) => Some(format!("↑ обновление… {p}% ")),
            crate::update::State::Installing => Some("↑ устанавливаю обновление… ".to_string()),
            _ => None,
        };
        if let Some(b) = badge.filter(|_| meta.width >= 63) {
            let w = (b.chars().count() as u16).min(meta.width);
            f.render_widget(
                Paragraph::new(Span::styled(b, Style::new().fg(BG).bg(ACCENT).bold())),
                Rect::new(meta.right() - w, meta.y, w, meta.height),
            );
        }

        match self.page {
            Page::Main => self.draw_main(f, body, &s, running, count),
            Page::Stats => {
                let (list, pause, reset) = self.stats.draw(f, body);
                self.list_area = list;
                self.list_offset = self.stats.list.offset();
                self.hits
                    .extend([(pause, MHit::StatsPause), (reset, MHit::StatsReset)]);
            }
            Page::Recovery => self.draw_recovery(f, body),
            _ => self.draw_fields(f, body, &s),
        }

        if let Some(e) = &self.last_error {
            f.render_widget(
                Paragraph::new(Span::styled(format!(" Ошибка: {e}"), Style::new().fg(REC))),
                error,
            );
        }
        if let Some(t) = self.toast.as_ref().filter(|t| {
            t.at.elapsed() < Duration::from_millis(u64::from(s.notice_ms.clamp(1000, 10000)))
        }) {
            // External notices are owned by the shell. These short messages
            // provide feedback for actions taken in this terminal.
            if !t.recording_event || s.notices == NoticeMode::All {
                dashboard::toast(f, body, s.notice_corner, &t.text, t.color);
            }
        }

        let keys = match self.page {
            Page::Main if foot.width >= 75 => {
                "Enter / 2×клик — открыть · F12 / ПКМ — меню · Esc — в трей · Q — выход"
            }
            Page::Main => "Enter: открыть · F12/ПКМ: меню",
            Page::Stats => "↑↓: график · Пробел: пауза · R: сброс",
            Page::Recovery => "Enter: вернуть · Del: удалить · R: обновить",
            _ if self.num_input.is_some() => "впишите число · Enter — применить · Esc — отмена",
            _ => "↑↓: выбор · ←→ / Enter: изменить",
        };
        f.render_widget(
            Paragraph::new(Span::styled(format!(" {keys}"), Style::new().fg(MUTED))),
            foot,
        );
        if foot.width as usize > keys.chars().count() + env!("CARGO_PKG_VERSION").len() + 4 {
            f.render_widget(
                Paragraph::new(Span::styled(
                    format!("v{} ", env!("CARGO_PKG_VERSION")),
                    Style::new().fg(LINE),
                ))
                .alignment(ratatui::layout::Alignment::Right),
                foot,
            );
        }
        if let Some(menu) = &self.menu {
            self.menu_area = menu.draw(f);
        }
        if self.recovery.confirm.is_some() {
            self.draw_confirm(f, body);
        }
        dashboard::paint(
            f.buffer_mut(),
            s.theme,
            TRUECOLOR.load(Ordering::Relaxed),
            self.console_theme == Some(s.theme),
        );
    }

    fn draw_main(&mut self, f: &mut Frame, area: Rect, s: &Settings, running: bool, pending: u32) {
        let [status, buttons, clips] = Layout::vertical([
            Constraint::Length(6),
            Constraint::Length(3),
            Constraint::Min(0),
        ])
        .areas(area);
        let frame = |c: Color| Block::bordered().border_style(Style::new().fg(c));

        // Status strip: recording or not on the left, what is recorded on the right.
        let (used_ms, ram, disk, pinned, note) = {
            let p = self.ctrl.pipeline.lock().unwrap();
            match p.as_ref() {
                Some(p) => {
                    let sh = &p.shared;
                    let err = sh.error.lock().unwrap().clone();
                    let note = sh
                        .format_note
                        .lock()
                        .unwrap()
                        .clone()
                        .or_else(|| sh.audio_note.lock().unwrap().clone());
                    let right = if let Some(e) = err {
                        Line::styled(format!("Ошибка: {e} "), Style::new().fg(REC))
                    } else if let Some(n) = note {
                        Line::styled(format!("Внимание: {n} "), Style::new().fg(WARN))
                    } else {
                        let codec = if p.codec == Codec::Hevc {
                            "HEVC"
                        } else {
                            "H.264"
                        };
                        Line::styled(
                            format!(
                                "{}×{} · {} к/с · {} · {codec}",
                                p.out_w,
                                p.out_h,
                                p.fps,
                                s.quality.label()
                            ),
                            Style::new().fg(MUTED),
                        )
                    };
                    (
                        sh.buffered_ms.load(Ordering::Relaxed),
                        sh.ram_bytes.load(Ordering::Relaxed),
                        sh.disk_bytes.load(Ordering::Relaxed),
                        sh.pinned_bytes.load(Ordering::Relaxed),
                        right,
                    )
                }
                None => (0, 0, 0, 0, Line::default()),
            }
        };
        let si = frame(LINE).inner(status);
        f.render_widget(dashboard::panel(" Буфер повтора "), status);
        let [record, fill, usage, details] = Layout::vertical([Constraint::Length(1); 4]).areas(si);
        let state = match (running, pending) {
            (true, _) => "● ЗАПИСЬ",
            (false, 0) => "○ БУФЕР ВЫКЛЮЧЕН",
            (false, _) => "◌ ЗАВЕРШЕНИЕ СОХРАНЕНИЯ",
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!(" {state}"),
                    Style::new().fg(if running { REC } else { MUTED }).bold(),
                ),
                Span::styled(
                    format!("  /  {}", dashboard::storage_name(s.storage)),
                    Style::new().fg(ACCENT).bold(),
                ),
            ])),
            record,
        );
        dashboard::fill(f, fill, used_ms, u64::from(s.buffer_minutes) * 60_000);
        let usage_text = format!(
            " RAM {} · диск {}",
            util::fmt_bytes(ram),
            util::fmt_bytes(disk)
        );
        let pin_text = format!("закреплено {}", util::fmt_bytes(pinned));
        let remaining = usize::from(usage.width).saturating_sub(usage_text.chars().count());
        let (usage_text, note) = if remaining > pin_text.chars().count() + 3 {
            (format!("{usage_text} · {pin_text}"), note)
        } else if pinned > 0 && (note.style.fg.is_none() || note.style.fg == Some(MUTED)) {
            (usage_text, Line::styled(pin_text, Style::new().fg(MUTED)))
        } else {
            (usage_text, note)
        };
        f.render_widget(
            Paragraph::new(Span::styled(usage_text, Style::new().fg(TEXT))),
            usage,
        );
        f.render_widget(Paragraph::new(note), details);

        // Two switches and the save shortcut, as boxes side by side.
        let [b1, b2, b3] = Layout::horizontal([Constraint::Ratio(1, 3); 3]).areas(buttons);
        let switch = |name: &str, on: bool, w: u16| {
            let state = if on {
                Span::styled("● вкл", Style::new().fg(OK))
            } else {
                Span::styled("○ выкл", Style::new().fg(MUTED))
            };
            let pad = (w as usize).saturating_sub(name.chars().count() + state.width() + 1);
            Line::from(vec![
                Span::styled(format!(" {name}"), Style::new().fg(TEXT).bold()),
                Span::raw(" ".repeat(pad.max(1))),
                state,
            ])
        };
        for (r, name, on, hit) in [
            (b1, "Буфер", running, MHit::ToggleBuffer),
            (b2, "Прицел", s.crosshair_enabled, MHit::ToggleCross),
        ] {
            let b = frame(if on { ACCENT } else { LINE });
            let w = b.inner(r).width;
            f.render_widget(Paragraph::new(switch(name, on, w)).block(b), r);
            self.hits.push((r, hit));
        }
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    if b3.width > 27 {
                        " Сохранить "
                    } else {
                        " Клип "
                    },
                    Style::new().fg(ACCENT).bold(),
                ),
                Span::styled(
                    if b3.width > 27 {
                        s.hk_save.label()
                    } else {
                        String::new()
                    },
                    Style::new().fg(MUTED),
                ),
            ]))
            .block(frame(LINE)),
            b3,
        );
        self.hits.push((b3, MHit::Save));

        // Clips as a table.
        let block = Block::bordered()
            .title(Line::from(vec![
                Span::styled(" Клипы", Style::new().fg(TEXT)),
                Span::styled(format!(" · {} ", self.clips.len()), Style::new().fg(MUTED)),
            ]))
            .border_style(Style::new().fg(LINE));
        let ci = block.inner(clips);
        f.render_widget(block, clips);
        let small = ci.width < 50;
        let [header, list_r] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(ci);
        f.render_widget(
            Paragraph::new(Span::styled(
                if small {
                    "  ДАТА · ВРЕМЯ · ДЛИНА · РАЗМЕР".into()
                } else {
                    format!(
                        "  {:<10}{:<8}{:<10}{:<10}{}",
                        "ДАТА", "ВРЕМЯ", "ТИП", "ДЛИНА", "РАЗМЕР"
                    )
                },
                Style::new().fg(MUTED),
            )),
            header,
        );
        let today = util::stamp();
        let today = &today[..10];
        let items: Vec<ListItem> = if self.clips.is_empty() {
            vec![ListItem::new(Line::styled(
                "Пока пусто — сохранённые клипы появятся здесь",
                Style::new().fg(MUTED),
            ))]
        } else {
            self.clips
                .iter()
                .map(|c| {
                    ListItem::new(if small {
                        compact_clip_line(c, today)
                    } else {
                        clip_line(c, today)
                    })
                })
                .collect()
        };
        let list = List::new(items)
            .highlight_style(
                Style::new()
                    .bg(SEL_BG)
                    .fg(ACCENT)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▌ ");
        f.render_stateful_widget(list, list_r, &mut self.clip_state);
        self.list_area = list_r;
        self.list_offset = self.clip_state.offset();
        self.row_values.clear();
    }

    fn draw_fields(&mut self, f: &mut Frame, area: Rect, s: &Settings) {
        let area = if self.page == Page::Crosshair {
            let [editor, preview] = if area.width >= 72 {
                Layout::horizontal([Constraint::Percentage(56), Constraint::Percentage(44)])
                    .areas(area)
            } else {
                let preview_height = (area.height / 2).min(10);
                Layout::vertical([Constraint::Min(0), Constraint::Length(preview_height)])
                    .areas(area)
            };
            dashboard::preview(f, preview, s);
            editor
        } else {
            area
        };
        self.label_w = (area.width / 2).saturating_sub(3).clamp(7, LABEL_W);
        let fields = fields(self.page);
        let pi = self.page_idx();
        let mut i = self.sel[pi].min(fields.len().saturating_sub(1));
        if matches!(fields.get(i), Some(F::Group(_))) {
            i = step(&fields, i, 1);
        }
        self.sel[pi] = i;
        let failed = self.failed.lock().unwrap().clone();
        let mut values = Vec::new();
        let items: Vec<ListItem> = fields
            .iter()
            .map(|&fl| {
                if let F::Group(name) = fl {
                    values.push(String::new());
                    return ListItem::new(Line::styled(name, Style::new().fg(ACCENT).bold()));
                }
                let (label, value) = self.row(fl, s, &failed);
                values.push(
                    value
                        .iter()
                        .map(|sp| sp.content.as_ref())
                        .collect::<String>(),
                );
                let w = self.label_w as usize - 1;
                let label = if label.chars().count() > w {
                    format!(
                        "{}…",
                        label.chars().take(w.saturating_sub(1)).collect::<String>()
                    )
                } else {
                    label
                };
                let mut spans = vec![Span::styled(
                    format!(" {label:<w$}"),
                    Style::new().fg(MUTED),
                )];
                spans.extend(value);
                ListItem::new(Line::from(spans))
            })
            .collect();
        self.row_values = values;
        let mut state = ListState::default().with_selected(Some(self.sel[pi]));
        let title = match self.page {
            Page::Settings => " Настройки ",
            Page::Voice => " Голосовой чат — своя дорожка в клипе ",
            _ => " Прицел — поверх экрана, в запись не попадает ",
        };
        // Under the list: the voice page's status box, or a hint for the chosen row.
        let selected = fields.get(self.sel[pi]).copied();
        let (area, info) = if self.page == Page::Voice {
            let [a, b] = Layout::vertical([Constraint::Min(5), Constraint::Length(6)]).areas(area);
            (a, Some(b))
        } else {
            let h = if area.height < 9 {
                0
            } else if area.width < 55 && self.page != Page::Crosshair {
                5
            } else {
                4
            };
            let [a, b] = Layout::vertical([Constraint::Min(0), Constraint::Length(h)]).areas(area);
            if let Some(fl) = selected {
                let (label, _) = self.row(fl, s, &failed);
                f.render_widget(
                    Paragraph::new(vec![Line::from(vec![
                        Span::styled(format!("{label}. "), Style::new().fg(ACCENT).bold()),
                        Span::raw(hint(fl)),
                    ])])
                    .wrap(Wrap { trim: true })
                    .block(
                        Block::bordered()
                            .title(" Подсказка ")
                            .border_style(Style::new().fg(LINE))
                            .title_style(Style::new().fg(MUTED)),
                    ),
                    b,
                );
            }
            (a, None)
        };
        let list = List::new(items)
            .block(
                Block::bordered()
                    .title(title)
                    .border_style(Style::new().fg(LINE))
                    .title_style(Style::new().fg(ACCENT).bold()),
            )
            // Marker + bold only: a row background would hide the green
            // pill of the chosen value (e.g. buffer length).
            .highlight_style(Style::new().add_modifier(Modifier::BOLD))
            .highlight_symbol("▌ ");
        f.render_stateful_widget(list, area, &mut state);
        self.list_area = inner(area);
        self.list_offset = state.offset();
        if let Some(info) = info {
            self.draw_voice_info(f, info, s);
        }
    }

    fn draw_recovery(&mut self, f: &mut Frame, area: Rect) {
        let [list_area, actions, info] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(2),
        ])
        .areas(area);
        let p = dashboard::panel(format!(
            " Найденные фрагменты · {} ",
            self.recovery.items.len()
        ));
        self.list_area = p.inner(list_area);
        let items: Vec<_> = if self.recovery.items.is_empty() {
            vec![ListItem::new(Line::styled(
                " Нет фрагментов для восстановления",
                Style::new().fg(MUTED),
            ))]
        } else {
            self.recovery
                .items
                .iter()
                .map(|(_, label)| ListItem::new(label.as_str()))
                .collect()
        };
        let list = List::new(items)
            .block(p)
            .highlight_symbol("▌ ")
            .highlight_style(Style::new().fg(ACCENT).bg(SEL_BG).bold());
        f.render_stateful_widget(list, list_area, &mut self.recovery.list);
        self.list_offset = self.recovery.list.offset();

        let labels = [
            (" Вернуть ", MHit::Recover),
            (" Удалить… ", MHit::Discard),
            (" Обновить ", MHit::RecoveryRefresh),
        ];
        let mut x = actions.x;
        for (text, hit) in labels {
            let width = (text.chars().count() as u16).min(actions.right().saturating_sub(x));
            let r = Rect::new(x, actions.y, width, actions.height);
            let active = matches!(hit, MHit::RecoveryRefresh)
                || (!self.recovery.items.is_empty() && self.recovery.submit.is_none());
            f.render_widget(
                Paragraph::new(Span::styled(
                    text,
                    Style::new().fg(if active { ACCENT } else { MUTED }).bold(),
                )),
                r,
            );
            if active {
                self.hits.push((r, hit));
            }
            x += width;
        }
        let note = if self.recovery.submit.is_some() {
            " Выполняется действие с фрагментом…"
        } else if let Some((_, label)) = self
            .recovery
            .list
            .selected()
            .and_then(|i| self.recovery.items.get(i))
        {
            label
        } else {
            " Здесь появятся завершённые фрагменты на диске после сбоя. Историю только в RAM вернуть нельзя."
        };
        f.render_widget(
            Paragraph::new(note)
                .style(Style::new().fg(MUTED))
                .wrap(Wrap { trim: true }),
            info,
        );
    }

    fn draw_confirm(&mut self, f: &mut Frame, area: Rect) {
        let Some((_, label)) = &self.recovery.confirm else {
            return;
        };
        let w = area.width.min(56);
        let h = area.height.min(7);
        let r = Rect::new(
            area.x + (area.width - w) / 2,
            area.y + (area.height - h) / 2,
            w,
            h,
        );
        let p = dashboard::panel(" Удалить фрагмент? ");
        let i = p.inner(r);
        f.render_widget(ratatui::widgets::Clear, r);
        f.render_widget(p, r);
        let [text, buttons] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(i);
        f.render_widget(
            Paragraph::new(format!("{label}\nЭто действие нельзя отменить."))
                .wrap(Wrap { trim: true }),
            text,
        );
        let [cancel, remove] =
            Layout::horizontal([Constraint::Percentage(48), Constraint::Percentage(52)])
                .areas(buttons);
        self.recovery.modal = remove;
        f.render_widget(
            Paragraph::new(Span::styled(
                " Esc: отложить ",
                Style::new().fg(ACCENT).bold(),
            )),
            cancel,
        );
        f.render_widget(
            Paragraph::new(Span::styled(" Del: удалить ", Style::new().fg(REC).bold())),
            remove,
        );
    }

    /// Which chats are on their own track right now, and what that means.
    fn draw_voice_info(&self, f: &mut Frame, area: Rect, s: &Settings) {
        let found = self
            .ctrl
            .pipeline
            .lock()
            .unwrap()
            .as_ref()
            .map(|p| p.shared.chat_found.lock().unwrap().clone());
        let now = match (s.chat_track, found) {
            (false, _) => Line::styled(
                "Выключено: голос из чатов идёт вместе со звуком игры",
                Style::new().fg(MUTED),
            ),
            (true, None) => Line::styled(
                "Буфер выключен — включите его на главной",
                Style::new().fg(MUTED),
            ),
            (true, Some(v)) if v.is_empty() => Line::styled(
                "Сейчас ни один из выбранных чатов не запущен",
                Style::new().fg(MUTED),
            ),
            (true, Some(v)) => Line::from(vec![
                Span::styled("Сейчас на своей дорожке: ", Style::new().fg(MUTED)),
                Span::styled(v.join(", "), Style::new().fg(OK).bold()),
            ]),
        };
        let lines = vec![
            now,
            Line::styled(
                "Звук отмеченных программ пишется отдельно и не попадает в дорожку игры.",
                Style::new().fg(MUTED),
            ),
            Line::styled(
                "Дорожки в клипе: 1 — всё вместе, 2 — игра, 3 — голосовой чат, 4 — микрофон.",
                Style::new().fg(MUTED),
            ),
        ];
        f.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: true }).block(
                Block::bordered()
                    .title(" Сейчас ")
                    .border_style(Style::new().fg(LINE))
                    .title_style(Style::new().fg(ACCENT).bold()),
            ),
            area,
        );
    }

    // ------------------------------------------------------------------ mouse

    fn mouse(&mut self, m: MouseEvent) {
        let (x, y) = (m.column, m.row);
        let shift = m.modifiers.contains(KeyModifiers::SHIFT);
        let inside = |r: Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;
        if self.recovery.confirm.is_some() {
            if matches!(
                m.kind,
                MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
            ) {
                let confirm = self.recovery.confirm.take();
                if m.kind == MouseEventKind::Down(MouseButton::Left) && inside(self.recovery.modal)
                {
                    if let Some((id, _)) = confirm {
                        self.submit_recovery(id, true);
                    }
                }
            }
            return;
        }
        if let Some(menu) = &mut self.menu {
            let menu_inner = inner(self.menu_area);
            let row = inside(menu_inner)
                .then(|| (y - menu_inner.y) as usize)
                .filter(|&i| i < dashboard::ClipMenu::ACTIONS.len());
            match m.kind {
                MouseEventKind::Moved => {
                    if let Some(i) = row {
                        menu.selected = i;
                    }
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(i) = row {
                        self.run_clip_action(dashboard::ClipMenu::ACTIONS[i].0);
                    } else {
                        self.menu = None;
                    }
                }
                MouseEventKind::Down(MouseButton::Right) => self.menu = None,
                MouseEventKind::ScrollUp => menu.selected = menu.selected.saturating_sub(1),
                MouseEventKind::ScrollDown => {
                    menu.selected = (menu.selected + 1).min(dashboard::ClipMenu::ACTIONS.len() - 1)
                }
                _ => {}
            }
            return;
        }
        let in_list = inside(self.list_area);
        let idx = self.list_offset + y.saturating_sub(self.list_area.y) as usize;
        match m.kind {
            MouseEventKind::ScrollDown => self.scroll(1),
            MouseEventKind::ScrollUp => self.scroll(-1),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(h) = self.hits.iter().find(|(r, _)| inside(*r)).map(|(_, h)| *h) {
                    match h {
                        MHit::Tab(p) => self.select_page(p),
                        MHit::ToggleBuffer => self.ctrl.run(Action::ToggleReplay),
                        MHit::ToggleCross => self.ctrl.run(Action::ToggleCrosshair),
                        MHit::Save => self.ctrl.run(Action::SaveReplay),
                        MHit::StatsPause => self.stats.toggle_pause(),
                        MHit::StatsReset => self.stats.reset(),
                        MHit::Recover => self.recovery_action(false),
                        MHit::Discard => self.recovery_action(true),
                        MHit::RecoveryRefresh => self.refresh_recovery(),
                    }
                    return;
                }
                if !in_list {
                    return;
                }
                if self.page == Page::Main {
                    if idx >= self.clips.len() {
                        return;
                    }
                    let path = &self.clips[idx].path;
                    let double = self.last_click.as_ref().is_some_and(|(t, p)| {
                        p == path && t.elapsed() < Duration::from_millis(450)
                    });
                    self.clip_state.select(Some(idx));
                    if double {
                        util::open_path(&self.clips[idx].path);
                        self.last_click = None;
                    } else {
                        self.last_click = Some((Instant::now(), path.clone()));
                    }
                } else if self.page == Page::Stats {
                    self.stats.select(idx);
                } else if self.page == Page::Recovery {
                    if idx < self.recovery.items.len() {
                        self.recovery.list.select(Some(idx));
                    }
                } else {
                    self.click_field(idx, x - self.list_area.x, shift);
                }
            }
            MouseEventKind::Down(MouseButton::Right) if self.page == Page::Main && in_list => {
                self.open_clip_menu(idx, (x, y));
            }
            _ => {}
        }
    }

    /// Wheel: move the selection in the list on screen.
    fn scroll(&mut self, d: i32) {
        if self.page == Page::Main {
            let n = self.clips.len();
            if n > 0 {
                let i = self.clip_state.selected().unwrap_or(0) as i32 + d;
                self.clip_state
                    .select(Some(i.clamp(0, n as i32 - 1) as usize));
            }
        } else if self.page == Page::Stats {
            self.stats.step(d);
        } else if self.page == Page::Recovery {
            let n = self.recovery.items.len();
            if n > 0 {
                let i = self.recovery.list.selected().unwrap_or(0) as i32;
                self.recovery
                    .list
                    .select(Some((i + d).clamp(0, n as i32 - 1) as usize));
            }
        } else {
            let fields = fields(self.page);
            let pi = self.page_idx();
            self.sel[pi] = step(&fields, self.sel[pi], d);
        }
    }

    /// A click on a settings row at column `col` (from the list's left edge).
    fn click_field(&mut self, idx: usize, col: u16, shift: bool) {
        let fields = fields(self.page);
        let Some(&f) = fields.get(idx) else { return };
        if matches!(f, F::Group(_)) {
            return;
        }
        self.sel[self.page_idx()] = idx;
        self.num_input = None;
        let switch = matches!(
            f,
            F::CheckUpdates
                | F::Update
                | F::Autostart
                | F::Replay
                | F::Game
                | F::Chat
                | F::ChatApp(_)
                | F::Mic
                | F::XEnabled
        );
        let rel = col as i32 - (MARK_W + self.label_w) as i32;
        if rel < 0 {
            // On the label: switches flip, other rows just get selected.
            if switch {
                self.activate(f);
            }
            return;
        }
        let rel = rel as usize;
        let val: Vec<char> = self.row_values.get(idx).map(|v| v.chars().collect()).unwrap_or_default();
        // Arrows get a cell of slack on each side.
        let near = |c: char| [rel.saturating_sub(1), rel, rel + 1].iter().any(|&i| val.get(i) == Some(&c));
        if near('‹') {
            self.change(f, -1, shift);
        } else if near('›') {
            self.change(f, 1, shift);
        } else if rel < val.len() {
            self.activate(f);
        }
    }

    /// Label and value of a row.
    fn row(&self, fl: F, s: &Settings, failed: &std::collections::HashMap<Action, String>) -> (String, Vec<Span<'static>>) {
        let on = |b: bool| {
            if b {
                Span::styled("● вкл", Style::new().fg(OK))
            } else {
                Span::styled("○ выкл", Style::new().fg(MUTED))
            }
        };
        let plain = |t: String| vec![Span::raw(t)];
        let hk = |h: Hotkey, a: Action| {
            let mut v = vec![Span::raw(format!("‹ {} ›", h.label()))];
            if let Some(e) = failed.get(&a) {
                v.push(Span::styled(format!("  {e}"), Style::new().fg(WARN)));
            }
            v
        };
        match fl {
            F::Replay => (
                "Буфер повтора".into(),
                vec![on(s.replay_enabled && self.running())],
            ),
            F::Length => ("Длина буфера".into(), {
                match &self.num_input {
                    Some((F::Length, b)) => vec![
                        Span::styled(format!("{b}_"), Style::new().fg(BG).bg(ACCENT)),
                        Span::styled(
                            format!(" мин  (от {MINUTES_MIN} до {MINUTES_MAX})"),
                            Style::new().fg(MUTED),
                        ),
                    ],
                    _ => vec![
                        Span::raw(format!("‹ {} мин ›", s.buffer_minutes)),
                        Span::styled("  Enter — ввести число", Style::new().fg(MUTED)),
                    ],
                }
            }),
            F::Monitor => (
                "Экран".into(),
                plain(monitor_label(&self.ctrl.monitors, s.monitor)),
            ),
            F::Fps => ("Кадров в секунду".into(), {
                match &self.num_input {
                    Some((F::Fps, b)) => vec![Span::styled(
                        format!("{b}_"),
                        Style::new().fg(BG).bg(ACCENT),
                    )],
                    _ => {
                        let mut v = vec![Span::raw(format!("‹ {} ›", s.fps))];
                        let hz = self.ctrl.monitors.get(s.monitor).map_or(0, |m| m.hz);
                        if hz > 0 && s.fps > hz {
                            v.push(Span::styled(
                                format!("  экран {hz} Гц — кадров будет не больше"),
                                Style::new().fg(WARN),
                            ));
                        }
                        v
                    }
                }
            }),
            F::Resolution => (
                "Разрешение".into(),
                plain(format!("‹ {} ›", s.resolution.label())),
            ),
            F::Quality => ("Качество".into(), {
                let mut v = vec![Span::raw(format!("‹ {} ›", s.quality.label()))];
                if let Some(m) = self.ctrl.monitors.get(s.monitor) {
                    let (w, h) = s.resolution.output_size(m.width, m.height);
                    let total = mf::bitrate(w, h, s.fps, s.quality, s.codec) as f64 / 8.0
                        * s.buffer_minutes as f64
                        * 60.0;
                    v.push(Span::styled(
                        format!(
                            "  до ≈ {} на {} мин",
                            util::fmt_bytes(total as u64),
                            s.buffer_minutes
                        ),
                        Style::new().fg(MUTED),
                    ));
                }
                v
            }),
            F::Game => ("Звук игры и ПК".into(), vec![on(s.system_audio)]),
            F::Chat => ("Отдельная дорожка".into(), vec![on(s.chat_track)]),
            F::ChatApp(i) => {
                let name = audio::CHAT_APPS[i].0;
                (name.into(), vec![on(s.chat_apps.iter().any(|a| a == name))])
            }
            F::Mic => ("Микрофон".into(), vec![on(s.microphone)]),
            F::Folder => ("Папка".into(), plain(s.output_dir.display().to_string())),
            F::HkSave => ("Сохранить клип".into(), hk(s.hk_save, Action::SaveReplay)),
            F::HkToggle => (
                "Буфер вкл/выкл".into(),
                hk(s.hk_toggle, Action::ToggleReplay),
            ),
            F::XEnabled => ("Прицел".into(), vec![on(s.crosshair_enabled)]),
            F::XKind => (
                "Вид".into(),
                plain(format!("‹ {} ›", s.crosshair_kind.label())),
            ),
            F::XSize => (
                "Размер".into(),
                plain(format!("‹ {} px ›", s.crosshair_size)),
            ),
            F::XThick => (
                "Толщина".into(),
                plain(format!("‹ {} px ›", s.crosshair_thickness)),
            ),
            F::XColor => ("Цвет".into(), {
                let [r, g, b] = s.crosshair_color;
                let name = COLORS
                    .iter()
                    .find(|c| c.1 == s.crosshair_color)
                    .map_or("свой".to_string(), |c| c.0.to_string());
                vec![
                    Span::styled("■■ ", Style::new().fg(Color::Rgb(r, g, b))),
                    Span::raw(format!("‹ {name} ›")),
                ]
            }),
            F::HkCross => (
                "Прицел вкл/выкл".into(),
                hk(s.hk_crosshair, Action::ToggleCrosshair),
            ),
            F::Autostart => (
                "Запуск с Windows".into(),
                vec![on(crate::autostart::enabled())],
            ),
            F::CheckUpdates => ("Проверять обновления".into(), vec![on(s.check_updates)]),
            F::VideoCodec => ("Кодек".into(), plain(format!("‹ {} ›", s.codec.label()))),
            F::BufferDir => (
                "Место для буфера".into(),
                buffer_dir_value(s, &self.ctrl.monitors, self.buffer_used()),
            ),
            F::Storage => (
                "Хранение буфера".into(),
                plain(format!("‹ {} ›", dashboard::storage_name(s.storage))),
            ),
            F::Ram => (
                "Лимит RAM".into(),
                plain(format!(
                    "‹ {} ›",
                    if s.ram_mib < 1024 {
                        format!("{} МиБ", s.ram_mib)
                    } else {
                        format!("{} ГиБ", s.ram_mib / 1024)
                    }
                )),
            ),
            F::Theme => (
                "Тема".into(),
                plain(format!("‹ {} ›", dashboard::theme_name(s.theme))),
            ),
            F::Notices => (
                "Уведомления".into(),
                plain(format!("‹ {} ›", dashboard::notice_name(s.notices))),
            ),
            F::NoticeCorner => (
                "Угол показа".into(),
                plain(format!("‹ {} ›", dashboard::corner_name(s.notice_corner))),
            ),
            F::NoticeMs => (
                "Время показа".into(),
                plain(format!(
                    "‹ {} с ›",
                    format!("{:.1}", f64::from(s.notice_ms) / 1000.0).replace('.', ",")
                )),
            ),
            F::Update => ("Обновление".into(), update_value()),
            F::Group(name) => (name.into(), Vec::new()),
        }
    }
}

fn fields(page: Page) -> Vec<F> {
    use F::*;
    match page {
        Page::Main | Page::Stats | Page::Recovery => Vec::new(),
        Page::Settings => vec![
            Group("ЗАПИСЬ"),
            Replay,
            Length,
            Storage,
            Ram,
            BufferDir,
            Monitor,
            Fps,
            Resolution,
            Quality,
            VideoCodec,
            Group("ЗВУК"),
            Game,
            Mic,
            Group("ПАПКА И КЛАВИШИ"),
            Folder,
            HkSave,
            HkToggle,
            Group("ВНЕШНИЙ ВИД"),
            Theme,
            Notices,
            NoticeCorner,
            NoticeMs,
            Group("СИСТЕМА"),
            Autostart,
            CheckUpdates,
            Update,
        ],
        Page::Voice => [Chat, Group("ПРОГРАММЫ")]
            .into_iter()
            .chain((0..audio::CHAT_APPS.len()).map(ChatApp))
            .collect(),
        Page::Crosshair => vec![
            XEnabled,
            Group("ВИД"),
            XKind,
            XSize,
            XThick,
            XColor,
            Group("КЛАВИША"),
            HkCross,
        ],
    }
}

/// Bytes the full buffer takes on disk: the video, plus the sound kept as
/// raw PCM until saving (up to four tracks).
fn buffer_need(s: &Settings, monitors: &[MonitorInfo]) -> u64 {
    let Some(m) = monitors.get(s.monitor).or(monitors.first()) else {
        return 0;
    };
    let (w, h) = s.resolution.output_size(m.width, m.height);
    let secs = s.buffer_minutes as u64 * 60;
    let pcm_per_track = audio::RATE as u64 * 4;
    // "Всё вместе" is not kept in the buffer (made when saving).
    let tracks =
        audio::stored(&audio::tracks(s.system_audio, s.chat_track, s.microphone)).len() as u64;
    mf::bitrate(w, h, s.fps, s.quality, s.codec) as u64 / 8 * secs + pcm_per_track * tracks * secs
}

/// Not enough room for the buffer where it is kept? `used`: what the
/// running buffer already takes there (it counts as available).
fn space_warning(s: &Settings, monitors: &[MonitorInfo], used: u64) -> Option<String> {
    if s.storage == StorageMode::Ram {
        return None;
    }
    let root = util::buffer_root(&s.buffer_dir);
    let free = util::free_space(&root)? + used;
    let total = buffer_need(s, monitors);
    let need = if s.storage == StorageMode::Hybrid {
        total.saturating_sub(u64::from(s.ram_mib) * 1024 * 1024)
    } else {
        total
    };
    // A clip saved to the same disk needs about as much again.
    let same_disk = util::drive_of(&root) == util::drive_of(&s.output_dir);
    let want = if same_disk {
        need.saturating_add(total)
    } else {
        need
    };
    (free < want).then(|| {
        format!(
            "Мало места на {} — свободно {}, буферу {} мин нужно ≈ {}{}",
            util::drive_of(&root),
            util::fmt_bytes(free),
            s.buffer_minutes,
            util::fmt_bytes(need),
            if same_disk {
                " без учёта клипа"
            } else {
                ""
            }
        )
    })
}

/// The "Место для буфера" row.
fn buffer_dir_value(s: &Settings, monitors: &[MonitorInfo], used: u64) -> Vec<Span<'static>> {
    let root = util::buffer_root(&s.buffer_dir);
    let name = match &s.buffer_dir {
        None => format!("Папка Windows ({})", util::drive_of(&root)),
        Some(d) => d.display().to_string(),
    };
    let mut v = vec![Span::raw(format!("‹ {name} ›"))];
    if s.storage == StorageMode::Ram {
        v.push(Span::styled(
            "  не используется в RAM",
            Style::new().fg(MUTED),
        ));
        return v;
    }
    match util::free_space(&root) {
        Some(free) if space_warning(s, monitors, used).is_some() => v.push(Span::styled(
            format!("  свободно {} — мало", util::fmt_bytes(free + used)),
            Style::new().fg(WARN),
        )),
        Some(free) => v.push(Span::styled(
            format!("  свободно {}", util::fmt_bytes(free + used)),
            Style::new().fg(MUTED),
        )),
        None => v.push(Span::styled("  папка недоступна", Style::new().fg(WARN))),
    }
    v
}

/// The "Обновление" row: current version and what the updater is doing.
fn update_value() -> Vec<Span<'static>> {
    use crate::update::State;
    let cur = crate::update::current();
    match crate::update::state() {
        State::Idle => vec![Span::raw(format!("v{cur}")), Span::styled("  Enter — проверить", Style::new().fg(MUTED))],
        State::Checking => vec![Span::raw(format!("v{cur}")), Span::styled("  проверяю…", Style::new().fg(MUTED))],
        State::UpToDate => vec![Span::raw(format!("v{cur}")), Span::styled("  последняя версия", Style::new().fg(OK))],
        State::Available(r) => vec![
            Span::styled(format!("есть v{}", r.version), Style::new().fg(ACCENT).bold()),
            Span::styled("  Enter или U — обновить", Style::new().fg(MUTED)),
        ],
        State::Downloading(p) => vec![Span::styled(format!("скачиваю… {p}%"), Style::new().fg(ACCENT))],
        State::Installing => vec![Span::styled("устанавливаю — Rewind перезапустится", Style::new().fg(ACCENT))],
        State::Failed(e) => vec![Span::styled(format!("не вышло: {e}"), Style::new().fg(WARN)), Span::styled("  Enter — ещё раз", Style::new().fg(MUTED))],
    }
}

/// One-line explanation of a settings row, shown under the list.
fn hint(f: F) -> &'static str {
    match f {
        F::Replay => "Пишет последние минуты экрана, пока включён. Выключите, если не нужен.",
        F::Length => "Целевая длина повтора. На главной показано фактически доступное время.",
        F::Monitor => "Какой экран записывать.",
        F::Fps => "Кадров в секунду в клипе. Больше — плавнее, но тяжелее для диска и процессора.",
        F::Resolution => "Размер картинки в клипе. Меньше — файлы легче.",
        F::Quality => "Чем выше, тем чётче картинка и больше файл. Размер — верхняя оценка: спокойные сцены весят меньше.",
        F::Game => "Звук игры и всего компьютера.",
        F::Mic => "Ваш микрофон, на своей дорожке в клипе.",
        F::Folder => "Куда сохраняются клипы. Enter или щелчок — выбрать другую папку.",
        F::HkSave => "Сохранить повтор из любой игры. ←→ — клавиша F, Enter — Ctrl/Alt/Shift.",
        F::HkToggle => "Включить или выключить буфер из любой игры.",
        F::XEnabled => "Прицел поверх экрана. В запись не попадает.",
        F::XKind => "Форма прицела.",
        F::XSize | F::XThick => "В пикселях. Shift + ←→ — шаг больше.",
        F::XColor => "Цвет прицела.",
        F::HkCross => "Включить или выключить прицел из любой игры.",
        F::Autostart => "Запускать Rewind при входе в Windows, сразу свёрнутым в трей.",
        F::VideoCodec => "HEVC — файлы вдвое меньше. Для просмотра в Windows может понадобиться расширение HEVC.",
        F::BufferDir => "←→ — выбрать диск, Enter — любую папку. Лучше быстрый диск с запасом места.",
        F::Storage => "Диск — сегменты на диске; RAM — в памяти; гибрид выгружает старые сегменты на диск.",
        F::Ram => "Бюджет истории для RAM и гибрида, не всей программы. Данные принятых сохранений учитываются отдельно.",
        F::Theme => "Меняет цвета терминала без остановки записи.",
        F::Notices => "Все, только ошибки или выключены. Ошибки в терминале остаются видны.",
        F::NoticeCorner => "В каком углу экрана показывать уведомления.",
        F::NoticeMs => "От 1 до 10 секунд. ←→ — шаг 0,5 с; с Shift — шаг 1 с.",
        F::CheckUpdates => "Раз в несколько часов проверять, вышла ли новая версия, и сообщать об этом.",
        F::Update => "Enter — проверить сейчас или установить новую версию; Rewind перезапустится обновлённым.",
        F::Chat | F::ChatApp(_) | F::Group(_) => "",
    }
}

/// The next selectable row from `i` in direction `d` (headings are skipped);
/// stays put at the ends.
fn step(fields: &[F], i: usize, d: i32) -> usize {
    let mut j = i as i32;
    loop {
        j += d.signum();
        match fields.get(j.max(0) as usize) {
            _ if j < 0 => return i,
            None => return i,
            Some(F::Group(_)) => continue,
            Some(_) => return j as usize,
        }
    }
}

/// A clip row: "сегодня 23:53   Клип   20:00    4.98 ГБ".
fn clip_line(c: &Clip, today: &str) -> Line<'static> {
    let dur = c.secs.map(|x| util::fmt_clock((x * 1000.0) as u64)).unwrap_or_default();
    let size = util::fmt_bytes(c.bytes);
    // Names look like "Rewind 2026-11-04 23-53-37".
    let mut parts = c.name.splitn(3, ' ');
    let (kind, date, time) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    // "Rewind …" now, "Повтор …" before the rename: both are clips.
    let kind = if kind == "Rewind" || kind == "Повтор" { "Клип" } else { kind };
    let (day, hm) = match (date.get(5..7), date.get(8..10), time.get(..5)) {
        (Some(mo), Some(d), Some(hm)) if date.len() == 10 => {
            (if date == today { "сегодня".to_string() } else { format!("{d}.{mo}") }, hm.replace('-', ":"))
        }
        _ => return Line::from(vec![Span::raw(c.name.clone()), Span::styled(format!("   {dur}  {size}"), Style::new().fg(MUTED))]),
    };
    // Same columns as the header in draw_main.
    let dur = if dur.is_empty() { "—".to_string() } else { dur };
    Line::from(vec![
        Span::raw(format!("{day:<10}{hm:<8}")),
        Span::styled(format!("{kind:<10}"), Style::new().fg(MUTED)),
        Span::raw(format!("{dur:<10}")),
        Span::styled(size, Style::new().fg(MUTED)),
    ])
}

fn compact_clip_line(c: &Clip, today: &str) -> Line<'static> {
    let wide = clip_line(c, today);
    if wide.spans.len() == 5 {
        let mut date = wide.spans[0].content.split_whitespace();
        let (day, hm) = (date.next().unwrap_or(""), date.next().unwrap_or(""));
        let dur = wide.spans[3].content.trim();
        Line::from(vec![
            Span::raw(format!("{day} {hm}  {dur}  ")),
            wide.spans[4].clone(),
        ])
    } else {
        wide
    }
}

fn unpublished(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            name.starts_with(".rewind-save-")
                && (name.ends_with(".part.mp4") || name.ends_with(".part.avi"))
        })
}

fn monitor_label(m: &[MonitorInfo], i: usize) -> String {
    m.get(i)
        .map(|x| format!("‹ {} ›", x.label(i)))
        .unwrap_or_else(|| "не найден".into())
}

fn cycle(i: usize, n: usize, dir: i32) -> usize {
    ((i as i32 + dir).rem_euclid(n as i32)) as usize
}

fn choose<T: Copy + Eq, const N: usize>(value: T, options: [T; N], dir: i32) -> T {
    let idx = options.iter().position(|v| *v == value).unwrap_or(0);
    options[cycle(idx, N, dir)]
}

fn fkey(k: u8, dir: i32) -> u8 {
    ((k as i32 - 1 + dir).rem_euclid(12) + 1) as u8
}

fn next_mods(m: Mods) -> Mods {
    let i = Mods::ALL.iter().position(|&x| x == m).unwrap_or(0);
    Mods::ALL[(i + 1) % Mods::ALL.len()]
}

#[cfg(test)]
mod tests {
    use super::{clip_line, step, Clip, F};
    use std::path::PathBuf;

    #[test]
    fn responsive_dashboard_chrome_and_fill() {
        use super::{dashboard, Page, Theme};
        use ratatui::{backend::TestBackend, Terminal};
        for width in [110, 38] {
            let mut term = Terminal::new(TestBackend::new(width, 28)).unwrap();
            term.draw(|f| {
                let area = f.area();
                let mut hits = Vec::new();
                dashboard::tabs(
                    f,
                    ratatui::layout::Rect::new(0, 0, width, 2),
                    Page::Main,
                    3,
                    &mut hits,
                );
                assert_eq!(hits.len(), 6);
                dashboard::fill(
                    f,
                    ratatui::layout::Rect::new(0, 4, width, 1),
                    30_000,
                    60_000,
                );
                dashboard::paint(f.buffer_mut(), Theme::Amber, true, false);
                assert!(area.width >= 38);
            })
            .unwrap();
            let b = term.backend().buffer();
            let row = |y| (0..width).map(|x| b[(x, y)].symbol()).collect::<String>();
            assert!(row(4).contains("50%"), "{}", row(4));
            assert!(row(4).contains('━') && row(4).contains('─'));
            assert_eq!(b[(1, 0)].fg, dashboard::theme_accent(Theme::Amber));
        }
    }

    #[test]
    fn context_menu_keeps_path_across_list_refresh() {
        use super::dashboard::{ClipAction, ClipMenu};
        let original = PathBuf::from("исходный.mp4");
        let menu = ClipMenu::new(original.clone(), (2, 4));
        let mut rows = [original.clone(), PathBuf::from("новый.mp4")];
        rows.swap(0, 1);
        assert_ne!(menu.command(ClipAction::Copy).0, rows[0]);
        assert_eq!(menu.command(ClipAction::Copy), (original, ClipAction::Copy));
    }

    #[test]
    fn clip_scan_ignores_only_unpublished_save_names() {
        use super::unpublished;
        use std::path::Path;
        for name in [".rewind-save-42-9.part.mp4", ".rewind-save-42-10.part.avi"] {
            assert!(unpublished(Path::new(name)));
        }
        for name in ["Клип.mp4", "другой.part.mp4", ".rewind-save-42-9.mp4"] {
            assert!(!unpublished(Path::new(name)));
        }
    }

    fn text(c: &Clip, today: &str) -> String {
        clip_line(c, today)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect()
    }

    #[test]
    fn clip_rows_show_date_time_and_kind() {
        let c = Clip {
            path: PathBuf::new(),
            name: "Rewind 2026-11-05 17-48-03".into(),
            bytes: 970_000_000,
            secs: Some(313.0),
        };
        let t = text(&c, "2026-11-05");
        assert!(t.starts_with("сегодня   17:48"), "{t}");
        assert!(
            t.contains("Клип") && t.contains("05:13") && t.contains("970 МБ"),
            "{t}"
        );
        // Clips from before the rename are clips too.
        let old = Clip {
            name: "Повтор 2026-11-04 23-53-37".into(),
            ..c
        };
        let t = text(&old, "2026-11-05");
        assert!(t.starts_with("04.11") && t.contains("Клип"), "{t}");
    }

    #[test]
    fn selection_skips_group_headings() {
        let f = [F::Group("A"), F::Replay, F::Group("B"), F::Mic];
        assert_eq!(step(&f, 1, 1), 3);
        assert_eq!(step(&f, 3, -1), 1);
        assert_eq!(step(&f, 1, -1), 1); // nothing selectable above
        assert_eq!(step(&f, 3, 1), 3);
    }
}
