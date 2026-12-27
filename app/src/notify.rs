//! On-screen notice in a corner of the recorded screen ("Клип
//! сохранён · 00:44 · 51 МБ"), like the ShadowPlay overlay. A click-through,
//! always-on-top window, excluded from capture so it never ends up in a clip.
//! It fades out after a few seconds.
//!
//! `post` can be called from any thread; the window lives on the shell thread.

use crate::capture::MonitorInfo;
use crate::settings::{Corner, NoticeMode};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{
    COLORREF, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, CreateSolidBrush, DeleteDC, DeleteObject,
    FillRect, GetDC, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TextOutW, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLEARTYPE_QUALITY,
    DIB_RGB_COLORS, FW_BOLD, FW_NORMAL, HDC, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SetWindowDisplayAffinity,
    SetWindowPos, ShowWindow, UpdateLayeredWindow, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

struct Note {
    title: String,
    detail: String,
    ok: bool,
}

struct Inbox {
    pending: Option<Note>,
    earlier_error: Option<Note>,
    event: Option<Arc<OwnedHandle>>,
}

impl Inbox {
    const fn new() -> Self {
        Self {
            pending: None,
            earlier_error: None,
            event: None,
        }
    }

    fn take(&mut self, mode: NoticeMode) -> Option<Note> {
        let latest = self.pending.take().filter(|note| allowed(mode, note.ok));
        let error = self
            .earlier_error
            .take()
            .filter(|note| allowed(mode, note.ok));
        latest.or(error)
    }
}

static INBOX: Mutex<Inbox> = Mutex::new(Inbox::new());

/// An auto-reset event shared between the notice producers and the shell's
/// message wait. It retains a signal posted before the shell starts waiting.
pub(crate) struct NoticeWake<'a> {
    inbox: &'a Mutex<Inbox>,
    event: Arc<OwnedHandle>,
}

impl NoticeWake<'static> {
    pub(crate) fn new() -> windows::core::Result<Self> {
        Self::bind(&INBOX)
    }
}

impl<'a> NoticeWake<'a> {
    fn bind(inbox: &'a Mutex<Inbox>) -> windows::core::Result<Self> {
        let handle = unsafe { CreateEventW(None, false, false, None)? };
        let event = Arc::new(unsafe { OwnedHandle::from_raw_handle(handle.0) });
        inbox.lock().unwrap().event = Some(event.clone());
        Ok(Self { inbox, event })
    }

    pub(crate) fn handle(&self) -> HANDLE {
        HANDLE(self.event.as_raw_handle())
    }
}

impl Drop for NoticeWake<'_> {
    fn drop(&mut self) {
        let mut inbox = self.inbox.lock().unwrap();
        if inbox
            .event
            .as_ref()
            .is_some_and(|event| Arc::ptr_eq(event, &self.event))
        {
            inbox.event = None;
        }
    }
}

fn enqueue(inbox: &Mutex<Inbox>, note: Note) {
    let result = {
        let mut inbox = inbox.lock().unwrap();
        let ok = note.ok;
        let replaced = inbox.pending.replace(note);
        if !ok {
            inbox.earlier_error = None;
        } else if let Some(error) = replaced.filter(|note| !note.ok) {
            // In Errors mode, a later success is not a replacement for an error.
            inbox.earlier_error = Some(error);
        }
        inbox
            .event
            .as_ref()
            .map(|event| unsafe { SetEvent(HANDLE(event.as_raw_handle())) })
    };
    if let Some(Err(error)) = result {
        crate::error_log::record("notice", &format!("Could not signal shell: {error}"));
    }
}

/// Show a notice (replaces one still on screen).
pub fn post(title: impl Into<String>, detail: impl Into<String>, ok: bool) {
    let note = Note {
        title: title.into(),
        detail: detail.into(),
        ok,
    };
    let diagnostic = (!ok).then(|| format!("{}: {}", note.title, note.detail));
    enqueue(&INBOX, note);
    if let Some(diagnostic) = diagnostic {
        crate::error_log::record("notice", &diagnostic);
    }
}

const FADE: Duration = Duration::from_millis(400);
const FADE_FRAME: Duration = Duration::from_millis(32);

fn allowed(mode: NoticeMode, ok: bool) -> bool {
    match mode {
        NoticeMode::All => true,
        NoticeMode::Errors => !ok,
        NoticeMode::Off => false,
    }
}

fn position(
    corner: Corner,
    (mx, my, mw, mh): (i32, i32, i32, i32),
    (w, h): (i32, i32),
    margin: i32,
) -> (i32, i32) {
    match corner {
        Corner::TopRight => (mx + mw - w - margin, my + margin),
        Corner::TopLeft => (mx + margin, my + margin),
        Corner::BottomRight => (mx + mw - w - margin, my + mh - h - margin),
        Corner::BottomLeft => (mx + margin, my + mh - h - margin),
    }
}

fn show_for(ms: u32) -> Duration {
    Duration::from_millis(ms.clamp(1_000, 10_000).into())
}

/// Opacity and delay until the next visible change; none means expired.
fn notice_phase(age: Duration, hold: Duration) -> (u8, Option<Duration>) {
    if age < hold {
        return (255, Some(hold - age));
    }
    let fading = age - hold;
    if fading >= FADE {
        return (0, None);
    }
    let left = 1.0 - fading.as_secs_f32() / FADE.as_secs_f32();
    ((left * 255.0) as u8, Some(FADE_FRAME.min(FADE - fading)))
}

// Theme colours (same as the app window).
const BG: [u8; 3] = [0x0b, 0x13, 0x08];
const EDGE: [u8; 3] = [0x3f, 0x66, 0x00];
const ACCENT: [u8; 3] = [0x76, 0xb9, 0x00];
const REC: [u8; 3] = [0xff, 0x4d, 0x5e];
const TEXT: [u8; 3] = [0xe6, 0xf2, 0xd8];
const MUTED: [u8; 3] = [0x9a, 0xb5, 0x84];

pub struct Toast {
    hwnd: Option<HWND>,
    shown: Option<Shown>,
}

struct Shown {
    pixels: Vec<u8>,
    size: (i32, i32),
    margin: i32,
    at: Instant,
    ok: bool,
    presented: ((i32, i32), u8),
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    DefWindowProcW(h, m, w, l)
}

impl Toast {
    pub fn new() -> Self {
        let hwnd = unsafe {
            let inst: HINSTANCE = GetModuleHandleW(None).map(Into::into).unwrap_or_default();
            let class = w!("RewindToast");
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst, lpszClassName: class, ..Default::default() });
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                w!("Rewind"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                inst,
                None,
            )
        };
        let hwnd = match hwnd {
            Ok(h) => match unsafe { SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE) } {
                Ok(()) => Some(h),
                Err(error) => {
                    // Don't show the overlay if it cannot be excluded from a clip.
                    crate::error_log::record(
                        "notice",
                        &format!("Could not exclude window from capture: {error}"),
                    );
                    let _ = unsafe { DestroyWindow(h) };
                    None
                }
            },
            Err(error) => {
                crate::error_log::record("notice", &format!("Could not create window: {error}"));
                None
            }
        };
        Self { hwnd, shown: None }
    }

    /// Apply settings and return the next time we need to animate or hide.
    pub(crate) fn update(
        &mut self,
        monitor: Option<&MonitorInfo>,
        mode: NoticeMode,
        corner: Corner,
        ms: u32,
    ) -> Option<Instant> {
        let pending = INBOX.lock().unwrap().take(mode);
        let h = self.hwnd?;
        let bounds = monitor.map_or((0, 0, 1920, 1080), |m| {
            (m.x, m.y, m.width as i32, m.height as i32)
        });
        let hold = show_for(ms);
        if let Some(note) = pending {
            let scale = unsafe { GetDpiForSystem() } as f32 / 96.0;
            let (px, w, ht) = unsafe { render(&note, scale) };
            let size = (w, ht);
            let margin = (24.0 * scale) as i32;
            let (x, y) = position(corner, bounds, size, margin);
            unsafe {
                present(h, x, y, w, ht, &px, 255);
                let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    h,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            let at = Instant::now();
            self.shown = Some(Shown {
                pixels: px,
                size,
                margin,
                at,
                ok: note.ok,
                presented: ((x, y), 255),
            });
            return Some(at + hold);
        }
        let shown = self.shown.as_mut()?;
        let now = Instant::now();
        let (alpha, delay) = notice_phase(now - shown.at, hold);
        if let Some(delay) = delay.filter(|_| allowed(mode, shown.ok)) {
            let (x, y) = position(corner, bounds, shown.size, shown.margin);
            if shown.presented != ((x, y), alpha) {
                let (w, ht) = shown.size;
                unsafe { present(h, x, y, w, ht, &shown.pixels, alpha) };
                shown.presented = ((x, y), alpha);
            }
            Some(now + delay)
        } else {
            unsafe {
                let _ = ShowWindow(h, SW_HIDE);
            }
            self.shown = None;
            None
        }
    }
}

impl Drop for Toast {
    fn drop(&mut self) {
        if let Some(h) = self.hwnd.take() {
            unsafe {
                let _ = DestroyWindow(h);
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn rgb(c: [u8; 3]) -> COLORREF {
    COLORREF(c[0] as u32 | (c[1] as u32) << 8 | (c[2] as u32) << 16)
}

/// Draw the notice with GDI; returns premultiplied BGRA pixels, width, height.
unsafe fn render(n: &Note, scale: f32) -> (Vec<u8>, i32, i32) {
    let s = |v: f32| (v * scale).round() as i32;
    let (w, h) = (s(340.0), s(70.0));
    let screen = GetDC(None);
    let dc = CreateCompatibleDC(screen);
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let mut out = vec![0u8; (w * h * 4) as usize];
    if let Ok(bmp) = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
        let old = SelectObject(dc, bmp);
        let fill = |r: RECT, c: [u8; 3]| {
            let b = CreateSolidBrush(rgb(c));
            FillRect(dc, &r, b);
            let _ = DeleteObject(b);
        };
        let accent = if n.ok { ACCENT } else { REC };
        // Frame, background, and a coloured stripe on the left.
        fill(RECT { left: 0, top: 0, right: w, bottom: h }, EDGE);
        fill(RECT { left: 1, top: 1, right: w - 1, bottom: h - 1 }, BG);
        fill(RECT { left: 1, top: 1, right: 1 + s(5.0), bottom: h - 1 }, accent);
        // A round mark: ● on the left.
        let cx = s(30.0);
        let cy = h / 2;
        let r = s(9.0);
        SetBkMode(dc, TRANSPARENT);
        let font = |px: i32, weight: i32| {
            CreateFontW(-px, 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, CLEARTYPE_QUALITY.0 as u32, 0, w!("Segoe UI"))
        };
        let text = |dc: HDC, x: i32, y: i32, t: &str, c: [u8; 3], f| {
            let old = SelectObject(dc, f);
            SetTextColor(dc, rgb(c));
            let _ = TextOutW(dc, x, y, &wide(t));
            SelectObject(dc, old);
        };
        let title = font(s(17.0), FW_BOLD.0 as i32);
        let detail = font(s(14.0), FW_NORMAL.0 as i32);
        text(dc, s(50.0), s(13.0), &n.title, TEXT, title);
        text(dc, s(50.0), s(38.0), &n.detail, MUTED, detail);
        let _ = DeleteObject(title);
        let _ = DeleteObject(detail);
        std::ptr::copy_nonoverlapping(bits as *const u8, out.as_mut_ptr(), out.len());
        SelectObject(dc, old);
        let _ = DeleteObject(bmp);
        // GDI leaves alpha at 0: make the panel opaque, then draw the mark
        // (a disc in the accent colour) with smooth edges.
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                out[i + 3] = 255;
                let d = (((x - cx) as f32 + 0.5).powi(2) + ((y - cy) as f32 + 0.5).powi(2)).sqrt();
                let a = (r as f32 + 0.5 - d).clamp(0.0, 1.0);
                if a > 0.0 {
                    for (k, c) in [accent[2], accent[1], accent[0]].into_iter().enumerate() {
                        out[i + k] = (c as f32 * a + out[i + k] as f32 * (1.0 - a)) as u8;
                    }
                }
            }
        }
    }
    let _ = DeleteDC(dc);
    ReleaseDC(None, screen);
    (out, w, h)
}

/// Push the picture to the layered window with an overall opacity.
unsafe fn present(h: HWND, x: i32, y: i32, w: i32, ht: i32, px: &[u8], alpha: u8) {
    let screen = GetDC(None);
    let mem = CreateCompatibleDC(screen);
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -ht,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    if let Ok(bmp) = CreateDIBSection(mem, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u8, px.len());
        let old = SelectObject(mem, bmp);
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 };
        let _ = UpdateLayeredWindow(h, screen, Some(&POINT { x, y }), Some(&SIZE { cx: w, cy: ht }), mem, Some(&POINT { x: 0, y: 0 }), COLORREF(0), Some(&blend), ULW_ALPHA);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp);
    }
    let _ = DeleteDC(mem);
    ReleaseDC(None, screen);
}

/// Testing: draw a notice into a PNG (the real window is hidden from capture).
pub fn render_png(
    title: &str,
    detail: &str,
    ok: bool,
    path: &std::path::Path,
) -> Result<(), String> {
    let (px, w, h) = unsafe {
        render(
            &Note {
                title: title.into(),
                detail: detail.into(),
                ok,
            },
            GetDpiForSystem() as f32 / 96.0,
        )
    };
    crate::capture::save_png(&px, w as u32, h as u32, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Corner, NoticeMode};
    use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::WaitForSingleObject;

    #[test]
    fn modes_filter_notices() {
        assert!(allowed(NoticeMode::All, true));
        assert!(allowed(NoticeMode::All, false));
        assert!(!allowed(NoticeMode::Errors, true));
        assert!(allowed(NoticeMode::Errors, false));
        assert!(!allowed(NoticeMode::Off, true));
        assert!(!allowed(NoticeMode::Off, false));
    }

    #[test]
    fn corners_respect_monitor_origin_size_and_margin() {
        let bounds = (-1920, -100, 1920, 1080);
        let size = (340, 70);
        assert_eq!(position(Corner::TopLeft, bounds, size, 24), (-1896, -76));
        assert_eq!(position(Corner::TopRight, bounds, size, 24), (-364, -76));
        assert_eq!(position(Corner::BottomLeft, bounds, size, 24), (-1896, 886));
        assert_eq!(position(Corner::BottomRight, bounds, size, 24), (-364, 886));
    }

    #[test]
    fn duration_yields_one_hold_deadline_then_fade_frames() {
        let hold = show_for(3500);
        assert_eq!(show_for(0), Duration::from_secs(1));
        assert_eq!(show_for(u32::MAX), Duration::from_secs(10));
        let one_sec = Duration::from_secs(1);
        assert_eq!(notice_phase(one_sec, hold), (255, Some(hold - one_sec)));
        assert_eq!(notice_phase(hold, hold), (255, Some(FADE_FRAME)));
        assert_eq!(notice_phase(hold + FADE / 2, hold), (127, Some(FADE_FRAME)));
        assert_eq!(notice_phase(hold + FADE, hold), (0, None));
    }

    #[test]
    fn posting_from_another_thread_signals_the_waiter() {
        let inbox = Mutex::new(Inbox::new());
        let wake = NoticeWake::bind(&inbox).unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(wake.handle(), 0) },
            WAIT_TIMEOUT
        );
        std::thread::scope(|scope| {
            scope.spawn(|| {
                enqueue(
                    &inbox,
                    Note {
                        title: "notice".into(),
                        detail: String::new(),
                        ok: true,
                    },
                )
            });
            assert_eq!(
                unsafe { WaitForSingleObject(wake.handle(), 1000) },
                WAIT_OBJECT_0
            );
        });
        assert_eq!(
            inbox.lock().unwrap().pending.take().unwrap().title,
            "notice"
        );
        assert_eq!(
            unsafe { WaitForSingleObject(wake.handle(), 0) },
            WAIT_TIMEOUT
        );
    }

    #[test]
    fn errors_mode_keeps_the_latest_error_when_success_arrives_before_the_wake() {
        let inbox = Mutex::new(Inbox::new());
        let push = |title: &str, ok| {
            enqueue(
                &inbox,
                Note {
                    title: title.into(),
                    detail: String::new(),
                    ok,
                },
            )
        };
        push("old error", false);
        push("latest error", false);
        push("success", true);
        push("latest success", true);
        assert_eq!(
            inbox
                .lock()
                .unwrap()
                .take(NoticeMode::Errors)
                .unwrap()
                .title,
            "latest error"
        );
        assert!(inbox.lock().unwrap().take(NoticeMode::All).is_none());
        push("error", false);
        push("success", true);
        assert_eq!(
            inbox.lock().unwrap().take(NoticeMode::All).unwrap().title,
            "success"
        );
    }
}
