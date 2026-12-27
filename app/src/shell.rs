//! The "shell" thread: owns everything that needs a Windows message loop —
//! global hotkeys, the tray icon and the crosshair overlay — and keeps them in
//! step with the settings. The terminal UI runs on the main thread.

use crate::controller::{Action, Controller, Hotkeys, QUIT};
use crate::notify::{NoticeWake, Toast};
use crate::overlay::Overlay;
use crate::tray;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, WAIT_FAILED, WAIT_OBJECT_0};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, IsIconic, IsWindowVisible, MsgWaitForMultipleObjectsEx, PeekMessageW,
    TranslateMessage, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, WM_QUIT,
};

/// Hotkeys that could not be registered, with the reason (shown in the UI).
pub type Failed = Arc<Mutex<HashMap<Action, String>>>;

fn maintenance_interval(console_visible: bool) -> Duration {
    Duration::from_millis(if console_visible { 50 } else { 250 })
}

fn wait_ms(now: Instant, maintenance: Instant, toast: Option<Instant>) -> u32 {
    let deadline = maintenance.min(toast.unwrap_or(maintenance));
    // Round up: sub-millisecond time left should not cause a zero-timeout spin.
    deadline
        .saturating_duration_since(now)
        .as_nanos()
        .div_ceil(1_000_000) as u32
}

fn pump_messages() {
    unsafe {
        let mut msg = MSG::default();
        while !QUIT.load(Ordering::Relaxed)
            && PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool()
        {
            if msg.message == WM_QUIT {
                QUIT.store(true, Ordering::SeqCst);
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

pub fn start(ctrl: Arc<Controller>, console: isize, failed: Failed) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut wake = NoticeWake::new()
            .map_err(|error| {
                crate::error_log::record(
                    "shell",
                    &format!("Could not create notice wake event: {error}"),
                );
            })
            .ok();
        let mut hotkeys = Hotkeys::new(ctrl.clone());
        tray::install(ctrl.clone(), console);
        let mut overlay = Overlay::new();
        let mut toast = Toast::new();
        let console = HWND(console as *mut _);
        let mut maintenance = Instant::now();
        let mut next_top = maintenance + Duration::from_secs(1);
        let mut toast_at = None;
        let mut notice_pending = false;
        let mut hotkey_state = None;
        let mut crosshair_state = None;
        let mut recording = None;
        let mut wait_failed = false;
        loop {
            pump_messages();
            if QUIT.load(Ordering::Relaxed) {
                break;
            }

            let now = Instant::now();
            let maintain = now >= maintenance;
            if maintain || notice_pending || toast_at.is_some_and(|at| now >= at) {
                // Pull current notice settings even for a wake between maintenance ticks.
                // Only clone Settings when one of the Win32 consumers actually needs it.
                let (notice, changed) = {
                    let s = ctrl.settings.lock().unwrap();
                    let changed = if maintain {
                        let keys = [s.hk_save, s.hk_toggle, s.hk_crosshair];
                        let crosshair = s.crosshair_enabled.then_some((
                            s.monitor,
                            s.crosshair_kind,
                            s.crosshair_size,
                            s.crosshair_thickness,
                            s.crosshair_color,
                        ));
                        let keys_changed = hotkey_state.replace(keys) != Some(keys);
                        let crosshair_changed = crosshair_state != crosshair;
                        crosshair_state = crosshair;
                        (keys_changed || crosshair_changed)
                            .then(|| (s.clone(), keys_changed, crosshair_changed))
                    } else {
                        None
                    };
                    (
                        (s.monitor, s.notices, s.notice_corner, s.notice_ms),
                        changed,
                    )
                };
                let (monitor, mode, corner, ms) = notice;
                let monitor = ctrl.monitors.get(monitor).or(ctrl.monitors.first());
                toast_at = toast.update(monitor, mode, corner, ms);
                if let Some((s, keys_changed, crosshair_changed)) = changed {
                    if keys_changed {
                        hotkeys.sync(&s);
                        let mut failed = failed.lock().unwrap();
                        if *failed != hotkeys.failed {
                            failed.clone_from(&hotkeys.failed);
                        }
                    }
                    if crosshair_changed {
                        overlay.update(&s, &ctrl.monitors);
                    }
                }
            }
            if maintain {
                if now >= next_top {
                    next_top = now + Duration::from_secs(1);
                    if crosshair_state.is_some() {
                        overlay.keep_on_top();
                    }
                }
                // Don't stall message dispatch while the controller stops/restarts capture.
                let active = ctrl
                    .pipeline
                    .try_lock()
                    .ok()
                    .map(|pipeline| pipeline.is_some());
                if let Some(active) = active {
                    if recording.replace(active) != Some(active) {
                        tray::refresh(active);
                    }
                }
                // IsIconic may remain true after SW_HIDE; don't hide it a second time.
                let mut visible =
                    !console.0.is_null() && unsafe { IsWindowVisible(console).as_bool() };
                if visible && unsafe { IsIconic(console).as_bool() } {
                    tray::hide(console.0 as isize);
                    visible = false;
                }
                maintenance = Instant::now() + maintenance_interval(visible);
            }
            if QUIT.load(Ordering::Relaxed) {
                break;
            }
            let ms = wait_ms(Instant::now(), maintenance, toast_at);
            let handles = wake.as_ref().map(|wake| [wake.handle()]);
            let result = unsafe {
                MsgWaitForMultipleObjectsEx(
                    handles.as_ref().map(|h| h.as_slice()),
                    ms,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            notice_pending = wake.is_some() && result == WAIT_OBJECT_0;
            if result == WAIT_FAILED {
                if !wait_failed {
                    let error = windows::core::Error::from_win32();
                    crate::error_log::record("shell", &format!("Message wait failed: {error}"));
                    wait_failed = true;
                }
                if wake.take().is_none() {
                    std::thread::sleep(Duration::from_millis(ms.into()));
                }
            }
        }
        tray::remove();
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_wait_is_longer_than_visible_or_animating_wait() {
        let now = Instant::now();
        let idle = now + maintenance_interval(false);
        let visible = now + maintenance_interval(true);
        let frame = now + Duration::from_millis(32);
        assert!(wait_ms(now, idle, None) >= 200);
        assert_eq!(wait_ms(now, visible, None), 50);
        assert_eq!(wait_ms(now, idle, Some(frame)), 32);
        assert_eq!(wait_ms(now, visible, Some(idle)), 50);
    }

    #[test]
    fn expired_deadlines_do_not_delay_messages_and_fractional_waits_do_not_spin() {
        let now = Instant::now();
        let expired = now - Duration::from_millis(1);
        assert_eq!(wait_ms(now, expired, None), 0);
        assert_eq!(wait_ms(now, now + Duration::from_micros(1100), None), 2);
    }
}
