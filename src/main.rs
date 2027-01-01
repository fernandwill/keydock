#![windows_subsystem = "windows"]

#[cfg(not(windows))]
compile_error!("keydock supports Windows only");

mod autostart;
mod config;
mod devices;
mod interception;
mod session;
mod update;

use config::Config;
use devices::{Change, KeyboardWatch, Location, Present};
use interception::{Blocker, Devices, Driver, Keyboard, ScanError};
use std::{
    cell::Cell,
    collections::{BTreeSet, HashMap},
    error::Error,
    io,
    path::PathBuf,
    process::ExitCode,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use tray_icon::{
    Icon, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu},
};
use update::{Answer, Outcome};
use windows::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, WPARAM,
        },
        System::Threading::{CreateMutexW, GetCurrentThreadId},
        UI::{
            Shell::{
                NIF_INFO, NIIF_ERROR, NIIF_INFO, NIM_MODIFY, NOTIFY_ICON_INFOTIP_FLAGS,
                NOTIFYICONDATAW, Shell_NotifyIconW, ShellExecuteW,
            },
            WindowsAndMessaging::{
                DispatchMessageW, GetMessageW, KillTimer, MB_ICONERROR, MB_ICONINFORMATION,
                MESSAGEBOX_STYLE, MSG, MessageBoxW, PostThreadMessageW, SW_SHOWNORMAL, SetTimer,
                TranslateMessage, WM_APP, WM_TIMER,
            },
        },
    },
    core::{HSTRING, PCWSTR, w},
};

// The driver's keyboard list lags Windows' arrival and removal reports; the lag was under 2 s
// on the development laptop. keydock scans again at this interval for this long after a report.
const RESCAN_INTERVAL_MS: u32 = 250;
const RESCAN_WINDOW: Duration = Duration::from_secs(5);
// Windows can refuse the session notices (RPC_S_INVALID_BINDING) until Remote Desktop services
// are ready, so the registration is retried at this interval.
const SESSION_RETRY_MS: u32 = 5000;
// ShellExecuteW reports success with a value above this.
const SHELL_EXECUTE_MAX_ERROR: isize = 32;
// tray-icon 0.26.1 gives its only icon this private shell ID (see tests/tray_quit.py).
const TRAY_ICON_ID: u32 = 2;
// A tooltip holds 127 UTF-16 units and a reported name up to 248. This leaves room for the state and
// the update note, also if every character takes two units.
const TOOLTIP_NAME_CHARS: usize = 24;

fn main() -> ExitCode {
    if let Err(error) = run() {
        show_message(
            &format!("keydock could not continue: {error}"),
            Toast::Error,
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// An error, or the answer to a click the user made.
#[derive(Clone, Copy)]
enum Toast {
    Info,
    Error,
}

impl Toast {
    fn balloon(self) -> NOTIFY_ICON_INFOTIP_FLAGS {
        match self {
            Self::Info => NIIF_INFO,
            Self::Error => NIIF_ERROR,
        }
    }

    fn dialog(self) -> MESSAGEBOX_STYLE {
        match self {
            Self::Info => MB_ICONINFORMATION,
            Self::Error => MB_ICONERROR,
        }
    }
}

fn show_message(message: &str, toast: Toast) {
    unsafe { MessageBoxW(None, &HSTRING::from(message), w!("keydock"), toast.dialog()) };
}

/// Shows `message` as a toast from the tray icon, or as a dialog if the shell refuses.
/// Never waits for the user: the message loop must keep running to unblock the keyboard.
fn notify(toast: Toast, tray: &TrayIcon, message: &str) {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: HWND(tray.window_handle()),
        uID: TRAY_ICON_ID,
        uFlags: NIF_INFO,
        dwInfoFlags: toast.balloon(),
        ..Default::default()
    };
    copy_wide(&mut data.szInfoTitle, "keydock");
    copy_wide(&mut data.szInfo, message);
    // Fails if tray-icon ever changes its icon ID; the dialog keeps the message visible then.
    if !unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool() {
        let message = message.to_string();
        thread::spawn(move || show_message(&message, toast));
    }
}

/// Copies `text` into a fixed UTF-16 field, cut short so the closing NUL fits.
fn copy_wide(field: &mut [u16], text: &str) {
    let room = field.len() - 1;
    for (unit, value) in field[..room].iter_mut().zip(text.encode_utf16()) {
        *unit = value;
    }
}

/// What keydock cannot work without, for the startup toast.
fn startup_error(keyboards: &Result<Vec<Keyboard>, ScanError>, found: &Found) -> Option<String> {
    match keyboards {
        Err(error @ ScanError::DriverUnavailable) => Some(format!(
            "{error}. To install it, run install-interception.exe /install as administrator in \
             keydock's folder, then restart Windows."
        )),
        Err(error) => Some(error.to_string()),
        Ok(_) if found.built_in == 0 => Some(
            "No blockable built-in keyboard found, so keydock stays inactive. The Keyboards menu \
             lists what it found."
                .into(),
        ),
        Ok(_) => None,
    }
}

/// Takes the single-instance lock; `None` means another keydock already holds it.
fn single_instance_lock() -> windows::core::Result<Option<HANDLE>> {
    match unsafe { CreateMutexW(None, false, w!(r"Local\keydock")) } {
        Ok(_) if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS => Ok(None),
        Ok(handle) => Ok(Some(handle)),
        // An elevated keydock's lock denies access to a normal start.
        Err(error) if error.code() == ERROR_ACCESS_DENIED.to_hresult() => Ok(None),
        Err(error) => Err(error),
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    // The handle stays open until the process exits; that is what holds the single-instance lock.
    let Some(_instance) = single_instance_lock()? else {
        return Ok(());
    };
    let (settings, config_error) = load_settings();
    let mut notices: Vec<String> = config_error.into_iter().collect();
    let main_thread = unsafe { GetCurrentThreadId() };
    // Started before the first scan, so a keyboard plugged in meanwhile still causes a rescan.
    let (change_sender, changes) = mpsc::channel();
    let watch = KeyboardWatch::start(move |change| {
        // Fails only once the message loop has ended.
        let _ = change_sender.send(change);
        wake(main_thread);
    })
    .map_err(|error| {
        notices.push(format!(
            "Keyboard changes are not watched ({error}); restart keydock after you plug a \
             keyboard in or out"
        ));
    })
    .ok();
    let (keyboards, driver) = match Driver::open() {
        Ok(driver) => (Ok(driver.keyboards()), Some(driver)),
        Err(error) => (Err(error), None),
    };
    // The checker thread stops when this sender is dropped, that is, when the app ends.
    let (check_requests, requests) = mpsc::channel();
    let (menu, found, items) = build_menu(&notices, &keyboards, &settings.config)?;
    let (tray, menu_events, icon_presses) = build_tray(&menu)?;
    let session_retry = match session::watch(HWND(tray.window_handle())) {
        Ok(()) => 0,
        Err(error) => {
            notify(
                Toast::Error,
                &tray,
                &format!(
                    "keydock cannot read whether Windows is locked ({}), so it does not block the \
                     built-in keyboard until it can.",
                    error.message()
                ),
            );
            // If this fails, keydock blocks nothing until a lock or unlock notice, or a restart.
            unsafe { SetTimer(None, 0, SESSION_RETRY_MS, None) }
        }
    };
    if let Some(message) = startup_error(&keyboards, &found) {
        notify(Toast::Error, &tray, &message);
    }
    // Spawned before the first refresh: the thread clears any filter left on the built-in
    // keyboard before it reads the first device set.
    let (chord_sender, chords) = mpsc::channel();
    let blocker = driver.map(|driver| {
        let unblocked = move || {
            // Fails only once the message loop has ended.
            let _ = chord_sender.send(());
            wake(main_thread);
        };
        Blocker::spawn(driver, found.built_in, unblocked, move || wake(main_thread))
    });
    let mut app = App {
        policy: Policy {
            paused: settings.config.paused,
            ..Policy::default()
        },
        menu,
        tray,
        update: MenuItem::new("", true, None),
        update_shown: false,
        update_note: None,
        check: items.check,
        check_requests,
        pause: items.pause,
        reenable: items.reenable,
        login: items.login,
        quit_id: items.quit.id().clone(),
        icon_blocking: Cell::new(false),
        tray_stale: Cell::new(false),
        keyboards_menu: items.keyboards,
        chords,
        changes,
        rescans: Rescans::default(),
        session_retry,
        slot_warned: Vec::new(),
        _watch: watch,
        found,
        settings,
        blocker,
    };
    app.policy.set_triggered(app.trigger().is_some());
    // The driver's list may still lack a keyboard plugged in just before startup.
    app.rescans.start();
    app.refresh();

    let (results, update_results) = mpsc::channel();
    update::spawn_checker(requests, results, move || wake(main_thread));
    app.message_loop(&update_results, &menu_events, &icon_presses)
}

/// Wakes the message loop. If the post is lost, the next message does the same job.
fn wake(main_thread: u32) {
    let _ = unsafe { PostThreadMessageW(main_thread, WM_APP, WPARAM(0), LPARAM(0)) };
}

struct MenuItems {
    /// `None` when the driver is not available, so there is no list to update.
    keyboards: Option<Submenu>,
    pause: CheckMenuItem,
    reenable: MenuItem,
    login: CheckMenuItem,
    check: MenuItem,
    quit: MenuItem,
}

fn build_menu(
    notices: &[String],
    keyboards: &Result<Vec<Keyboard>, ScanError>,
    config: &Config,
) -> Result<(Menu, Found, MenuItems), Box<dyn Error>> {
    let menu = Menu::new();
    for notice in notices {
        menu.append(&disabled(notice))?;
    }
    let (found, submenu) = match keyboards {
        Ok(keyboards) => {
            let submenu = Submenu::new("Keyboards", true);
            let found = fill_keyboards(&submenu, keyboards, &devices::present_keyboards(), config)?;
            menu.append(&submenu)?;
            (found, Some(submenu))
        }
        Err(error) => {
            menu.append(&disabled(&format!("Keyboards: {error}")))?;
            (Found::default(), None)
        }
    };
    let login = match autostart::enabled() {
        Ok(login) => login,
        Err(error) => {
            menu.append(&disabled(&format!("Start at login state unknown: {error}")))?;
            false
        }
    };
    let items = MenuItems {
        keyboards: submenu,
        pause: CheckMenuItem::new("Pause keydock", true, config.paused, None),
        // Always enabled: muda disables items without graying them, so a disabled item looks clickable.
        reenable: MenuItem::new("Re-enable until next connect", true, None),
        login: CheckMenuItem::new("Start at login", true, login, None),
        check: MenuItem::new("Check for updates", true, None),
        quit: MenuItem::new("Quit", true, None),
    };
    menu.append_items(&[
        &PredefinedMenuItem::separator(),
        &items.pause,
        &items.reenable,
        &PredefinedMenuItem::separator(),
        &items.login,
        &items.check,
        &PredefinedMenuItem::separator(),
        &items.quit,
    ])?;
    Ok((menu, found, items))
}

type TrayParts = (TrayIcon, mpsc::Receiver<MenuId>, mpsc::Receiver<()>);

/// Builds the tray icon; the first receiver gets the ID of each clicked menu item, the second one
/// message per mouse press on the icon.
fn build_tray(menu: &Menu) -> Result<TrayParts, Box<dyn Error>> {
    let (clicks, menu_events) = mpsc::channel();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        // The native menu dispatches its command on the message-loop thread, which drains this
        // channel right after. Sending fails only once the loop has ended.
        let _ = clicks.send(event.id);
    }));
    // Without a handler, tray-icon queues every pointer event.
    let (presses, icon_presses) = mpsc::channel();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button_state: MouseButtonState::Down,
            ..
        } = event
        {
            // Fails only once the loop has ended.
            let _ = presses.send(());
        }
    }));
    let tray = TrayIconBuilder::new()
        .with_tooltip(tooltip(Status::Inactive, None))
        .with_icon(keyboard_icon(false)?)
        .with_menu(Box::new(menu.clone()))
        .build()?;
    Ok((tray, menu_events, icon_presses))
}

struct Settings {
    config: Config,
    /// `None` when saving would overwrite a config keydock could not read, or the folder is unknown.
    path: Option<PathBuf>,
}

impl Settings {
    fn save(&self) -> io::Result<()> {
        match &self.path {
            Some(path) => config::save(path, &self.config),
            None => Ok(()),
        }
    }
}

/// Returns the settings and, if the config could not be used, a message for the menu.
fn load_settings() -> (Settings, Option<String>) {
    let unsaved = |error: String| {
        let settings = Settings {
            config: Config::default(),
            path: None,
        };
        (settings, Some(format!("{error}; changes are not saved")))
    };
    let path = match config::path() {
        Ok(path) => path,
        Err(error) => return unsaved(format!("Config folder unknown: {}", error.message())),
    };
    match config::load(&path) {
        Ok(config) => (
            Settings {
                config,
                path: Some(path),
            },
            None,
        ),
        Err(error) => unsaved(error),
    }
}

/// What the last keyboard scan found.
#[derive(Default)]
struct Found {
    /// What the driver and Windows listed, to tell whether a new scan changed anything.
    keyboards: Vec<Keyboard>,
    present: Vec<Present>,
    /// Each allowlist checkbox and its VID:PID.
    checkboxes: HashMap<MenuId, String>,
    /// VID:PID of each connected keyboard that has a driver slot, so it can trigger the block.
    external: Vec<String>,
    /// VID:PID of each connected keyboard without a driver slot.
    no_slot: Vec<String>,
    /// VID:PID (or hardware ID) of each keyboard whose built-in state Windows did not report.
    unknown: Vec<String>,
    built_in: Devices,
}

impl Found {
    /// Without a reliable list keydock cannot know what is connected, so it must not block. The
    /// external keyboards and checkboxes stay, so the next good scan is not taken for a new
    /// connection and the menu still works.
    fn scan_failed(&mut self) {
        self.built_in = 0;
        // Forces the next scan to rebuild the menu.
        self.keyboards.clear();
        self.present.clear();
    }

    /// The name that a connected keyboard reports, or its VID:PID.
    fn name<'a>(&'a self, vid_pid: &'a str) -> &'a str {
        self.present
            .iter()
            .find(|keyboard| interception::vid_pid(&keyboard.id).as_deref() == Some(vid_pid))
            .and_then(|keyboard| keyboard.name.as_deref())
            .unwrap_or(vid_pid)
    }

    /// Why keydock blocks nothing although it could.
    fn inactive_reason(&self, allowlist: &BTreeSet<String>) -> Status<'_> {
        if allowlist.is_empty() {
            return Status::NoneChecked;
        }
        if let Some(vid_pid) = self.no_slot.iter().find(|id| allowlist.contains(*id)) {
            return Status::NoSlot(self.name(vid_pid));
        }
        match self.unknown.iter().find(|id| allowlist.contains(*id)) {
            Some(id) => Status::Unknown(self.name(id)),
            None => Status::NotConnected,
        }
    }

    /// The toast text if a checked keyboard has no slot. `warned` keeps the keyboards of the last
    /// call, so each one is reported once until it gets a slot or leaves.
    fn slot_warning(
        &self,
        allowlist: &BTreeSet<String>,
        warned: &mut Vec<String>,
    ) -> Option<String> {
        let mut stuck = self.no_slot.clone();
        stuck.retain(|vid_pid| allowlist.contains(vid_pid));
        let new = stuck.iter().any(|vid_pid| !warned.contains(vid_pid));
        *warned = stuck;
        if !new {
            return None;
        }
        let names: Vec<&str> = warned.iter().map(|vid_pid| self.name(vid_pid)).collect();
        Some(format!(
            "No Interception slot for {}. A keyboard without a slot may type nothing and cannot \
             start the block. Restart Windows to get the slots back.",
            names.join(", ")
        ))
    }
}

fn disabled(text: &str) -> MenuItem {
    MenuItem::new(interception::menu_text(text), false, None)
}

/// Adds the checkbox that puts `vid_pid` on the allowlist or takes it off.
fn append_checkbox(
    submenu: &Submenu,
    found: &mut Found,
    config: &Config,
    vid_pid: &str,
    label: &str,
) -> Result<(), Box<dyn Error>> {
    let checked = config.allowlist.contains(vid_pid);
    let item = CheckMenuItem::new(interception::menu_text(label), true, checked, None);
    submenu.append(&item)?;
    found
        .checkboxes
        .insert(item.id().clone(), vid_pid.to_string());
    Ok(())
}

/// Lists the checked keyboards that are not connected, so the user can uncheck them.
fn append_unplugged(
    submenu: &Submenu,
    found: &mut Found,
    config: &Config,
) -> Result<(), Box<dyn Error>> {
    for vid_pid in &config.allowlist {
        let seen = found.external.contains(vid_pid)
            || found.no_slot.contains(vid_pid)
            || found.unknown.contains(vid_pid);
        if !seen {
            let label = format!("{vid_pid} (not connected)");
            append_checkbox(submenu, found, config, vid_pid, &label)?;
        }
    }
    Ok(())
}

/// Lists the keyboards in `submenu`: built-in ones disabled, one checkbox per external VID:PID.
fn fill_keyboards(
    submenu: &Submenu,
    keyboards: &[Keyboard],
    present: &windows::core::Result<Vec<Present>>,
    config: &Config,
) -> Result<Found, Box<dyn Error>> {
    let mut found = Found {
        keyboards: keyboards.to_vec(),
        present: present.as_ref().map_or_else(|_| Vec::new(), Clone::clone),
        ..Found::default()
    };
    if let Err(error) = present {
        // Without Windows' list keydock knows neither the built-in nor the external keyboards.
        let text = format!("Keyboard check failed: {}", error.message());
        submenu.append(&disabled(&text))?;
    }
    for entry in entries(keyboards, &found.present) {
        match entry {
            Entry::BuiltIn { device, id } => {
                found.built_in |= interception::device_bit(device);
                submenu.append(&disabled(&built_in_label(&id)))?;
            }
            Entry::Unblockable(id) => {
                let label = built_in_label(&id);
                let text = format!("{label}: not blockable until Windows restarts");
                submenu.append(&disabled(&text))?;
            }
            Entry::External {
                vid_pid,
                label,
                slot,
            } => {
                append_checkbox(submenu, &mut found, config, &vid_pid, &label)?;
                if slot {
                    found.external.push(vid_pid);
                } else {
                    // Right after a plug-in this is often only the driver's lag.
                    let text = format!(
                        "{vid_pid}: no Interception slot yet; if this stays, restart Windows"
                    );
                    submenu.append(&disabled(&text))?;
                    found.no_slot.push(vid_pid);
                }
            }
            Entry::Unknown(id) => {
                submenu.append(&disabled(&unknown_text(&id)))?;
                found.unknown.push(id);
            }
            Entry::Other(id) => submenu.append(&disabled(&id))?,
        }
    }
    if present.is_ok() {
        append_unplugged(submenu, &mut found, config)?;
    }
    if found.built_in == 0 {
        submenu.append(&disabled("No blockable built-in keyboard found"))?;
    }
    Ok(found)
}

fn unknown_text(id: &str) -> String {
    format!("{id}: built-in state unknown, so it cannot trigger the block")
}

fn built_in_label(id: &str) -> String {
    let short = interception::vid_pid(id);
    format!("Built-in keyboard ({})", short.as_deref().unwrap_or(id))
}

#[derive(Debug, PartialEq)]
enum Entry {
    /// Part of the PC and in the driver's list, so keydock can block it.
    BuiltIn {
        device: i32,
        id: String,
    },
    /// Part of the PC but missing from the driver's list, so keydock cannot block it.
    Unblockable(String),
    External {
        vid_pid: String,
        /// The reported name and VID:PID, or VID:PID and hardware ID for a keyboard without a name.
        label: String,
        /// Every interface has a driver slot. Without one the driver drops the keyboard's input,
        /// so it must not trigger the block.
        slot: bool,
    },
    /// Windows did not say whether the keyboard is built-in: it is neither blocked nor a trigger.
    Unknown(String),
    Other(String),
}

/// The keyboard list. Windows' list decides what is present: the driver stops listing keyboards
/// after about 10 arrivals since boot. The driver's list only supplies the device to block.
fn entries(driver: &[Keyboard], present: &[Present]) -> Vec<Entry> {
    let in_driver = |id: &str| driver.iter().find(|k| k.id.eq_ignore_ascii_case(id));
    let mut entries = Vec::new();
    let mut models: Vec<String> = Vec::new();
    for keyboard in present {
        if keyboard.location == Location::Internal {
            let slot = in_driver(&keyboard.id);
            entries.push(match slot {
                Some(slot) => Entry::BuiltIn {
                    device: slot.device,
                    id: slot.id.clone(),
                },
                None => Entry::Unblockable(keyboard.id.clone()),
            });
            continue;
        }
        match interception::vid_pid(&keyboard.id) {
            // A keyboard with several interfaces lists the same VID:PID more than once.
            Some(vid_pid) if models.contains(&vid_pid) => {}
            Some(vid_pid) => {
                models.push(vid_pid.clone());
                entries.push(model_entry(vid_pid, keyboard, present, driver));
            }
            None if keyboard.location == Location::Unknown => {
                entries.push(Entry::Unknown(keyboard.id.clone()));
            }
            None => entries.push(Entry::Other(keyboard.id.clone())),
        }
    }
    entries
}

/// The entry for one external VID:PID. If one of its interfaces has an unknown state, the whole
/// keyboard is unknown: its interfaces are one device, so no interface can be trusted alone.
fn model_entry(
    vid_pid: String,
    keyboard: &Present,
    present: &[Present],
    driver: &[Keyboard],
) -> Entry {
    let mut interfaces = present
        .iter()
        .filter(|p| interception::vid_pid(&p.id).as_ref() == Some(&vid_pid));
    if interfaces.clone().any(|p| p.location == Location::Unknown) {
        return Entry::Unknown(vid_pid);
    }
    let slot = interfaces.all(|p| driver.iter().any(|k| k.id.eq_ignore_ascii_case(&p.id)));
    let label = match &keyboard.name {
        Some(name) => format!("{name} ({vid_pid})"),
        None => format!("{vid_pid}: {}", keyboard.id),
    };
    Entry::External {
        vid_pid,
        label,
        slot,
    }
}

/// Scans again for `RESCAN_WINDOW` after each keyboard change, on a thread timer.
#[derive(Default)]
struct Rescans {
    /// 0 when no timer runs.
    timer: usize,
    until: Option<Instant>,
}

impl Rescans {
    fn start(&mut self) {
        self.until = Some(Instant::now() + RESCAN_WINDOW);
        if self.timer == 0 {
            // If this fails, the message loop scans right at each report instead.
            self.timer = unsafe { SetTimer(None, 0, RESCAN_INTERVAL_MS, None) };
        }
    }

    /// Whether to scan now. After the window it stops the timer and allows one last scan.
    fn due(&mut self) -> bool {
        match self.until {
            None => false,
            Some(until) if Instant::now() < until => true,
            Some(_) => {
                self.stop();
                true
            }
        }
    }

    fn stop(&mut self) {
        self.until = None;
        if self.timer != 0 {
            // A timer that fails to stop only causes extra ticks, which `until` ignores.
            let _ = unsafe { KillTimer(None, self.timer) };
            self.timer = 0;
        }
    }
}

/// The user's choices that decide whether to block.
#[derive(Default)]
struct Policy {
    paused: bool,
    /// "Re-enable until next connect" was chosen.
    suspended: bool,
    /// An allowlisted keyboard is connected.
    triggered: bool,
}

impl Policy {
    /// The arrival of an allowlisted keyboard ends a suspension.
    fn set_triggered(&mut self, triggered: bool) {
        if triggered && !self.triggered {
            self.suspended = false;
        }
        self.triggered = triggered;
    }

    fn blocking(&self) -> bool {
        self.triggered && !self.paused && !self.suspended
    }

    /// Windows reported an allowlisted keyboard arriving. Scans lag that report, so a quick
    /// unplug and replug may never show the keyboard missing; the arrival alone ends a suspension.
    fn allowlisted_arrived(&mut self) {
        self.suspended = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Status<'a> {
    /// keydock cannot block: no driver, no blockable built-in keyboard, or a failed scan.
    Inactive,
    NoneChecked,
    NotConnected,
    /// The name of a checked keyboard that has no driver slot.
    NoSlot(&'a str),
    /// The name of a checked keyboard whose built-in state Windows did not report.
    Unknown(&'a str),
    /// The name of the keyboard that triggers the block.
    Blocking(&'a str),
    Paused,
    Suspended,
    /// The block is set, but keys pass until Windows says whether it is locked.
    LockUnknown,
}

fn tooltip(status: Status, update_note: Option<&str>) -> String {
    let short = |name: &str| name.chars().take(TOOLTIP_NAME_CHARS).collect::<String>();
    let text = match status {
        Status::Inactive => "keydock: inactive".into(),
        Status::NoneChecked => "keydock: inactive, no keyboard checked in the menu".into(),
        Status::NotConnected => "keydock: inactive, no checked keyboard connected".into(),
        Status::NoSlot(name) => {
            format!(
                "keydock: inactive, no Interception slot for {}",
                short(name)
            )
        }
        Status::Unknown(name) => {
            format!(
                "keydock: inactive, built-in state of {} unknown",
                short(name)
            )
        }
        Status::Blocking(name) => {
            format!(
                "keydock: blocking the built-in keyboard for {}",
                short(name)
            )
        }
        Status::Paused => "keydock: paused".into(),
        Status::Suspended => "keydock: built-in keyboard on until the next connect".into(),
        Status::LockUnknown => "keydock: not blocking, Windows lock state unknown".into(),
    };
    match update_note {
        Some(note) => format!("{text} ({note})"),
        None => text,
    }
}

struct App {
    menu: Menu,
    tray: TrayIcon,
    update: MenuItem,
    update_shown: bool,
    update_note: Option<String>,
    check: MenuItem,
    check_requests: mpsc::Sender<()>,
    pause: CheckMenuItem,
    reenable: MenuItem,
    login: CheckMenuItem,
    quit_id: MenuId,
    /// Whether the tray shows the blocked icon.
    icon_blocking: Cell<bool>,
    /// The last tray update failed, so the tray may show an old state.
    tray_stale: Cell<bool>,
    keyboards_menu: Option<Submenu>,
    /// One message each time Ctrl+Alt+K on the built-in keyboard ended the block.
    chords: mpsc::Receiver<()>,
    changes: mpsc::Receiver<Change>,
    rescans: Rescans,
    /// Timer that retries `session::watch`; 0 when none runs.
    session_retry: usize,
    /// VID:PID of the checked keyboards without a slot at the last warning check.
    slot_warned: Vec<String>,
    _watch: Option<KeyboardWatch>,
    found: Found,
    settings: Settings,
    policy: Policy,
    // Dropped last of the state that matters: its drop clears the filter and stops the thread.
    blocker: Option<Blocker>,
}

impl App {
    /// The VID:PID of the first connected keyboard that triggers the block.
    fn trigger(&self) -> Option<&String> {
        let allowlist = &self.settings.config.allowlist;
        self.found
            .external
            .iter()
            .find(|vid_pid| allowlist.contains(*vid_pid))
    }

    fn status(&self) -> Status<'_> {
        let can_block = self.blocker.is_some() && self.found.built_in != 0;
        if self.policy.paused {
            Status::Paused
        } else if can_block
            && self.policy.blocking()
            && let Some(vid_pid) = self.trigger()
        {
            Status::Blocking(self.found.name(vid_pid))
        } else if self.policy.suspended && self.policy.triggered {
            Status::Suspended
        } else if can_block {
            self.found.inactive_reason(&self.settings.config.allowlist)
        } else {
            Status::Inactive
        }
    }

    /// Applies the current state: the block first, then the icon and tooltip.
    fn refresh(&self) {
        let status = self.status();
        let blocking = matches!(status, Status::Blocking(_));
        if let Some(blocker) = &self.blocker {
            blocker.block(if blocking { self.found.built_in } else { 0 });
        }
        // The input thread passes every key until the lock state is known, so do not show a block.
        let (status, blocking) = if blocking && self.session_retry != 0 && session::locked() {
            (Status::LockUnknown, false)
        } else {
            (status, blocking)
        };
        // The shell refuses tray updates while Explorer restarts or hangs. The tray only shows
        // the state, so that must not stop keydock; the message loop retries on its next message.
        self.tray_stale
            .set(self.show_tray(status, blocking).is_err());
    }

    fn show_tray(&self, status: Status, blocking: bool) -> Result<(), Box<dyn Error>> {
        // Rescans refresh every 250 ms; only a change needs a new icon.
        if blocking != self.icon_blocking.get() {
            self.tray.set_icon(Some(keyboard_icon(blocking)?))?;
            self.icon_blocking.set(blocking);
        }
        self.tray
            .set_tooltip(Some(tooltip(status, self.update_note.as_deref())))?;
        Ok(())
    }

    /// Returns `false` when the user chose Quit.
    fn on_click(&mut self, id: &MenuId) -> bool {
        if *id == self.quit_id {
            return false;
        }
        let mut save = false;
        if id == self.update.id() {
            open_releases_page(&self.tray);
        } else if id == self.pause.id() {
            // muda has already toggled the check mark.
            self.policy.paused = self.pause.is_checked();
            self.settings.config.paused = self.policy.paused;
            save = true;
        } else if id == self.reenable.id() {
            self.policy.suspended = true;
        } else if id == self.login.id() {
            // muda has already toggled the check mark; undo it if the registry refuses.
            let on = self.login.is_checked();
            if let Err(error) = autostart::set(on) {
                self.login.set_checked(!on);
                notify(
                    Toast::Error,
                    &self.tray,
                    &format!("keydock could not change Start at login: {error}"),
                );
            }
        } else if id == self.check.id() {
            self.request_check();
        } else if let Some(vid_pid) = self.found.checkboxes.get(id) {
            let allowlist = &mut self.settings.config.allowlist;
            if !allowlist.remove(vid_pid) {
                allowlist.insert(vid_pid.clone());
            }
            save = true;
            self.policy.set_triggered(self.trigger().is_some());
        }
        self.refresh();
        // After the refresh, so a slow disk does not delay an unblock.
        if save && let Err(error) = self.settings.save() {
            notify(
                Toast::Error,
                &self.tray,
                &format!(
                    "keydock could not save its settings: {error}\nThe change applies until \
                     keydock quits; the next change saves all settings again."
                ),
            );
        }
        true
    }

    /// Asks the checker thread for an answer. The send never waits, so the message loop does not
    /// either.
    fn request_check(&self) {
        if self.check_requests.send(()).is_err() {
            notify(
                Toast::Error,
                &self.tray,
                "keydock could not check for updates: its update thread has stopped. Restart \
                 keydock to check again.",
            );
        }
    }

    fn message_loop(
        &mut self,
        update_results: &mpsc::Receiver<Answer>,
        clicks: &mpsc::Receiver<MenuId>,
        icon_presses: &mpsc::Receiver<()>,
    ) -> Result<(), Box<dyn Error>> {
        let mut message = MSG::default();
        loop {
            match unsafe { GetMessageW(&mut message, None, 0, 0) }.0 {
                -1 => return Err(io::Error::last_os_error().into()),
                0 => return Ok(()),
                _ => unsafe {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                },
            }
            // Drained on every message: a thread message posted while the menu is open never arrives here.
            self.show_answers(update_results);
            // Before the clicks and keyboard changes: a newer one of those may block again.
            if self.chords.try_iter().count() > 0 {
                self.policy.suspended = true;
                self.refresh();
            }
            for id in clicks.try_iter() {
                if !self.on_click(&id) {
                    return Ok(());
                }
            }
            // Task Manager and Settings can switch the entry while keydock runs. The press comes
            // before the release that opens the menu, so the menu shows the state read here. If
            // the read fails, the last known state stays.
            if icon_presses.try_iter().count() > 0
                && let Ok(on) = autostart::enabled()
            {
                self.login.set_checked(on);
            }
            self.follow_changes(&message);
            self.drop_stopped_blocker();
            if self.session_retry != 0
                && message.message == WM_TIMER
                && message.wParam.0 == self.session_retry
            {
                self.retry_session_watch();
            }
            if self.tray_stale.get() {
                self.refresh();
            }
        }
    }

    fn show_answers(&mut self, update_results: &mpsc::Receiver<Answer>) {
        for answer in update_results.try_iter() {
            if answer.manual {
                let toast = match answer.outcome {
                    Outcome::Failed(_) => Toast::Error,
                    Outcome::UpToDate | Outcome::Available(_) => Toast::Info,
                };
                let text = update::message(&answer.outcome, env!("CARGO_PKG_VERSION"));
                notify(toast, &self.tray, &text);
            }
            // The update notice is not worth stopping keydock for.
            if let Err(error) = self.show_update(answer.outcome) {
                notify(
                    Toast::Error,
                    &self.tray,
                    &format!("keydock could not show the update check: {error}"),
                );
            }
        }
    }

    /// Takes in the reported keyboard changes, and scans if `message` or a change makes one due.
    fn follow_changes(&mut self, message: &MSG) {
        let mut changed = false;
        for change in self.changes.try_iter() {
            changed = true;
            let allowlist = &self.settings.config.allowlist;
            if change.arrived
                && interception::vid_pid(&change.link)
                    .is_some_and(|vid_pid| allowlist.contains(&vid_pid))
            {
                self.policy.allowlisted_arrived();
            }
        }
        if changed {
            self.rescans.start();
        }
        let tick = message.message == WM_TIMER && message.wParam.0 == self.rescans.timer;
        // Not right at a report: a scan rebuilds the checkboxes, which would lose a click that
        // is still in the queue. Windows delivers timer ticks after all other messages.
        let scan = tick || (changed && self.rescans.timer == 0);
        if scan
            && self.rescans.due()
            && let Err(error) = self.rescan()
        {
            // Stops blocking; the next keyboard change tries again.
            self.found.scan_failed();
            self.rescans.stop();
            self.refresh();
            notify(
                Toast::Error,
                &self.tray,
                &format!("keydock could not update the keyboard list: {error}"),
            );
        }
    }

    fn drop_stopped_blocker(&mut self) {
        if self.blocker.as_ref().is_some_and(Blocker::stopped) {
            // Dropping joins the finished thread. Its driver connection closed, which
            // cleared the filters, so the built-in keyboard already works.
            self.blocker = None;
            notify(
                Toast::Error,
                &self.tray,
                "keydock's input thread stopped, so the built-in keyboard is no longer \
                 blocked. Restart keydock to block it again.",
            );
            self.refresh();
        }
    }

    /// Retries the lock-state watch until it works. Later failures are not shown: the first
    /// toast already said that blocking waits for it.
    fn retry_session_watch(&mut self) {
        if session::watch(HWND(self.tray.window_handle())).is_ok() {
            // A timer that fails to stop only causes ticks, which the nonzero check ignores.
            let _ = unsafe { KillTimer(None, self.session_retry) };
            self.session_retry = 0;
        }
        // Also after a failure: a notice may have told the state meanwhile.
        self.refresh();
    }

    /// Reads the connected keyboards again and applies the result.
    fn rescan(&mut self) -> Result<(), Box<dyn Error>> {
        let (Some(blocker), Some(submenu)) = (&self.blocker, &self.keyboards_menu) else {
            return Ok(());
        };
        // A stopped thread has its own message in the loop.
        if blocker.stopped() {
            return Ok(());
        }
        let Some(keyboards) = blocker.keyboards() else {
            return Err("the input thread did not answer".into());
        };
        // A failed list is a failed scan, not "nothing connected": that would look like an unplug,
        // and the next good scan would end Re-enable.
        let present = devices::present_keyboards()?;
        let unchanged = keyboards == self.found.keyboards && present == self.found.present;
        // Most scans in a rescan window find nothing new; rebuilding the menu then is wasted.
        if !unchanged {
            while submenu.remove_at(0).is_some() {}
            let found = fill_keyboards(submenu, &keyboards, &Ok(present), &self.settings.config)?;
            self.found = found;
            self.policy.set_triggered(self.trigger().is_some());
        }
        // Also applies an arrival that ended a suspension.
        self.refresh();
        // Only after the rescan window: until then a missing slot is often the driver's lag.
        if self.rescans.until.is_none()
            && let Some(message) = self
                .found
                .slot_warning(&self.settings.config.allowlist, &mut self.slot_warned)
        {
            notify(Toast::Error, &self.tray, &message);
        }
        Ok(())
    }

    /// Puts the result of an update check in the menu and tooltip.
    fn show_update(&mut self, result: Outcome) -> Result<(), Box<dyn Error>> {
        match result {
            Outcome::UpToDate => {
                self.update_note = None;
                if self.update_shown {
                    self.menu.remove(&self.update)?;
                    self.update_shown = false;
                }
            }
            Outcome::Available(tag) => {
                self.update_note = Some(format!("update {tag} available"));
                self.show_update_item(format!("Download update {tag}"))?;
            }
            // A failed check says nothing about the update already found, so its item stays.
            Outcome::Failed(_) if self.update_note.is_some() => {}
            Outcome::Failed(reason) => {
                // Clickable like the available notice: muda cannot gray an item it disables.
                self.show_update_item(format!("Update check failed: {reason}"))?;
            }
        }
        self.refresh();
        Ok(())
    }

    /// The item opens the release page when clicked.
    fn show_update_item(&mut self, text: String) -> Result<(), Box<dyn Error>> {
        self.update.set_text(text);
        if !self.update_shown {
            self.menu.insert(&self.update, 0)?;
            self.update_shown = true;
        }
        Ok(())
    }
}

fn open_releases_page(tray: &TrayIcon) {
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(update::RELEASES_PAGE),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= SHELL_EXECUTE_MAX_ERROR {
        notify(
            Toast::Error,
            tray,
            &format!("keydock could not open {}", update::RELEASES_PAGE),
        );
    }
}

/// The red slash marks the built-in keyboard as blocked.
fn keyboard_icon(blocking: bool) -> Result<Icon, tray_icon::BadIcon> {
    // Square, because the shell stretches tray icons to a square slot.
    const BLOCKED: [&str; 16] = [
        "                ",
        "             rr ",
        "            rr  ",
        "           rr   ",
        " #########rr### ",
        " #.......rr...# ",
        " #.#.#.#rr.##.# ",
        " #.....rr.....# ",
        " #.##.rr#.#.#.# ",
        " #...rr.......# ",
        " #..rr#####...# ",
        " ##rr########## ",
        "  rr            ",
        " rr             ",
        "rr              ",
        "                ",
    ];
    const KEYS: [&str; 16] = [
        "                ",
        "                ",
        "                ",
        "                ",
        " ############## ",
        " #............# ",
        " #.#.#.#.#.##.# ",
        " #............# ",
        " #.##.#.#.#.#.# ",
        " #............# ",
        " #...######...# ",
        " ############## ",
        "                ",
        "                ",
        "                ",
        "                ",
    ];
    let rows = if blocking { BLOCKED } else { KEYS };
    let rgba = rows
        .iter()
        .flat_map(|row| row.bytes())
        .flat_map(|pixel| match pixel {
            b'#' => [240, 240, 240, 255],
            b'.' => [55, 55, 55, 255],
            b'r' => [225, 45, 45, 255],
            _ => [0, 0, 0, 0],
        });
    Icon::from_rgba(rgba.collect(), rows[0].len() as u32, rows.len() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyboard(device: i32, id: &str) -> Keyboard {
        Keyboard {
            device,
            id: id.to_string(),
        }
    }

    fn present(id: &str, internal: bool) -> Present {
        let location = if internal {
            Location::Internal
        } else {
            Location::External
        };
        Present {
            id: id.to_string(),
            location,
            name: None,
        }
    }

    fn unknown(id: &str) -> Present {
        Present {
            location: Location::Unknown,
            ..present(id, false)
        }
    }

    const ITE: &str = r"HID\VID_048D&PID_C197&REV_1800&Col04";
    const KEYCHRON: &str = r"HID\VID_3434&PID_0351&REV_0101&MI_00";

    const KEYCHRON_2: &str = r"HID\VID_3434&PID_0351&REV_0101&MI_02&Col04";

    #[test]
    fn a_keyboard_missing_from_the_driver_is_listed_without_a_slot() {
        let driver = [keyboard(2, ITE)];
        let present = [present(ITE, true), present(KEYCHRON, false)];
        assert_eq!(
            entries(&driver, &present),
            [
                Entry::BuiltIn {
                    device: 2,
                    id: ITE.into()
                },
                Entry::External {
                    vid_pid: "3434:0351".into(),
                    label: format!("3434:0351: {KEYCHRON}"),
                    slot: false
                },
            ]
        );
    }

    #[test]
    fn an_external_keyboard_is_labeled_with_its_reported_name() {
        let named = Present {
            name: Some("Keychron V5".into()),
            ..present(KEYCHRON, false)
        };
        assert_eq!(
            entries(&[keyboard(3, KEYCHRON)], &[named]),
            [Entry::External {
                vid_pid: "3434:0351".into(),
                label: "Keychron V5 (3434:0351)".into(),
                slot: true
            }]
        );
    }

    #[test]
    fn a_built_in_keyboard_is_labeled_with_its_shortest_id() {
        assert_eq!(built_in_label(ITE), "Built-in keyboard (048D:C197)");
        assert_eq!(
            built_in_label(r"ACPI\VEN_IDEA&DEV_0100"),
            r"Built-in keyboard (ACPI\VEN_IDEA&DEV_0100)"
        );
    }

    #[test]
    fn a_keyboard_has_a_slot_only_if_every_interface_has_one() {
        let present = [present(KEYCHRON, false), present(KEYCHRON_2, false)];
        let external = |slot| Entry::External {
            vid_pid: "3434:0351".into(),
            label: format!("3434:0351: {KEYCHRON}"),
            slot,
        };
        let both = [
            keyboard(3, KEYCHRON),
            keyboard(4, &KEYCHRON_2.to_lowercase()),
        ];
        assert_eq!(entries(&both, &present), [external(true)]);
        assert_eq!(entries(&both[1..], &present), [external(false)]);
    }

    #[test]
    fn an_unknown_keyboard_is_listed_but_neither_blocked_nor_a_trigger() {
        let driver = [keyboard(2, ITE), keyboard(3, KEYCHRON)];
        let present = [present(ITE, true), unknown(KEYCHRON)];
        assert_eq!(
            entries(&driver, &present),
            [
                Entry::BuiltIn {
                    device: 2,
                    id: ITE.into()
                },
                Entry::Unknown("3434:0351".into()),
            ]
        );
    }

    #[test]
    fn an_unknown_keyboard_gets_no_checkbox_and_says_why() {
        let config = Config {
            allowlist: allowlist(&["3434:0351"]),
            ..Config::default()
        };
        let driver = [keyboard(2, ITE), keyboard(3, KEYCHRON)];
        let submenu = Submenu::new("Keyboards", true);
        let found = fill_keyboards(
            &submenu,
            &driver,
            &Ok(vec![present(ITE, true), unknown(KEYCHRON)]),
            &config,
        )
        .unwrap();
        assert!(found.external.is_empty(), "or it would trigger a block");
        assert!(found.checkboxes.is_empty(), "or it could be checked");
        assert_eq!(found.unknown, ["3434:0351"]);
        assert_eq!(
            unknown_text("3434:0351"),
            "3434:0351: built-in state unknown, so it cannot trigger the block"
        );
    }

    #[test]
    fn an_unknown_checked_keyboard_is_not_listed_as_not_connected() {
        let config = Config {
            allowlist: allowlist(&["3434:0351"]),
            ..Config::default()
        };
        let driver = [keyboard(2, ITE), keyboard(3, KEYCHRON)];
        let submenu = Submenu::new("Keyboards", true);
        fill_keyboards(
            &submenu,
            &driver,
            &Ok(vec![present(ITE, true), unknown(KEYCHRON)]),
            &config,
        )
        .unwrap();
        let items = submenu.items();
        let boxes = items.iter().filter_map(|item| item.as_check_menuitem());
        let texts: Vec<String> = boxes.map(|b| b.text()).collect();
        assert!(
            texts.is_empty(),
            "a connected keyboard is not not-connected: {texts:?}"
        );
    }

    #[test]
    fn a_keyboard_with_one_unknown_interface_is_unknown_as_a_whole() {
        let present = [present(KEYCHRON, false), unknown(KEYCHRON_2)];
        let driver = [keyboard(3, KEYCHRON), keyboard(4, KEYCHRON_2)];
        assert_eq!(
            entries(&driver, &present),
            [Entry::Unknown("3434:0351".into())]
        );
    }

    #[test]
    fn an_unknown_keyboard_does_not_change_the_other_keyboards_of_a_scan() {
        let mouse_keyboard = r"HID\VID_046D&PID_C547&REV_0402&MI_01";
        let driver = [
            keyboard(2, ITE),
            keyboard(3, KEYCHRON),
            keyboard(4, mouse_keyboard),
        ];
        let present = [
            present(ITE, true),
            unknown(mouse_keyboard),
            present(KEYCHRON, false),
        ];
        assert_eq!(
            entries(&driver, &present),
            [
                Entry::BuiltIn {
                    device: 2,
                    id: ITE.into()
                },
                Entry::Unknown("046D:C547".into()),
                Entry::External {
                    vid_pid: "3434:0351".into(),
                    label: format!("3434:0351: {KEYCHRON}"),
                    slot: true
                },
            ]
        );
    }

    #[test]
    fn a_built_in_keyboard_needs_a_driver_slot_to_be_blockable() {
        let present = [present(ITE, true)];
        assert_eq!(entries(&[], &present), [Entry::Unblockable(ITE.into())]);
    }

    #[test]
    fn windows_decides_what_is_present_and_one_model_gets_one_entry() {
        // The driver still lists a keyboard that Windows already reported gone.
        let driver = [keyboard(3, KEYCHRON)];
        let present = [
            present(r"HID\VID_046D&PID_C547&REV_0402&MI_01&Col01", false),
            present(r"HID\VID_046D&PID_C547&REV_0402&MI_02", false),
            present(r"ACPI\VEN_ABCD&DEV_0001", false),
        ];
        assert_eq!(
            entries(&driver, &present),
            [
                Entry::External {
                    vid_pid: "046D:C547".into(),
                    label: r"046D:C547: HID\VID_046D&PID_C547&REV_0402&MI_01&Col01".into(),
                    slot: false
                },
                Entry::Other(r"ACPI\VEN_ABCD&DEV_0001".into()),
            ]
        );
    }

    #[test]
    fn blocks_only_while_triggered_and_neither_paused_nor_suspended() {
        let mut policy = Policy::default();
        assert!(!policy.blocking());
        policy.set_triggered(true);
        assert!(policy.blocking());
        policy.paused = true;
        assert!(!policy.blocking());
        policy.paused = false;
        policy.suspended = true;
        assert!(!policy.blocking());
    }

    #[test]
    fn a_suspension_lasts_until_an_allowlisted_keyboard_arrives_again() {
        let mut policy = Policy::default();
        policy.set_triggered(true);
        policy.suspended = true;
        policy.set_triggered(true);
        assert!(policy.suspended, "still connected is not a new arrival");
        policy.set_triggered(false);
        assert!(policy.suspended);
        policy.set_triggered(true);
        assert!(!policy.suspended);
        assert!(policy.blocking());
    }

    #[test]
    fn an_arrival_report_ends_a_suspension_even_if_no_scan_saw_the_keyboard_leave() {
        let mut policy = Policy::default();
        policy.set_triggered(true);
        policy.suspended = true;
        // The scans after the unplug and the replug both still list the keyboard.
        policy.set_triggered(true);
        policy.allowlisted_arrived();
        policy.set_triggered(true);
        assert!(policy.blocking());
    }

    #[test]
    fn a_pause_survives_an_arrival() {
        let mut policy = Policy {
            paused: true,
            ..Policy::default()
        };
        policy.set_triggered(true);
        assert!(!policy.blocking());
    }

    #[test]
    fn a_failed_scan_stops_the_block_but_keeps_what_was_connected() {
        let mut found = Found {
            keyboards: vec![keyboard(2, ITE)],
            present: vec![present(ITE, true)],
            checkboxes: HashMap::from([(MenuId::new("1"), "3434:0351".to_string())]),
            external: vec!["3434:0351".into()],
            no_slot: Vec::new(),
            unknown: Vec::new(),
            built_in: interception::device_bit(2),
        };
        found.scan_failed();
        assert_eq!(found.built_in, 0);
        assert!(found.keyboards.is_empty() && found.present.is_empty());
        assert_eq!(found.external, ["3434:0351"], "or Re-enable ends early");
        assert_eq!(found.checkboxes.len(), 1, "or clicks do nothing");
    }

    #[test]
    fn copy_wide_keeps_the_closing_nul_when_it_cuts_text() {
        // NOTIFYICONDATAW starts zeroed, so the last unit stays the NUL.
        let mut field = [0u16; 4];
        copy_wide(&mut field, "abcdef");
        assert_eq!(field, [b'a'.into(), b'b'.into(), b'c'.into(), 0]);
    }

    #[test]
    fn startup_toasts_only_for_a_missing_driver_or_built_in_keyboard() {
        let blockable = Found {
            built_in: interception::device_bit(2),
            ..Found::default()
        };
        let driver = startup_error(&Err(ScanError::DriverUnavailable), &blockable).unwrap();
        assert!(driver.contains("install-interception.exe"), "{driver}");
        let none_found = startup_error(&Ok(Vec::new()), &Found::default()).unwrap();
        assert!(
            none_found.contains("No blockable built-in keyboard"),
            "{none_found}"
        );
        assert_eq!(startup_error(&Ok(Vec::new()), &blockable), None);
    }

    #[test]
    fn both_tray_icons_build() {
        // The blocked icon is first built while blocking, so a bad pixel map would fail only then.
        assert!(keyboard_icon(false).is_ok());
        assert!(keyboard_icon(true).is_ok());
    }

    #[test]
    fn tooltip_adds_the_update_note() {
        assert_eq!(
            tooltip(
                Status::Blocking("Keychron V5"),
                Some("update v0.2.0 available")
            ),
            "keydock: blocking the built-in keyboard for Keychron V5 (update v0.2.0 available)"
        );
        assert_eq!(tooltip(Status::Paused, None), "keydock: paused");
        assert_eq!(
            tooltip(Status::LockUnknown, None),
            "keydock: not blocking, Windows lock state unknown"
        );
    }

    #[test]
    fn a_long_keyboard_name_leaves_room_for_the_update_note() {
        const TOOLTIP_UNITS: usize = 127;
        // The longest name a USB keyboard can report, in characters of two UTF-16 units.
        let name = "\u{1F600}".repeat(63);
        for status in [
            Status::Blocking(&name),
            Status::NoSlot(&name),
            Status::Unknown(&name),
        ] {
            let text = tooltip(status, Some("update v10.10.10 available"));
            let units = text.encode_utf16().count();
            assert!(units <= TOOLTIP_UNITS, "{units} units: {text}");
        }
    }

    fn allowlist(vid_pids: &[&str]) -> BTreeSet<String> {
        vid_pids.iter().map(|id| id.to_string()).collect()
    }

    /// A scan that found the built-in keyboard and a Keychron V5.
    fn scan(keychron_has_slot: bool) -> Found {
        let mut driver = vec![keyboard(2, ITE)];
        if keychron_has_slot {
            driver.push(keyboard(3, KEYCHRON));
        }
        let keychron = Present {
            name: Some("Keychron V5".into()),
            ..present(KEYCHRON, false)
        };
        let present = Ok(vec![present(ITE, true), keychron]);
        let submenu = Submenu::new("Keyboards", true);
        fill_keyboards(&submenu, &driver, &present, &Config::default()).unwrap()
    }

    #[test]
    fn a_checked_keyboard_that_is_not_connected_stays_listed_so_it_can_be_unchecked() {
        let config = Config {
            allowlist: allowlist(&["046D:C547", "3434:0351"]),
            ..Config::default()
        };
        let driver = [keyboard(2, ITE), keyboard(3, KEYCHRON)];
        let keychron = Present {
            name: Some("Keychron V5".into()),
            ..present(KEYCHRON, false)
        };
        let checked = |list: windows::core::Result<Vec<Present>>| {
            let submenu = Submenu::new("Keyboards", true);
            let found = fill_keyboards(&submenu, &driver, &list, &config).unwrap();
            let items = submenu.items();
            let boxes = items.iter().filter_map(|item| item.as_check_menuitem());
            let texts: Vec<String> = boxes.filter(|b| b.is_checked()).map(|b| b.text()).collect();
            (texts, found)
        };
        let (texts, found) = checked(Ok(vec![present(ITE, true), keychron]));
        assert_eq!(
            texts,
            ["Keychron V5 (3434:0351)", "046D:C547 (not connected)"]
        );
        assert!(found.checkboxes.values().any(|id| id == "046D:C547"));
        assert_eq!(found.external, ["3434:0351"], "or it would trigger a block");
        let (texts, _) = checked(Err(ERROR_ACCESS_DENIED.into()));
        assert!(
            texts.is_empty(),
            "nobody knows what is connected: {texts:?}"
        );
    }

    #[test]
    fn a_keyboard_goes_by_its_reported_name_or_else_its_vid_pid() {
        let found = scan(true);
        assert_eq!(found.name("3434:0351"), "Keychron V5");
        assert_eq!(found.name("046D:C547"), "046D:C547");
    }

    #[test]
    fn the_inactive_reason_tells_unchecked_unplugged_and_slotless_apart() {
        let found = scan(false);
        assert_eq!(found.inactive_reason(&allowlist(&[])), Status::NoneChecked);
        assert_eq!(
            found.inactive_reason(&allowlist(&["046D:C547"])),
            Status::NotConnected,
            "the keyboard without a slot is not checked"
        );
        assert_eq!(
            found.inactive_reason(&allowlist(&["046D:C547", "3434:0351"])),
            Status::NoSlot("Keychron V5")
        );
    }

    #[test]
    fn a_checked_keyboard_of_unknown_state_is_not_reported_as_unplugged() {
        let mut found = scan(false);
        found.unknown.push("3434:0351".into());
        found.no_slot.clear();
        assert_eq!(
            found.inactive_reason(&allowlist(&["3434:0351"])),
            Status::Unknown("Keychron V5")
        );
    }

    #[test]
    fn a_checked_keyboard_without_a_slot_is_reported_once_until_that_changes() {
        let checked = allowlist(&["3434:0351"]);
        let mut warned = Vec::new();
        assert_eq!(scan(false).slot_warning(&allowlist(&[]), &mut warned), None);
        let message = scan(false).slot_warning(&checked, &mut warned).unwrap();
        assert!(message.contains("Keychron V5"), "{message}");
        assert!(message.contains("Restart Windows"), "{message}");
        assert_eq!(scan(false).slot_warning(&checked, &mut warned), None);
        assert_eq!(scan(true).slot_warning(&checked, &mut warned), None);
        assert!(scan(false).slot_warning(&checked, &mut warned).is_some());
    }
}
