# keydock

keydock is a Windows 10 and 11 x64 tray app that blocks a laptop's built-in keyboard while an allowlisted external keyboard is connected. It reacts within a few seconds when you plug a keyboard in or out.

## Install

1. Download `keydock-vX.Y.Z-x64.zip`, for example `keydock-v0.1.4-x64.zip`, from the [latest release](https://github.com/fernandwill/keydock/releases/latest). Unzip it to a folder that you will keep, because **Start at login** starts keydock from there.
2. Open a terminal as administrator in that folder and run `.\install-interception.exe /install`. This installs the Interception driver, which is free for non-commercial use only (see [Driver](#driver)).
3. Restart Windows.
4. Run `keydock.exe`. The file is not signed, so Windows can ask you to confirm the first start.
5. Right-click the keyboard icon in the notification area, open **Keyboards**, and check your external keyboard.

## Use keydock

Look for the keyboard icon in the Windows notification area (check hidden icons if necessary). It has a red slash while keydock blocks the built-in keyboard. Hover over it to see the state (see [Tooltip](#tooltip)). Right-click it to open the menu.

### My built-in keyboard is blocked

1. Press Ctrl+Alt+K on the blocked built-in keyboard. keydock unblocks it when you release K (the key at K's place on a QWERTY keyboard). It stays on until an allowlisted keyboard connects again.
2. Use the touchpad to right-click the keyboard icon. Choose **Re-enable until next connect** to turn the built-in keyboard on until an allowlisted keyboard connects again. Choose **Pause keydock** to keep it on until you click **Pause keydock** again.
3. If keydock quits or crashes, or you choose **Quit**, the built-in keyboard works again at once. Start keydock again to block it again.

### Menu

| Item | What it does |
| --- | --- |
| **Keyboards** | Submenu that lists the keyboards that Windows reports. Check each external keyboard that should trigger the block. See [Keyboards](#keyboards). |
| **Pause keydock** | Keeps the built-in keyboard on until you click it again. The setting stays after a restart. |
| **Re-enable until next connect** | Turns the built-in keyboard on until an allowlisted keyboard connects again. |
| **Start at login** | Starts keydock when you sign in. See [Start at login](#start-at-login). |
| **Check for updates** | Asks GitHub for the latest release now and shows the result in a notification. See [Update notice](#update-notice). |
| **Quit** | Exits keydock. The built-in keyboard works again at once. |

Only one keydock runs per Windows session. If keydock is already running, a second start exits at once with no message. There is no application window.

### Keyboards

- Each external keyboard model has a checkbox. Its label is the name that the keyboard reports and its VID:PID, for example `Keychron V5 (3434:0351)`. A keyboard that reports no name shows its VID:PID and its hardware ID. Check the keyboards that should trigger the block. The block starts or stops at once when you click.
- A checked keyboard that is not connected stays in the list, for example as `3434:0351 (not connected)`, so you can uncheck it.
- Every keyboard that Windows counts as part of the PC is a built-in keyboard. It is listed as `Built-in keyboard (VID:PID)`, or with its hardware ID if it has no VID:PID, and cannot be checked. keydock blocks each built-in keyboard that the driver lists. A built-in keyboard that the driver does not list shows `not blockable until Windows restarts` after its label.
- A keyboard whose built-in state Windows does not report is listed as `VID:PID: built-in state unknown, so it cannot trigger the block`. It has no checkbox, and keydock does not block it.
- If the Interception DLL or driver is missing, one disabled item says so (`Keyboards: <reason>`) instead of the submenu. At startup, keydock also shows an error notification when the DLL or driver is missing or it finds no blockable built-in keyboard.
- keydock saves the checked list and the pause setting when you change them. See [Settings file](#settings-file).

### Tooltip

Hover over the icon to see the state. keydock cuts a keyboard name longer than 24 characters.

| Tooltip | Meaning |
| --- | --- |
| `keydock: blocking the built-in keyboard for <keyboard>` | The block is on. `<keyboard>` is the connected keyboard that triggers it. |
| `keydock: paused` | **Pause keydock** is on. |
| `keydock: built-in keyboard on until the next connect` | **Re-enable until next connect** is on while a checked keyboard is connected. |
| `keydock: not blocking, Windows lock state unknown` | Windows has not told keydock whether the PC is locked, so the built-in keyboard stays on. keydock tries again every 5 seconds. |
| `keydock: inactive` | keydock cannot block, for example because the driver or a blockable built-in keyboard is missing. The menu or an error notification says why. |
| `keydock: inactive, no keyboard checked in the menu` | No keyboard is checked. |
| `keydock: inactive, no checked keyboard connected` | A keyboard is checked, but none is connected. |
| `keydock: inactive, no Interception slot for <keyboard>` | A checked keyboard has no driver slot. See the known limit below. |
| `keydock: inactive, built-in state of <keyboard> unknown` | Windows has not told keydock whether a checked keyboard is built in, so it cannot trigger the block. |

### Settings file

keydock keeps its settings in `%APPDATA%\keydock\config.toml`. The file holds the checked keyboards (VID:PID) and the pause setting. Unknown keys are ignored, so an older keydock reads a newer file.

If the file exists but cannot be read or is not valid TOML, keydock starts with no checked keyboards. The menu shows a disabled item that says why (`config.toml could not be read: <reason>` or `config.toml is not valid: <reason>`), followed by `; changes are not saved`. keydock does not save over the file.

### Start at login

**Start at login** makes Windows start this `keydock.exe` when you sign in. It adds a per-user `Run` registry value, so no admin rights are needed. If you move keydock's folder, or switch keydock off in Task Manager or Settings, the item shows unchecked. Check it again to turn it on.

### Known limits

**Interception slots.** The Interception driver gives out a limited number of device slots until Windows restarts. Each keyboard connection uses new ones (the Keychron used two per connection on the development laptop). When they run out, a newly connected keyboard is listed by Windows but types nothing, with or without keydock running. keydock then shows `<VID:PID>: no Interception slot yet; if this stays, restart Windows` and does not block the built-in keyboard because of that keyboard. For a second or two after you plug a keyboard in, keydock can show this message even when slots are free, because the driver is slow to list the keyboard. If a checked keyboard still has no slot after about 5 seconds, keydock also shows an error notification. Restart Windows to get the slots back.

**Wireless receivers that stay listed.** keydock counts a keyboard as connected while Windows lists it. A wireless keyboard's USB receiver stays listed when the keyboard is off or its battery is empty. If you check the receiver, the built-in keyboard stays blocked. Then press Ctrl+Alt+K on the built-in keyboard, or use the touchpad to choose **Re-enable until next connect** or **Pause keydock**. The built-in keyboard always works while Windows is locked, so you can still sign in. Some Bluetooth LE keyboards may also stay listed while disconnected.

## Update notice

About 60 seconds after it starts, and then every 24 hours, keydock asks GitHub for the latest release of this repository (`api.github.com/repos/<owner>/keydock/releases/latest`, User-Agent `keydock/<version>`). It sends nothing else. If the release is newer than the running version, the tray menu shows **Download update vX.Y.Z** at the top, which opens the release page, and the tooltip says so too. If the check fails and no update is known yet, the menu shows an **Update check failed** item with the reason, which also opens the release page. After a failed check, keydock tries again after an hour. keydock never downloads or installs anything itself.

To check now, click **Check for updates** in the tray menu. keydock then shows a notice with the result: the running version if it is current, the new version if one is out, or the reason if the check failed.

## Run from source

With a current stable Rust toolchain and the Visual Studio Build Tools ("C++ build tools" workload, for the linker) installed, copy `interception.dll` to `target\debug\` (see [Driver](#driver)) and run this command from the repository root:

```sh
cargo run
```

## Check the Quit action

On an unlocked Windows desktop with Explorer running and Python 3.8 or newer installed, run:

```sh
cargo build --locked
python tests/tray_quit.py target/debug/keydock.exe
```

Quit any running keydock first. The check holds a lock that keydock cannot open, as an elevated keydock's lock would be, and expects keydock to exit. It also starts a second keydock and expects it to exit. Then it opens a native menu for its own keydock process. Leave the menu alone until the check finishes. This desktop check is separate from `cargo test`.

## Driver

keydock reads the keyboard list and blocks keys through the Interception driver. It loads `interception.dll` only from its own folder. For `cargo run`, copy the x64 `interception.dll` (from the release zip, or `library/x64` in Interception's `Interception.zip`) to `target\debug\`. The [v1 design](docs/DESIGN.md) uses the [Interception](https://github.com/oblitum/Interception) driver by Francisco Lopes. Its driver and installer are free for non-commercial use only, and its user-mode library is LGPL 3.0. Commercial use needs a license from the author.

The release zip bundles Interception 1.0.1: `interception.dll`, `install-interception.exe`, and the LGPL and GPL texts. `licenses/THIRD-PARTY.txt` in the zip holds the license texts of the Rust libraries inside `keydock.exe`. To remove the driver, open a terminal as administrator in the unzipped folder, run `.\install-interception.exe /uninstall`, and restart Windows. The repository itself contains no Interception files.

## License

keydock is MIT-licensed; see [LICENSE](LICENSE). The bundled Interception files keep their own terms (see Driver above).

## Release

The `test` workflow checks formatting, runs the unit tests and clippy, and builds the release zip on every push to a branch and on every pull request. The `audit` workflow checks `Cargo.lock` against the RustSec advisories when a push changes it, on every pull request, and weekly. To release, set `version` in `Cargo.toml` and run `cargo build`, so `Cargo.lock` records the new version: the workflow builds with `--locked` and stops if the lock file is out of date. Commit both files, then push a matching tag (for example `v0.2.0`). The `release` workflow checks that the tag matches the version, runs the unit tests, builds keydock, runs `scripts/package-release.sh` to download Interception at a pinned SHA-256, and publishes `keydock-<tag>-x64.zip` as a GitHub release. To build the zip locally, run `cargo build --release --locked` and then `bash scripts/package-release.sh v0.1.0`.
