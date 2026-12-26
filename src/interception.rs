use crate::session;
use std::{
    collections::HashSet,
    ffi::c_void,
    fmt,
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{ERROR_MOD_NOT_FOUND, FreeLibrary, HMODULE},
        System::LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LoadLibraryExW,
        },
    },
    core::{Error, PCSTR, w},
};

// Interception numbers keyboards 1 to 10 (INTERCEPTION_KEYBOARD(0..10)).
const KEYBOARD_DEVICES: std::ops::RangeInclusive<i32> = 1..=10;
// Interception's own samples use 500 wide characters for a hardware ID.
const HARDWARE_ID_UNITS: usize = 512;
const FILTER_NONE: u16 = 0x0000;
const FILTER_KEY_ALL: u16 = 0xFFFF;
const KEY_UP: u16 = 0x01;
// Scan codes. The left and right Ctrl share one, and so do the left and right Alt. K is the key at
// K's place on a QWERTY keyboard.
const SCAN_CTRL: u16 = 0x1D;
const SCAN_ALT: u16 = 0x38;
const SCAN_K: u16 = 0x25;
// Ample for a scan, which takes a few milliseconds plus at most one wait of POLL_MS.
const SCAN_TIMEOUT: Duration = Duration::from_secs(2);
// While blocking, how long the input thread waits for a key before it checks for a new device set.
const POLL_MS: u32 = 50;

type Proc = unsafe extern "system" fn() -> isize;
type CreateContext = unsafe extern "C" fn() -> *mut c_void;
type DestroyContext = unsafe extern "C" fn(*mut c_void);
type GetHardwareId = unsafe extern "C" fn(*mut c_void, i32, *mut c_void, u32) -> u32;
type Predicate = extern "C" fn(i32) -> i32;
type SetFilter = unsafe extern "C" fn(*mut c_void, Predicate, u16);
type Wait = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type Receive = unsafe extern "C" fn(*mut c_void, i32, *mut KeyStroke, u32) -> i32;
type Send = unsafe extern "C" fn(*mut c_void, i32, *const KeyStroke, u32) -> i32;

/// A set of Interception devices: bit n stands for device n.
pub type Devices = u32;

pub fn device_bit(device: i32) -> Devices {
    1 << device
}

// interception_set_filter's predicate takes no user data, so the device set travels in a static.
// Only the input thread sets filters, so nothing races on it.
static FILTER_DEVICES: AtomicU32 = AtomicU32::new(0);

extern "C" fn in_filter_devices(device: i32) -> i32 {
    KEYBOARD_DEVICES.contains(&device) as i32
        & (FILTER_DEVICES.load(Ordering::Relaxed) >> device) as i32
        & 1
}

/// Interception's InterceptionKeyStroke.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KeyStroke {
    code: u16,
    state: u16,
    information: u32,
}

pub enum ScanError {
    Load(Error),
    MissingFunction(&'static str),
    DriverUnavailable,
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Load(error) if error.code() == ERROR_MOD_NOT_FOUND.to_hresult() => {
                write!(f, "interception.dll not found next to keydock.exe")
            }
            Self::Load(error) => write!(f, "interception.dll could not load: {}", error.message()),
            Self::MissingFunction(name) => write!(f, "interception.dll has no {name}"),
            Self::DriverUnavailable => write!(
                f,
                "Interception driver not available (not installed, or Windows not restarted after the install)"
            ),
        }
    }
}

struct Library(HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        // Nothing useful can happen if unloading fails; keydock no longer calls into the DLL.
        let _ = unsafe { FreeLibrary(self.0) };
    }
}

impl Library {
    /// `name` must end with a NUL.
    fn function(&self, name: &'static str) -> Result<Proc, ScanError> {
        unsafe { GetProcAddress(self.0, PCSTR(name.as_ptr())) }
            .ok_or(ScanError::MissingFunction(name.trim_end_matches('\0')))
    }
}

/// Closed when dropped, also on a panic. Closing it also clears every filter it set.
struct Context {
    raw: *mut c_void,
    destroy: DestroyContext,
}

impl Drop for Context {
    fn drop(&mut self) {
        unsafe { (self.destroy)(self.raw) };
    }
}

#[derive(Clone, PartialEq)]
pub struct Keyboard {
    pub device: i32,
    /// The first hardware ID.
    pub id: String,
}

/// keydock's only connection to the driver. Each connection registers its own wake-up events,
/// so a second one could take keys meant for the first.
pub struct Driver {
    // Fields drop in order: the context closes before the DLL unloads.
    context: Context,
    _library: Library,
    get_hardware_id: GetHardwareId,
    set_filter: SetFilter,
    wait: Wait,
    receive: Receive,
    send: Send,
}

// Safe: the context is a heap block of handles that any thread may use, and keydock uses a Driver
// from one thread at a time (the main thread for the scan, then only the input thread).
unsafe impl std::marker::Send for Driver {}

impl Driver {
    pub fn open() -> Result<Self, ScanError> {
        // Only keydock's own folder: the current folder and PATH could hold a planted DLL.
        let library = Library(
            unsafe {
                LoadLibraryExW(
                    w!("interception.dll"),
                    None,
                    LOAD_LIBRARY_SEARCH_APPLICATION_DIR,
                )
            }
            .map_err(ScanError::Load)?,
        );
        // Safe: these are the Interception 1.0.1 signatures (x64 has a single calling convention).
        // The DLL exports no version, and the LGPL lets users swap the file, so a hash pin is not allowed.
        unsafe {
            let create = std::mem::transmute::<Proc, CreateContext>(
                library.function("interception_create_context\0")?,
            );
            let destroy = std::mem::transmute::<Proc, DestroyContext>(
                library.function("interception_destroy_context\0")?,
            );
            let get_hardware_id = std::mem::transmute::<Proc, GetHardwareId>(
                library.function("interception_get_hardware_id\0")?,
            );
            let set_filter = std::mem::transmute::<Proc, SetFilter>(
                library.function("interception_set_filter\0")?,
            );
            let wait = std::mem::transmute::<Proc, Wait>(
                library.function("interception_wait_with_timeout\0")?,
            );
            let receive =
                std::mem::transmute::<Proc, Receive>(library.function("interception_receive\0")?);
            let send = std::mem::transmute::<Proc, Send>(library.function("interception_send\0")?);
            let raw = create();
            if raw.is_null() {
                return Err(ScanError::DriverUnavailable);
            }
            Ok(Self {
                context: Context { raw, destroy },
                _library: library,
                get_hardware_id,
                set_filter,
                wait,
                receive,
                send,
            })
        }
    }

    /// Every connected keyboard. Changes no filter, so input is unchanged.
    pub fn keyboards(&self) -> Vec<Keyboard> {
        let mut keyboards = Vec::new();
        let mut buffer = [0u16; HARDWARE_ID_UNITS];
        for device in KEYBOARD_DEVICES {
            let bytes = unsafe {
                (self.get_hardware_id)(
                    self.context.raw,
                    device,
                    buffer.as_mut_ptr().cast(),
                    size_of_val(&buffer) as u32,
                )
            };
            // An empty slot or an ID longer than the buffer returns 0 bytes.
            if let Some(id) = hardware_ids(&buffer, bytes).into_iter().next() {
                keyboards.push(Keyboard { device, id });
            }
        }
        keyboards
    }

    fn set_filter(&self, devices: Devices, filter: u16) {
        if devices == 0 {
            return;
        }
        FILTER_DEVICES.store(devices, Ordering::Relaxed);
        unsafe { (self.set_filter)(self.context.raw, in_filter_devices, filter) };
    }

    /// The device with a key waiting, or `None` after `POLL_MS`.
    fn wait(&self) -> Option<i32> {
        let device = unsafe { (self.wait)(self.context.raw, POLL_MS) };
        (device > 0).then_some(device)
    }

    fn receive(&self, device: i32) -> Option<KeyStroke> {
        let mut stroke = KeyStroke::default();
        let count = unsafe { (self.receive)(self.context.raw, device, &mut stroke, 1) };
        (count > 0).then_some(stroke)
    }

    fn send(&self, device: i32, stroke: &KeyStroke) {
        // A lost key-up only leaves a key down until it is pressed again; nothing to recover here.
        unsafe { (self.send)(self.context.raw, device, stroke, 1) };
    }
}

enum Request {
    Block(Devices),
    Scan(Sender<Vec<Keyboard>>),
}

/// The input thread. It owns the driver, blocks the devices in the last set it was sent, and
/// scans for keyboards on request.
pub struct Blocker {
    requests: Option<Sender<Request>>,
    thread: Option<JoinHandle<()>>,
}

impl Blocker {
    /// First clears any filter left on `built_in`, so keydock always starts with it working.
    /// `unblocked` runs after Ctrl+Alt+K on a blocked keyboard ended the block. `stopped` runs when
    /// the thread ends, also after a panic.
    pub fn spawn(
        driver: Driver,
        built_in: Devices,
        unblocked: impl Fn() + std::marker::Send + 'static,
        stopped: impl Fn() + std::marker::Send + 'static,
    ) -> Self {
        let (sender, requests) = mpsc::channel();
        let thread = thread::spawn(move || {
            let _stopped = OnDrop(stopped);
            block_loop(&driver, built_in, &requests, unblocked);
        });
        Self {
            requests: Some(sender),
            thread: Some(thread),
        }
    }

    pub fn block(&self, devices: Devices) {
        if let Some(requests) = &self.requests {
            // Fails only if the thread panicked; its driver closed then, which cleared the filters.
            let _ = requests.send(Request::Block(devices));
        }
    }

    /// Every connected keyboard, or `None` if the input thread has stopped.
    pub fn keyboards(&self) -> Option<Vec<Keyboard>> {
        let (reply, keyboards) = mpsc::channel();
        self.requests.as_ref()?.send(Request::Scan(reply)).ok()?;
        keyboards.recv_timeout(SCAN_TIMEOUT).ok()
    }

    pub fn stopped(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

struct OnDrop<F: Fn()>(F);

impl<F: Fn()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

impl Drop for Blocker {
    fn drop(&mut self) {
        // Closing the channel tells the thread to clear its filters and stop.
        self.requests = None;
        if let Some(thread) = self.thread.take() {
            // A panic in the thread already closed its driver; there is nothing left to undo.
            let _ = thread.join();
        }
    }
}

fn block_loop(
    driver: &Driver,
    built_in: Devices,
    requests: &Receiver<Request>,
    unblocked: impl Fn(),
) {
    driver.set_filter(built_in, FILTER_NONE);
    let mut blocked: Devices = 0;
    let mut keys = Keys::default();
    loop {
        // With nothing filtered no key can arrive, so the thread sleeps until the next request.
        // While blocking it must poll: the driver's wait cannot be woken by a request.
        let request = if blocked == 0 {
            requests.recv().map_err(|_| TryRecvError::Disconnected)
        } else {
            requests.try_recv()
        };
        match request {
            Ok(Request::Scan(reply)) => {
                // The caller gave up after SCAN_TIMEOUT if this fails; nothing to do.
                let _ = reply.send(driver.keyboards());
                continue;
            }
            Ok(Request::Block(devices)) => {
                // Rescans send the same set again; only a new set starts a new block.
                if devices != blocked {
                    keys = Keys::default();
                }
                driver.set_filter(blocked & !devices, FILTER_NONE);
                driver.set_filter(devices, FILTER_KEY_ALL);
                blocked = devices;
                continue;
            }
            Err(TryRecvError::Disconnected) => {
                driver.set_filter(blocked, FILTER_NONE);
                return;
            }
            Err(TryRecvError::Empty) => {}
        }
        let Some(device) = driver.wait() else {
            continue;
        };
        let Some(stroke) = driver.receive(device) else {
            continue;
        };
        // The sign-in screen has no tray menu to unblock from, so a locked PC blocks nothing.
        if session::locked() {
            keys = Keys::default();
            driver.send(device, &stroke);
            continue;
        }
        if passes(blocked, &mut keys.released, device, &stroke) {
            driver.send(device, &stroke);
        }
        if keys.unblock_chord(&stroke) {
            // Here and not on the main thread, which does not answer while the tray menu is open.
            driver.set_filter(blocked, FILTER_NONE);
            blocked = 0;
            unblocked();
        }
    }
}

/// What the input thread remembers about the keys of the current block.
#[derive(Default)]
struct Keys {
    /// The keys whose first key-up passed.
    released: HashSet<Key>,
    ctrl: bool,
    alt: bool,
    /// K went down while Ctrl and Alt were down.
    armed: bool,
}

impl Keys {
    /// Whether `stroke` completes Ctrl+Alt+K. The release of K completes it: a K that is still down
    /// would repeat into Windows once the keyboard is unblocked.
    fn unblock_chord(&mut self, stroke: &KeyStroke) -> bool {
        let down = stroke.state & KEY_UP == 0;
        match stroke.code {
            SCAN_CTRL => self.ctrl = down,
            SCAN_ALT => self.alt = down,
            SCAN_K if down => self.armed |= self.ctrl && self.alt,
            SCAN_K => return std::mem::take(&mut self.armed),
            _ => {}
        }
        false
    }
}

/// A key of a blocked device: device, scan code, and the state bits that tell extended keys apart.
type Key = (i32, u16, u16);

/// The first key-up of each key passes, so a key held down when blocking starts is not left down
/// in Windows. Later ones do not: Windows keeps one key state for all keyboards, so they would
/// release a key that the user holds on another keyboard. `released` holds the keys that passed.
fn passes(blocked: Devices, released: &mut HashSet<Key>, device: i32, stroke: &KeyStroke) -> bool {
    blocked & device_bit(device) == 0
        || stroke.state & KEY_UP != 0
            && released.insert((device, stroke.code, stroke.state & !KEY_UP))
}

/// Turns a REG_MULTI_SZ buffer of `bytes` length into its strings.
pub fn hardware_ids(buffer: &[u16], bytes: u32) -> Vec<String> {
    let units = (bytes as usize / 2).min(buffer.len());
    buffer[..units]
        .split(|&unit| unit == 0)
        .filter(|id| !id.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// `VID:PID` in upper case from USB (`VID_046D&PID_C52B`) and Bluetooth (`VID&0002046d_PID&b342`) IDs.
pub fn vid_pid(id: &str) -> Option<String> {
    let id = id.to_ascii_uppercase();
    let vid = hex_after(&id, ["VID_", "VID&"])?;
    let pid = hex_after(&id, ["PID_", "PID&"])?;
    if vid.len() < 4 || pid.len() < 4 {
        return None;
    }
    // Bluetooth puts the VID source before the VID (`0002046D`), so the VID is the last 4 digits.
    Some(format!("{}:{}", &vid[vid.len() - 4..], &pid[..4]))
}

/// The hex digits right after the first marker found.
fn hex_after<'a>(id: &'a str, markers: [&str; 2]) -> Option<&'a str> {
    let start = markers
        .iter()
        .find_map(|marker| id.find(marker).map(|index| index + marker.len()))?;
    let rest = &id[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_hexdigit())
        .unwrap_or(rest.len());
    Some(&rest[..end])
}

/// Windows menus read `&` as a mnemonic marker.
pub fn menu_text(text: &str) -> String {
    text.replace('&', "&&")
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_E0: u16 = 0x02;

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn hardware_ids_split_the_multi_string_and_stop_at_the_reported_length() {
        let mut buffer = utf16("ACPI\\VEN_PNP&DEV_0303\0*PNP0303\0\0");
        let bytes = (buffer.len() * 2) as u32;
        buffer.extend(utf16("stale\0"));
        assert_eq!(
            hardware_ids(&buffer, bytes),
            ids(&["ACPI\\VEN_PNP&DEV_0303", "*PNP0303"])
        );
    }

    #[test]
    fn hardware_ids_ignore_a_length_past_the_buffer() {
        let buffer = utf16("ACPI\\PNP0303");
        assert_eq!(hardware_ids(&buffer, 4096), ids(&["ACPI\\PNP0303"]));
    }

    #[test]
    fn only_listed_devices_pass_the_filter_predicate() {
        FILTER_DEVICES.store(device_bit(2) | device_bit(5), Ordering::Relaxed);
        let passed: Vec<i32> = (0..=20).filter(|&d| in_filter_devices(d) == 1).collect();
        assert_eq!(passed, [2, 5]);
        FILTER_DEVICES.store(0, Ordering::Relaxed);
    }

    #[test]
    fn a_blocked_device_passes_only_the_first_key_up_of_each_key() {
        const NUMPAD_8: u16 = 0x48;
        let mut released = HashSet::new();
        let mut passes = |device, state| {
            let stroke = KeyStroke {
                code: NUMPAD_8,
                state,
                information: 0,
            };
            passes(device_bit(2), &mut released, device, &stroke)
        };
        assert!(!passes(2, 0));
        assert!(!passes(2, KEY_E0));
        assert!(passes(2, KEY_UP));
        assert!(passes(2, KEY_E0 | KEY_UP), "the up arrow is another key");
        assert!(!passes(2, KEY_UP), "would release the other keyboard's key");
        assert!(!passes(2, KEY_E0 | KEY_UP));
        assert!(passes(3, 0), "device not blocked");
        assert!(passes(3, KEY_UP) && passes(3, KEY_UP));
    }

    /// The positions of the strokes (scan code, state) that complete the unblock chord.
    fn chords(strokes: &[(u16, u16)]) -> Vec<usize> {
        let mut keys = Keys::default();
        let mut completed = Vec::new();
        for (index, &(code, state)) in strokes.iter().enumerate() {
            let stroke = KeyStroke {
                code,
                state,
                information: 0,
            };
            if keys.unblock_chord(&stroke) {
                completed.push(index);
            }
        }
        completed
    }

    #[test]
    fn ctrl_alt_k_completes_when_k_is_released() {
        let (ctrl, alt, k) = ((SCAN_CTRL, 0), (SCAN_ALT, 0), (SCAN_K, 0));
        let (ctrl_up, alt_up, k_up) = ((SCAN_CTRL, KEY_UP), (SCAN_ALT, KEY_UP), (SCAN_K, KEY_UP));
        assert_eq!(chords(&[ctrl, alt, k, k, k, k_up]), [5], "K repeats");
        assert_eq!(chords(&[alt, ctrl, k, k_up, k_up]), [3], "only once");
        assert_eq!(
            chords(&[ctrl, alt, k, ctrl_up, alt_up, k, k_up]),
            [6],
            "Ctrl and Alt may go up before K"
        );
        let (right_ctrl, right_alt) = ((SCAN_CTRL, KEY_E0), (SCAN_ALT, KEY_E0));
        assert_eq!(chords(&[right_ctrl, right_alt, k, k_up]), [3]);
    }

    #[test]
    fn k_without_both_ctrl_and_alt_down_is_not_the_chord() {
        let (ctrl, alt, k) = ((SCAN_CTRL, 0), (SCAN_ALT, 0), (SCAN_K, 0));
        let (ctrl_up, k_up) = ((SCAN_CTRL, KEY_UP), (SCAN_K, KEY_UP));
        assert_eq!(chords(&[k, k_up]), []);
        assert_eq!(chords(&[ctrl, k, k_up]), []);
        assert_eq!(chords(&[alt, k, k_up]), []);
        assert_eq!(chords(&[ctrl, ctrl_up, alt, k, k_up]), []);
        assert_eq!(chords(&[k, ctrl, alt, k_up]), [], "K went down first");
    }

    #[test]
    fn vid_pid_reads_usb_and_bluetooth_ids() {
        assert_eq!(
            vid_pid(r"HID\VID_3434&PID_0351&REV_0101&MI_00").as_deref(),
            Some("3434:0351")
        );
        assert_eq!(
            vid_pid(r"HID\{00001124-0000-1000-8000-00805f9b34fb}_VID&0002046d_PID&b342&Col01")
                .as_deref(),
            Some("046D:B342")
        );
        assert_eq!(
            vid_pid(r"HID\{00001812-0000-1000-8000-00805f9b34fb}_Dev_VID&02046d_PID&b023_REV&0001")
                .as_deref(),
            Some("046D:B023")
        );
    }

    #[test]
    fn vid_pid_rejects_ids_without_both_parts() {
        assert_eq!(vid_pid(r"ACPI\VEN_IDEA&DEV_0100"), None);
        assert_eq!(vid_pid(r"HID\VID_3434"), None);
        assert_eq!(vid_pid(r"HID\VID_34&PID_0351"), None);
    }

    #[test]
    fn menu_text_doubles_ampersands() {
        assert_eq!(menu_text("VEN_PNP&DEV_0303"), "VEN_PNP&&DEV_0303");
    }
}
