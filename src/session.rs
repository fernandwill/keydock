use std::sync::atomic::{AtomicBool, Ordering};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification},
        UI::{
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::{WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK},
        },
    },
    core::Result,
};

// A static, so the input thread can read it even while the main thread is busy.
static LOCKED: AtomicBool = AtomicBool::new(false);

/// Whether the Windows session is locked.
pub fn locked() -> bool {
    LOCKED.load(Ordering::Relaxed)
}

/// Follows the session's lock state through `window`, which must belong to the calling thread.
/// It stays registered until the process exits.
pub fn watch(window: HWND) -> Result<()> {
    unsafe {
        SetWindowSubclass(window, Some(on_message), 0, 0).ok()?;
        WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION)
    }
}

unsafe extern "system" fn on_message(
    window: HWND,
    message: u32,
    event: WPARAM,
    detail: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if message == WM_WTSSESSION_CHANGE {
        match event.0 as u32 {
            WTS_SESSION_LOCK => LOCKED.store(true, Ordering::Relaxed),
            WTS_SESSION_UNLOCK => LOCKED.store(false, Ordering::Relaxed),
            _ => {}
        }
    }
    unsafe { DefSubclassProc(window, message, event, detail) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{
        Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE, SendMessageW, WINDOW_EX_STYLE,
            WINDOW_STYLE, WTS_SESSION_LOGON,
        },
        core::w,
    };

    #[test]
    fn lock_and_unlock_notices_set_the_state_and_other_notices_keep_it() {
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                None,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .unwrap();
        // The test sends the notices itself, so a build server that refuses the registration is fine.
        let _ = watch(window);
        let after = |event: u32| {
            let event = Some(WPARAM(event as usize));
            unsafe { SendMessageW(window, WM_WTSSESSION_CHANGE, event, None) };
            locked()
        };
        assert!(!locked());
        assert!(after(WTS_SESSION_LOCK));
        assert!(after(WTS_SESSION_LOGON), "still locked");
        assert!(!after(WTS_SESSION_UNLOCK));
        unsafe { DestroyWindow(window) }.unwrap();
    }
}
