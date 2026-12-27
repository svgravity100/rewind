//! Tray icon: the console window hides here, the buffer keeps recording.
//! Menu: open, save replay, toggle buffer, toggle crosshair, open folder, quit.
//!
//! Lives on the shell thread (see `shell.rs`), which pumps its messages.

use crate::controller::{Action, Controller, QUIT};
use crate::util;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible, SetForegroundWindow, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW};

thread_local! {
    // TrayIcon is not Send; it stays on the shell thread, where its events arrive too.
    static TRAY: RefCell<Option<(TrayIcon, bool)>> = const { RefCell::new(None) };
}

static READY: AtomicBool = AtomicBool::new(false);

fn show_at_start(to_tray: bool, installed: bool) -> bool {
    !to_tray || !installed
}

pub fn startup(hwnd: isize, to_tray: bool, installed: bool) {
    READY.store(installed, Ordering::Release);
    if show_at_start(to_tray, installed) {
        show(hwnd);
    } else {
        hide(hwnd);
    }
}

pub fn maintain_window(hwnd: isize) -> bool {
    let window = HWND(hwnd as *mut _);
    // SAFETY: the caller passes only its own console. A hidden minimized
    // window can remain iconic, so check visibility before hiding again.
    unsafe {
        if hwnd == 0 || !IsWindowVisible(window).as_bool() {
            return false;
        }
        if IsIconic(window).as_bool() {
            hide(hwnd);
            return false;
        }
    }
    true
}

/// Is the window on screen (not hidden to the tray, not minimised)?
pub fn is_visible(hwnd: isize) -> bool {
    unsafe { IsWindowVisible(HWND(hwnd as *mut _)).as_bool() && !IsIconic(HWND(hwnd as *mut _)).as_bool() }
}

pub fn hide_on_launch(hwnd: isize) {
    if hwnd != 0 {
        // SAFETY: hwnd is a private console verified by console::owned_window.
        unsafe {
            let _ = ShowWindow(HWND(hwnd as *mut _), SW_HIDE);
        }
    }
}

pub fn hide(hwnd: isize) {
    if READY.load(Ordering::Acquire) {
        hide_on_launch(hwnd);
    }
}

pub fn show(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let h = HWND(hwnd as *mut _);
    unsafe {
        // STARTF_USESHOWWINDOW can override the first SW_SHOW with SW_HIDE.
        // SW_RESTORE also restores a window hidden while it was minimized.
        let _ = ShowWindow(h, SW_SHOW);
        if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
        let _ = SetForegroundWindow(h);
    }
}

/// Create the tray icon on the current (message-pumping) thread.
pub fn install(ctrl: Arc<Controller>, hwnd: isize) -> bool {
    let menu = Menu::new();
    let open = MenuItem::new("Открыть", true, None);
    let save = MenuItem::new("Сохранить повтор", true, None);
    let toggle = MenuItem::new("Вкл / выкл буфер", true, None);
    let cross = MenuItem::new("Вкл / выкл прицел", true, None);
    let folder = MenuItem::new("Открыть папку", true, None);
    let quit = MenuItem::new("Выход", true, None);
    let _ = menu.append_items(&[
        &open,
        &PredefinedMenuItem::separator(),
        &save,
        &toggle,
        &cross,
        &folder,
        &PredefinedMenuItem::separator(),
        &quit,
    ]);
    let ids = [open.id().clone(), save.id().clone(), toggle.id().clone(), cross.id().clone(), folder.id().clone(), quit.id().clone()];

    let recording = ctrl.pipeline.lock().unwrap().is_some();
    let Some(image) = icon(recording) else {
        return false;
    };
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip(tooltip(recording))
        .with_icon(image)
        .build();
    let tray = match tray {
        Ok(tray) => tray,
        Err(e) => {
            crate::error_log::record("tray", &format!("Не удалось создать значок: {e}"));
            return false;
        }
    };
    TRAY.with(|t| *t.borrow_mut() = Some((tray, recording)));

    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
            show(hwnd);
        }
    }));

    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        let [open, save, toggle, cross, folder, quit] = &ids;
        if e.id == *open {
            show(hwnd);
        } else if e.id == *save {
            ctrl.run(Action::SaveReplay);
        } else if e.id == *toggle {
            ctrl.run(Action::ToggleReplay);
        } else if e.id == *cross {
            ctrl.run(Action::ToggleCrosshair);
        } else if e.id == *folder {
            let dir = ctrl.settings.lock().unwrap().output_dir.clone();
            let _ = std::fs::create_dir_all(&dir);
            util::open_path(&dir);
        } else if e.id == *quit {
            QUIT.store(true, Ordering::SeqCst);
        }
    }));
    true
}

/// Recolour the icon when recording starts or stops.
pub fn refresh(recording: bool) {
    TRAY.with(|t| {
        if let Some((tray, shown)) = t.borrow_mut().as_mut() {
            if *shown != recording {
                if let Some(image) = icon(recording) {
                    if tray.set_icon(Some(image)).is_ok() {
                        *shown = recording;
                    }
                }
            }
            let _ = tray.set_tooltip(Some(tooltip(recording)));
        }
    });
}

/// Remove the icon (so no ghost stays in the tray after exit).
pub fn remove() {
    READY.store(false, Ordering::Release);
    TRAY.with(|t| t.borrow_mut().take());
}

fn tooltip(recording: bool) -> &'static str {
    if recording {
        "Rewind — буфер пишется"
    } else {
        "Rewind — буфер выключен"
    }
}

/// The app icon; the dot is red while recording.
fn icon(recording: bool) -> Option<Icon> {
    let dot = if recording { crate::icon::DOT_REC } else { crate::icon::DOT_IDLE };
    icon_from_rgba(crate::icon::render(32, dot))
        .inspect_err(|e| crate::error_log::record("tray", &format!("Ошибка значка: {e}")))
        .ok()
}

fn icon_from_rgba(pixels: Vec<u8>) -> Result<Icon, tray_icon::BadIcon> {
    Icon::from_rgba(pixels, 32, 32)
}

#[test]
fn icon_creation_failure_does_not_abort_window_startup() {
    let image = icon_from_rgba(vec![0; 3]);
    assert!(image.is_err());
    assert!(show_at_start(true, image.is_ok()));
}

#[test]
fn tray_start_requires_a_way_back() {
    assert!(!show_at_start(true, true));
    assert!(show_at_start(true, false));
    assert!(show_at_start(false, true));
    assert!(show_at_start(false, false));
}

#[cfg(test)]
pub(crate) fn probe_window(hwnd: isize) {
    use windows::Win32::UI::WindowsAndMessaging::SW_MINIMIZE;
    let window = HWND(hwnd as *mut _);
    // SAFETY: this test process has a private console and no recorder.
    let visible = || unsafe { IsWindowVisible(window).as_bool() };
    assert!(!visible());
    if std::env::var_os("REWIND_TEST_SHOW_WINDOW").is_none() {
        return;
    }
    startup(hwnd, true, false);
    assert!(is_visible(hwnd));
    hide(hwnd);
    assert!(visible(), "no tray means Esc must not strand the user");
    startup(hwnd, true, true);
    assert!(!visible());
    show(hwnd);
    assert!(is_visible(hwnd));
    // SAFETY: the target is our own isolated console.
    unsafe {
        let _ = ShowWindow(window, SW_MINIMIZE);
    }
    assert!(unsafe { IsIconic(window).as_bool() });
    assert!(!maintain_window(hwnd));
    assert!(!visible());
    show(hwnd);
    assert!(is_visible(hwnd));
    crate::tui::probe_escape(hwnd);
    assert!(!visible());
}
