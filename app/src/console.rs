//! A Terminal tab has no independently hideable taskbar window. A new
//! console started hidden avoids Windows' visible-console handoff to Terminal.
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
use windows::Win32::System::Threading::{
    CreateProcessW, CREATE_NEW_CONSOLE, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, SW_HIDE};

pub const CHILD: &str = "--rewind-console";

fn owned(class: &str, clients: u32) -> bool {
    clients == 1 && class == "ConsoleWindowClass"
}

pub fn owned_window() -> Option<isize> {
    let mut clients = [0; 2];
    let mut name = [0; 64];
    // SAFETY: the handle belongs to the calling console; both output slices
    // live through the synchronous calls. Fail closed on missing information.
    unsafe {
        let hwnd = GetConsoleWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let len = GetClassNameW(hwnd, &mut name) as usize;
        let count = GetConsoleProcessList(&mut clients);
        owned(&String::from_utf16_lossy(&name[..len]), count).then_some(hwnd.0 as isize)
    }
}

pub fn relaunch(has_window: bool, child: bool) -> bool {
    !has_window && !child
}

pub fn spawn_owned(to_tray: bool) -> io::Result<()> {
    let tray = if to_tray { " --tray" } else { "" };
    spawn_hidden(&format!("{CHILD}{tray}")).map(drop)
}

fn spawn_hidden(flags: &str) -> io::Result<OwnedHandle> {
    let path = std::env::current_exe()?;
    let exe: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // Only fixed, internal switches are passed. No inherited console handles
    // or environment recursion guard: the new process owns its input/output.
    let mut cmd: Vec<u16> = [b'"' as u16]
        .into_iter()
        .chain(path.as_os_str().encode_wide())
        .chain("\" ".encode_utf16())
        .chain(flags.encode_utf16())
        .chain([0])
        .collect();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_HIDE.0 as u16,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: both UTF-16 buffers are terminated and live across the call.
    // CreateProcessW may modify cmd. Each successful handle is closed once.
    unsafe {
        CreateProcessW(
            PCWSTR(exe.as_ptr()),
            PWSTR(cmd.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_NEW_CONSOLE,
            None,
            None,
            &startup,
            &mut process,
        )
        .map_err(io::Error::from)?;
        let _ = CloseHandle(process.hThread);
        Ok(OwnedHandle::from_raw_handle(process.hProcess.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_private_classic_console_can_be_hidden() {
        assert!(!owned("PseudoConsoleWindow", 1));
        assert!(!owned("ConsoleWindowClass", 2));
        assert!(!owned("ConsoleWindowClass", 0));
        assert!(!owned("", 1));
        assert!(!owned("CASCADIA_HOSTING_WINDOW_CLASS", 1));
        assert!(owned("ConsoleWindowClass", 1));
    }

    #[test]
    fn relaunch_at_most_once() {
        assert!(relaunch(false, false));
        assert!(!relaunch(false, true));
        assert!(!relaunch(true, false));
        assert!(!relaunch(true, true));
    }

    // The test executable, not the installed recorder, owns this window.
    #[test]
    fn private_console_round_trip() {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
        const MARKER: &str = "--skip=rewind-console-probe";
        if std::env::args().any(|a| a == MARKER) {
            let hwnd = owned_window().expect("expected an independent classic window");
            crate::tray::probe_window(hwnd);
            return;
        }
        let process = spawn_hidden(&format!(
            "--exact console::tests::private_console_round_trip {MARKER}"
        ))
        .unwrap();
        let handle = HANDLE(process.as_raw_handle());
        let mut code = 1;
        // SAFETY: process owns the handle until both calls have returned.
        unsafe {
            assert_eq!(WaitForSingleObject(handle, 15000), WAIT_OBJECT_0);
            GetExitCodeProcess(handle, &mut code).unwrap();
        }
        assert_eq!(code, 0, "private console child failed");
    }
}
