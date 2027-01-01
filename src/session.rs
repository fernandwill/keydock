use std::sync::atomic::{AtomicBool, Ordering};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND, LPARAM, LRESULT, WPARAM},
        System::RemoteDesktop::{
            NOTIFY_FOR_THIS_SESSION, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION,
            WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK, WTSFreeMemory, WTSINFOEXW,
            WTSQuerySessionInformationW, WTSRegisterSessionNotification, WTSSessionInfoEx,
        },
        UI::{
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::{WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK},
        },
    },
    core::{Error, PWSTR, Result},
};

// Starts true: until watch reads the state, blocking nothing is the safe choice.
// A static, so the input thread can read it even while the main thread is busy.
static LOCKED: AtomicBool = AtomicBool::new(true);

// Set when each step succeeds, so a retry repeats only the steps that failed.
static HOOKED: AtomicBool = AtomicBool::new(false);
static REGISTERED: AtomicBool = AtomicBool::new(false);

// WTSINFOEX level 1 is the one that carries SessionFlags.
const WTS_INFO_LEVEL_1: u32 = 1;

/// Whether the Windows session is locked, or not yet known to be unlocked.
pub fn locked() -> bool {
    LOCKED.load(Ordering::Relaxed)
}

/// Follows the session's lock state through `window`, which must belong to the calling thread.
/// It stays registered until the process exits. Call again after an error: a step that already
/// succeeded is not repeated, so the window is hooked and registered at most once.
pub fn watch(window: HWND) -> Result<()> {
    unsafe {
        if !HOOKED.load(Ordering::Relaxed) {
            SetWindowSubclass(window, Some(on_message), 0, 0).ok()?;
            HOOKED.store(true, Ordering::Relaxed);
        }
        if !REGISTERED.load(Ordering::Relaxed) {
            // Registered before the read: a change after this point is queued for this thread and
            // applied after the read, so it is not lost.
            WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION)?;
            REGISTERED.store(true, Ordering::Relaxed);
        }
    }
    // A failed read keeps the state: locked at startup, or what a notice has said since.
    LOCKED.store(read_locked()?, Ordering::Relaxed);
    Ok(())
}

/// Reads the lock state of the current session from WTSINFOEX.
fn read_locked() -> Result<bool> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0;
    let queried = unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes,
        )
    };
    let flags = queried.and_then(|()| session_flags(buffer, bytes));
    // Freed on every path, so a size or level error does not leak the buffer.
    if !buffer.is_null() {
        unsafe { WTSFreeMemory(buffer.0.cast()) };
    }
    flags.and_then(locked_from_flags)
}

/// Takes SessionFlags out of the buffer after checking its size and level.
fn session_flags(buffer: PWSTR, bytes: u32) -> Result<i32> {
    if buffer.is_null() || (bytes as usize) < size_of::<WTSINFOEXW>() {
        return Err(Error::new(E_FAIL, "session information is too short"));
    }
    let info = unsafe { &*buffer.0.cast::<WTSINFOEXW>() };
    if info.Level != WTS_INFO_LEVEL_1 {
        return Err(Error::new(
            E_FAIL,
            format!("session information has level {}", info.Level),
        ));
    }
    Ok(unsafe { info.Data.WTSInfoExLevel1.SessionFlags })
}

/// Windows 10 and 11 write WTS_SESSIONSTATE_* into SessionFlags.
fn locked_from_flags(flags: i32) -> Result<bool> {
    match flags as u32 {
        WTS_SESSIONSTATE_LOCK => Ok(true),
        WTS_SESSIONSTATE_UNLOCK => Ok(false),
        _ => Err(Error::new(E_FAIL, format!("unknown session state {flags}"))),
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

// Tests that touch LOCKED or the filter statics in interception.rs hold this lock, so they do not race.
#[cfg(test)]
pub(crate) fn lock_state_for_test() -> std::sync::MutexGuard<'static, ()> {
    static STATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
pub(crate) fn set_locked_for_test(locked: bool) {
    LOCKED.store(locked, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{
        Win32::{
            System::RemoteDesktop::WTS_SESSIONSTATE_UNKNOWN,
            UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, HWND_MESSAGE, SendMessageW, WINDOW_EX_STYLE,
                WINDOW_STYLE, WTS_SESSION_LOGON,
            },
        },
        core::w,
    };

    fn session_info(level: u32, flags: i32) -> WTSINFOEXW {
        let mut info = WTSINFOEXW {
            Level: level,
            ..Default::default()
        };
        info.Data.WTSInfoExLevel1.SessionFlags = flags;
        info
    }

    #[test]
    fn locked_from_flags_says_locked_unlocked_or_unknown() {
        assert!(locked_from_flags(WTS_SESSIONSTATE_LOCK as i32).unwrap());
        assert!(!locked_from_flags(WTS_SESSIONSTATE_UNLOCK as i32).unwrap());
        assert!(locked_from_flags(WTS_SESSIONSTATE_UNKNOWN as i32).is_err());
    }

    #[test]
    fn session_flags_needs_a_whole_level_one_record() {
        let full = size_of::<WTSINFOEXW>() as u32;
        let mut info = session_info(WTS_INFO_LEVEL_1, WTS_SESSIONSTATE_LOCK as i32);
        let buffer = PWSTR((&raw mut info).cast());
        assert_eq!(
            session_flags(buffer, full).unwrap(),
            WTS_SESSIONSTATE_LOCK as i32
        );
        assert!(session_flags(buffer, full - 1).is_err(), "a short record");
        let mut other_level = session_info(2, WTS_SESSIONSTATE_LOCK as i32);
        let buffer = PWSTR((&raw mut other_level).cast());
        assert!(
            session_flags(buffer, full).is_err(),
            "only level 1 has flags"
        );
    }

    #[test]
    fn lock_and_unlock_notices_set_the_state_and_other_notices_keep_it() {
        let _state = lock_state_for_test();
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
        // The start state depends on the real session, so only the notices are checked.
        assert!(after(WTS_SESSION_LOCK));
        assert!(after(WTS_SESSION_LOGON), "still locked");
        assert!(!after(WTS_SESSION_UNLOCK));
        unsafe { DestroyWindow(window) }.unwrap();
    }
}
